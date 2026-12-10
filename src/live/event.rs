use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sts2_core::run_manager::{Phase, RunAction, RunManager};
use sts2_wire::{emit::run_manager as run_wire, graft};

use super::{
    engine::Action,
    observation::{boolean, list, number, schema, string},
};
use crate::{Failure, Result};

const KEY_PICK: &str = "THE_LANTERN_KEY.pages.INITIAL.options.KEEP_THE_KEY";
const KEY_PICK_TITLE: &str = "THE_LANTERN_KEY.pages.INITIAL.options.KEEP_THE_KEY.title";
const KEY_NEXT: &str = "THE_LANTERN_KEY.pages.KEEP_THE_KEY.description";

fn fail(detail: &str) -> Failure {
    Failure::new("event_observation", detail)
}

pub(super) fn project(b: &mut Value) -> Result<()> {
    if b["current_room"] != "Event" {
        return Err(fail("Event advice requires the active event room"));
    }
    let trail = list(b, "event_trail", 1)?;
    let page = string(b, "event_page")?;
    let id = string(b, "event_id")?;
    let expected_trail = match (id, page) {
        ("BYRDONIS_NEST", "BYRDONIS_NEST.pages.INITIAL.description")
        | ("DROWNING_BEACON", "DROWNING_BEACON.pages.INITIAL.description")
        | ("THE_LANTERN_KEY", "THE_LANTERN_KEY.pages.INITIAL.description") => &[][..],
        ("THE_LANTERN_KEY", KEY_NEXT) => &[json!(KEY_PICK_TITLE)][..],
        _ => return Err(fail("This event page has no exact reconstruction")),
    };
    if trail != expected_trail {
        return Err(fail(
            "This event page does not match the observed choice history",
        ));
    }
    let mut identities = BTreeSet::new();
    let mut slots = BTreeSet::new();
    let mut visible = Vec::new();
    for (i, row) in list(b, "event_options", 4)?.iter().enumerate() {
        let index = number(row, "index", 3)?;
        let slot = number(row, "slot", 3)?;
        let handle = number(row, "instance_id", i64::MAX as u64)?;
        let key = string(row, "key")?;
        if index != i as u64 || handle == 0 || !identities.insert(handle) || !slots.insert(slot) {
            return Err(schema("event option identity"));
        }
        let terms = row["terms"]
            .as_object()
            .ok_or_else(|| schema("event terms"))?;
        if terms.len() > 2
            || !terms.iter().all(|(name, val)| match name.as_str() {
                "MaxHp" | "HpLoss" | "Gold" => val.as_u64().is_some_and(|n| n <= 100_000),
                "Card" | "Potion" | "Relic" => val.as_str().is_some_and(|s| {
                    s.len() <= 64
                        && !s.is_empty()
                        && s.bytes().all(|c| c.is_ascii_uppercase() || c == b'_')
                }),
                _ => false,
            })
        {
            return Err(schema("visible event terms"));
        }
        visible.push(
            json!({"index":index,"slot":slot,"instance_id":handle,"key":key,
            "name":string(row,"name")?,"enabled":boolean(row,"enabled")?,
            "lethal":boolean(row,"lethal")?,"terms":terms}),
        );
    }
    if visible.is_empty() {
        return Err(fail("No current event options are visible"));
    }
    b["event_options"] = json!(visible);
    Ok(())
}

pub(super) fn reconstruct(b: &Value, rm: &mut RunManager) -> Result<()> {
    graft::enter_event(rm, string(b, "event_id")?)
        .map_err(|_| fail("Upstream cannot reconstruct this event"))?;
    if b["event_page"] == KEY_NEXT {
        // Keep the Key only advances the page. It changes no resources and
        // consumes no RNG, so the current live run can be its starting state.
        let initial = run_wire::event_option_infos(rm);
        let idx = initial
            .as_array()
            .and_then(|options| {
                options
                    .iter()
                    .position(|o| o["loc_key"] == KEY_PICK && o["enabled"] == true)
            })
            .ok_or_else(|| fail("The witnessed Lantern Key choice is unavailable upstream"))?;
        let _ = rm.take_action(RunAction::EventChoice { idx });
        if rm.phase() != Phase::Event || rm.run_state.event_state.page != 1 {
            return Err(fail(
                "Upstream did not reach the witnessed Lantern Key page",
            ));
        }
    }
    Ok(())
}

fn terms_match(row: &Value, native: &Value) -> bool {
    let (Some(shown), Some(expected)) = (row["terms"].as_object(), native["vars"].as_object())
    else {
        return false;
    };
    shown.len() == expected.len()
        && expected.iter().all(|(name, value)| {
            let Some(observed) = shown.get(name) else {
                return false;
            };
            match (name.as_str(), value.as_str()) {
                ("Card", Some("Byrdonis Egg")) => observed == "BYRDONIS_EGG",
                ("Potion", Some("Glowwater Potion")) => observed == "GLOWWATER_POTION",
                ("Relic", Some("Fresnel Lens")) => observed == "FRESNEL_LENS",
                (_, None) => observed == value,
                _ => false,
            }
        })
}

pub(super) fn actions(b: &Value, rm: &RunManager) -> Result<BTreeMap<Action, Value>> {
    let source = &b["event_options"];
    let shown = source.as_array().ok_or_else(|| schema("event options"))?;
    let infos = run_wire::event_option_infos(rm);
    let native = infos
        .as_array()
        .ok_or_else(|| fail("The rebuilt event has no current options"))?;
    if shown.len() != native.len() {
        return Err(fail("Upstream and the current page differ in option count"));
    }
    let mut actions = BTreeMap::new();
    for row in shown {
        let slot = row["slot"].as_u64().unwrap();
        let Some(info) = native.get(slot as usize) else {
            return Err(fail("The visible event slot does not exist upstream"));
        };
        if row["key"] != info["loc_key"]
            || row["enabled"] != info["enabled"]
            || !terms_match(row, info)
            || (row["enabled"] == true && row["lethal"] == true)
        {
            return Err(fail(
                "Event option identities, availability or visible terms differ",
            ));
        }
        if row["enabled"] == true {
            actions.insert(
                Action::EventChoice(slot),
                json!({
                    "kind":"event_option","id":row["key"],"name":row["name"],
                    "offer_index":row["index"],"instance_id":row["instance_id"],
                }),
            );
        }
    }
    Ok(actions)
}
