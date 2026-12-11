use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use serde_json::{Value, json};
use sts2_core::run_manager::{Phase, RunAction, RunManager};
use sts2_wire::{emit::run_manager as run_wire, graft};

use super::{
    engine::Action,
    observation::{boolean, list, number, schema, string},
};
use crate::{Failure, Result};

pub(super) fn contracts() -> &'static Value {
    static CONTRACTS: OnceLock<Value> = OnceLock::new();
    CONTRACTS.get_or_init(|| {
        serde_json::from_str(include_str!("../../patches/event-contracts.json"))
            .expect("checked event contracts")
    })
}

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
    let contract = contracts()
        .get(page)
        .filter(|_| {
            page.split_once(".pages.")
                .is_some_and(|(event, _)| event == id)
        })
        .ok_or_else(|| fail("This event page has no exact reconstruction"))?;
    let after = contract["after"]
        .as_str()
        .map(|key| json!(format!("{key}.title")));
    if !trail.iter().eq(after.iter()) {
        return Err(fail(
            "This event page does not match the observed choice history",
        ));
    }
    let mut identities = BTreeSet::new();
    let mut slots = BTreeSet::new();
    let mut visible = Vec::new();
    let expected = contract["options"]
        .as_object()
        .expect("checked event options");
    let shown = list(b, "event_options", 8)?;
    if shown.len() != expected.len() || shown.is_empty() {
        return Err(fail("The displayed list is incomplete for this event page"));
    }
    let mut keys = BTreeSet::new();
    for (i, row) in shown.iter().enumerate() {
        let index = number(row, "index", 7)?;
        let slot = number(row, "slot", 7)?;
        let handle = number(row, "instance_id", i64::MAX as u64)?;
        let key = string(row, "key")?;
        if index != i as u64
            || handle == 0
            || !identities.insert(handle)
            || !slots.insert(slot)
            || !keys.insert(key)
        {
            return Err(schema("event option identity"));
        }
        let terms = row["terms"]
            .as_object()
            .ok_or_else(|| schema("event terms"))?;
        let option = expected
            .get(key)
            .and_then(Value::as_object)
            .ok_or_else(|| fail("The displayed option does not belong to this page"))?;
        if terms.len() != option.len()
            || !option.iter().all(|(name, kind)| {
                if kind == "int" {
                    terms
                        .get(name)
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n <= 100_000)
                } else {
                    terms.get(name) == Some(kind)
                }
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
    b["event_options"] = json!(visible);
    Ok(())
}

pub(super) fn reconstruct(b: &Value, rm: &mut RunManager) -> Result<()> {
    graft::enter_event(rm, string(b, "event_id")?)
        .map_err(|_| fail("Upstream cannot reconstruct this event"))?;
    if let Some(after) = contracts()[string(b, "event_page")?]["after"].as_str() {
        // Every admitted history transition only advances the page. The
        // current resources are therefore also valid on the preceding page.
        let initial = run_wire::event_option_infos(rm);
        let idx = initial
            .as_array()
            .and_then(|options| {
                options
                    .iter()
                    .position(|o| o["loc_key"] == after && o["enabled"] == true)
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
