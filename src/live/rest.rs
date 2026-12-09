use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sts2_core::run_manager::{RunAction, RunManager};
use sts2_wire::graft;

use super::{
    engine::Action,
    observation::{boolean, list, number, schema, string},
    shop::card_fields,
};
use crate::{Failure, Result, contract::Context};

const LIMIT: usize = 16;

fn fail(detail: &str) -> Failure {
    Failure::new("rest_observation", detail)
}

pub(super) fn project(b: &mut Value, context: Context) -> Result<()> {
    if b["current_room"] != "RestSite" {
        return Err(fail("Rest advice requires a current rest site"));
    }
    let can_leave = boolean(b, "rest_can_leave")?;
    let can_cancel = boolean(b, "rest_can_cancel")?;
    for item in list(b, "rest_taken", LIMIT)? {
        if !item.as_str().is_some_and(|id| {
            !id.is_empty()
                && id.len() <= 64
                && id.bytes().all(|c| c.is_ascii_uppercase() || c == b'_')
        }) {
            return Err(schema("rest option history"));
        }
    }
    let mut ids = BTreeSet::new();
    let mut slots = BTreeSet::new();
    let mut options = Vec::new();
    for (i, row) in list(b, "rest_options", LIMIT)?.iter().enumerate() {
        let index = number(row, "index", LIMIT as u64)?;
        let option = number(row, "option_index", LIMIT as u64)?;
        let handle = number(row, "instance_id", i64::MAX as u64)?;
        if index != i as u64 + 1 || handle == 0 || !ids.insert(handle) || !slots.insert(option) {
            return Err(schema("rest option identity"));
        }
        options.push(
            json!({"index":index,"option_index":option,"instance_id":handle,
            "id":string(row,"id")?,"name":string(row,"name")?}),
        );
    }
    let mut cards = Vec::new();
    let mut deck = BTreeSet::new();
    for (i, row) in list(b, "rest_cards", 128)?.iter().enumerate() {
        let index = number(row, "index", 127)?;
        let slot = number(row, "deck_index", 127)?;
        let handle = number(row, "instance_id", i64::MAX as u64)?;
        if index != i as u64 || handle == 0 || !ids.insert(handle) || !deck.insert(slot) {
            return Err(schema("smith card identity"));
        }
        let mut clean = json!({"index":index,"deck_index":slot,"instance_id":handle});
        card_fields(row, &mut clean)?;
        cards.push(clean);
    }
    match context {
        Context::RestSite
            if cards.is_empty() && !can_cancel && (can_leave || !options.is_empty()) => {}
        Context::RestUpgrade
            if options.is_empty() && !can_leave && can_cancel && !cards.is_empty() => {}
        _ => return Err(fail("The visible campfire surface is incomplete")),
    }
    b["rest_options"] = json!(options);
    b["rest_cards"] = json!(cards);
    Ok(())
}

pub(super) fn reconstruct(b: &Value, context: Context, rm: &mut RunManager) -> Result<()> {
    let taken = list(b, "rest_taken", LIMIT)?
        .iter()
        .map(|x| x.as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    graft::enter_rest_site(rm, &taken)
        .map_err(|_| fail("Upstream cannot reconstruct this visit history"))?;
    if context == Context::RestUpgrade {
        let opts = rm.run_state.rest_site_options();
        let idx = opts
            .iter()
            .position(|o| o.option_id() == "SMITH" && o.enabled())
            .ok_or_else(|| fail("The rebuilt campfire does not offer Smith"))?;
        if rm.run_state.upgradable_deck_cards().len() == 1 {
            // Native Smith applies a lone upgrade immediately. Keep the
            // live instance unchanged and verify it through the native
            // one-card upgrade graft before emitting the forced pick.
            rm.debug_queue_deck_upgrades(1);
        } else {
            rm.run_state.deck_select_screens = true;
            // Recreate only the already opened Smith prompt on this private
            // run. No card is picked and the live game receives no command.
            let _ = rm.take_action(RunAction::RestOption { idx });
            if !rm.deck_select_cancelable() {
                return Err(fail("The rebuilt Smith prompt is not cancelable"));
            }
        }
    }
    Ok(())
}

fn leave() -> Value {
    json!({"kind":"rest_leave"})
}

pub(super) fn forced_proceed(b: &Value, rm: &mut RunManager) -> bool {
    b["rest_can_leave"] == true
        && b["rest_options"].as_array().is_some_and(Vec::is_empty)
        && rm
            .run_state
            .rest_site_taken
            .last()
            .copied()
            .is_some_and(|last| {
                rm.run_state
                    .should_disable_remaining_rest_site_options(last)
            })
}

pub(super) fn actions(
    b: &Value,
    context: Context,
    rm: &RunManager,
) -> Result<BTreeMap<Action, Value>> {
    let mut actions = BTreeMap::new();
    if context == Context::RestSite {
        let opts = rm.run_state.rest_site_options();
        for row in list(b, "rest_options", LIMIT)? {
            let idx = row["option_index"].as_u64().unwrap();
            if !opts
                .get(idx as usize)
                .is_some_and(|o| o.enabled() && row["id"] == o.option_id())
            {
                return Err(fail("The observed campfire option differs from upstream"));
            }
            actions.insert(Action::RestOption(idx), json!({
                "kind":"rest_option","offer_index":row["index"],"instance_id":row["instance_id"],
                "id":row["id"],"name":row["name"],
            }));
        }
        if b["rest_can_leave"] == true {
            actions.insert(Action::ShopLeave, leave());
        }
        return Ok(actions);
    }

    let shown = list(b, "rest_cards", 128)?;
    let order = if rm.deck_select_cancelable() {
        rm.run_state
            .card_select_option_deck_indices()
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| fail("Native Smith has an unverified deck instance"))?
    } else {
        rm.run_state
            .master_deck
            .iter()
            .enumerate()
            .filter_map(|(i, card)| card.is_upgradable().then_some(i))
            .collect()
    };
    if order.len() != shown.len() {
        return Err(fail("The full set of Smith card instances differs"));
    }
    for (idx, slot) in order.into_iter().enumerate() {
        let row = shown
            .iter()
            .find(|row| row["deck_index"] == slot)
            .ok_or_else(|| fail("A Smith card is absent from the live grid"))?;
        let deck = &b["run_state"]["master_deck"][slot];
        if ["id", "upgrade_level", "enchantment", "enchantment_amount"]
            .into_iter()
            .any(|key| row[key] != deck[key])
        {
            return Err(fail(
                "The Smith card differs from its current deck instance",
            ));
        }
        actions.insert(Action::SmithCard(idx as u64), json!({
            "kind":"rest_upgrade_pick","offer_index":row["index"],"id":row["id"],"name":row["name"],
            "instance_id":row["instance_id"],"deck_index":slot,
        }));
    }
    Ok(actions)
}
