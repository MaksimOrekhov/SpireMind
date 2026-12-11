//! Visible run offers scored by the original decision-specific policy.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sts2_core::run_manager::RunManager;
use sts2_e2e::contracts::dt;
use sts2_wire::{emit::run_manager as run_wire, graft};

use super::{
    engine::Action,
    observation::{boolean, list, number, string},
};
use crate::{Failure, Result};

pub(super) const CAPABILITY: &str = "spiremind_run_offer";

fn fail(message: impl Into<String>) -> Failure {
    Failure::new("run_offer_observation", message)
}

pub(super) fn dtype(board: &Value) -> Option<u8> {
    Some(match board["offer_kind"].as_str()? {
        "relic" => dt::BOSS_RELIC,
        "neow" => dt::NEOW,
        "bundle" => dt::CARD_BUNDLE,
        "potion_swap" => dt::POTION_SWAP,
        _ => return None,
    })
}

fn registry_id(raw: &Value) -> String {
    raw.as_str()
        .unwrap_or_default()
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase()
}

pub(super) fn project(board: &mut Value) -> Result<()> {
    let decision = dtype(board).ok_or_else(|| fail("Unsupported native offer type"))?;
    let source = string(board, "offer_source")?;
    if !matches!(
        (decision, source),
        (dt::BOSS_RELIC, "boss" | "ancient")
            | (dt::NEOW, "NEOW")
            | (dt::CARD_BUNDLE, "bundle")
            | (dt::POTION_SWAP, "reward")
    ) {
        return Err(fail("The offer source does not match the decision type"));
    }
    let mut ids = BTreeSet::new();
    let rows = list(board, "run_offers", 16)?;
    if rows.is_empty()
        || (matches!(decision, dt::NEOW) && rows.len() != 3)
        || (source == "ancient" && rows.len() != 3)
    {
        return Err(fail("The visible offer is incomplete"));
    }
    board["run_offers"] = json!(rows.iter().enumerate().map(|(index, row)| {
        let instance = number(row, "instance_id", i64::MAX as u64)?;
        let name = string(row, "name")?;
        if row["index"] != index || instance == 0 || !ids.insert(instance) || !boolean(row, "enabled")? {
            return Err(fail("Missing, disabled or repeated offer"));
        }
        let mut projected = json!({"index":index,"instance_id":instance,"name":name,"enabled":true});
        match decision {
            dt::BOSS_RELIC | dt::NEOW => {
                string(row, "id")?;
                projected["id"] = json!(registry_id(&row["id"]));
                if matches!(source, "ancient" | "NEOW") && row["lethal"] != false {
                    return Err(fail("The ancient offer may be lethal or is unconfirmed"));
                }
                if matches!(source, "ancient" | "NEOW") {
                    projected["lethal"] = json!(false);
                }
            }
            dt::CARD_BUNDLE => {
                let cards = list(row, "cards", 32)?.iter().map(|card| {
                    if card["upgrade_level"] != 0 || !card["enchantment"].is_null() {
                        return Err(fail("The native bundle does not represent the shown modification"));
                    }
                    string(card, "id")?;
                    Ok(json!({"id":sts2_advisor::instinct_screens::registry_id(&card["id"]),"upgrade_level":0}))
                }).collect::<Result<Vec<_>>>()?;
                if cards.is_empty() {
                    return Err(fail("The card bundle is empty"));
                }
                projected["cards"] = json!(cards);
            }
            dt::POTION_SWAP => {
                projected["slot"] = if row["slot"].is_null() { Value::Null }
                    else { json!(number(row, "slot", 15)?) };
                projected["id"] = if row["slot"].is_null() { Value::Null }
                    else { json!(string(row, "id")?) };
            }
            _ => unreachable!(),
        }
        Ok(projected)
    }).collect::<Result<Vec<_>>>()?);
    if decision == dt::POTION_SWAP {
        let reward = string(board, "offered_potion")?;
        let belt = list(&board["run_state"], "potions", 16)?;
        let rows = list(board, "run_offers", 16)?;
        if belt.is_empty()
            || belt.iter().any(|slot| slot["empty"] != false)
            || rows.len() != belt.len() + 1
            || !rows[0]["slot"].is_null()
            || rows[1..]
                .iter()
                .zip(belt)
                .enumerate()
                .any(|(slot, (option, potion))| {
                    option["slot"] != slot
                        || registry_id(&option["id"]) != registry_id(&potion["id"])
                })
            || reward.is_empty()
        {
            return Err(fail(
                "The full physical potion belt or declined reward differs",
            ));
        }
        board["offered_potion"] = json!(registry_id(&board["offered_potion"]));
    }
    Ok(())
}

pub(super) fn reconstruct(board: &Value, run: &mut RunManager) -> Result<()> {
    let rows = list(board, "run_offers", 16)?;
    match dtype(board).ok_or_else(|| fail("Unknown native decision"))? {
        dt::BOSS_RELIC => {
            let ids = rows
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            if ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
                return Err(fail("Repeated relic offer"));
            }
            graft::open_boss_relic(run, &ids).map_err(fail)?;
            if run
                .boss_relic_options()
                .iter()
                .map(|id| id.to_python_name())
                .ne(ids.iter().map(String::as_str))
            {
                return Err(fail("Upstream changed the current relic offers"));
            }
        }
        dt::CARD_BUNDLE => {
            let packs = rows
                .iter()
                .map(|row| row["cards"].clone())
                .collect::<Vec<_>>();
            graft::open_card_offer(run, &json!([]), false, false, Some(&json!(packs)))
                .map_err(fail)?;
            let actual =
                run_wire::card_reward_bundles(run).ok_or_else(|| fail("Missing native bundles"))?;
            if actual
                .iter()
                .map(|pack| {
                    pack.iter()
                        .map(|id| registry_id(&json!(id)))
                        .collect::<Vec<_>>()
                })
                .ne(rows.iter().map(|row| {
                    row["cards"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|c| registry_id(&c["id"]))
                        .collect::<Vec<_>>()
                }))
            {
                return Err(fail("Upstream changed the shown bundle membership"));
            }
        }
        dt::POTION_SWAP => {
            graft::queue_potion_swap(run, string(board, "offered_potion")?).map_err(fail)?
        }
        dt::NEOW => {
            if board["act"] != 1 || board["floor"].as_u64().is_none_or(|floor| floor > 1) {
                return Err(fail("Neow must be the initial act-1 offer"));
            }
            let ids = rows
                .iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>();
            if ids.iter().collect::<BTreeSet<_>>().len() != 3 {
                return Err(fail("Repeated Neow blessing"));
            }
            graft::set_neow_offers(run, ids[0], ids[1], ids[2]).map_err(fail)?;
            graft::enter_event(run, "NEOW").map_err(fail)?;
            let (a, b, c) =
                run_wire::neow_offers(run).ok_or_else(|| fail("Missing native Neow offers"))?;
            if [a, b, c]
                .iter()
                .map(|id| registry_id(&json!(id)))
                .ne(rows.iter().map(|row| registry_id(&row["id"])))
            {
                return Err(fail(
                    "The three Neow offers differ from the native decision",
                ));
            }
            let infos = run_wire::event_option_infos_with(run, true);
            let infos = infos
                .as_array()
                .ok_or_else(|| fail("Missing native Neow options"))?;
            if infos.len() != 3 || infos.iter().any(|option| option["enabled"] != true) {
                return Err(fail("The native Neow offer availability differs"));
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

pub(super) fn actions(board: &Value) -> Result<BTreeMap<Action, Value>> {
    let dtype = dtype(board).ok_or_else(|| fail("Unknown native decision"))?;
    list(board, "run_offers", 16)?
        .iter()
        .map(|row| {
            let index = row["index"].as_u64().unwrap();
            let key = match dtype {
                dt::NEOW => Action::EventChoice(index),
                dt::CARD_BUNDLE => Action::Reward(Some(index)),
                dt::BOSS_RELIC => Action::BossRelic(index),
                dt::POTION_SWAP => Action::PotionSwap(row["slot"].as_u64()),
                _ => unreachable!(),
            };
            Ok((
                key,
                json!({"kind":"run_offer","offer_index":index, "instance_id":row["instance_id"],
            "name":row["name"], "id":row["id"], "slot":row["slot"]}),
            ))
        })
        .collect()
}
