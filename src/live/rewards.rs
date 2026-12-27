//! Visible run offers scored by the original decision-specific policy.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sts2_core::{run_manager::RunManager, run_room_gen::AncientId as Ancient};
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
        "ancient_remove" => dt::CARD_REMOVE,
        "ancient_upgrade" => dt::CARD_UPGRADE,
        "gorge" => dt::CARD_GRANT,
        "transform" => dt::CARD_TRANSFORM,
        "sharp" | "nimble" | "swift" => dt::CARD_ENCHANT,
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

// A legacy replay may predate the producer witness. New live screens
// must identify the actual Ancient, including on rejected choices.
pub(super) fn witness(board: &Value) -> Result<Ancient> {
    use Ancient::*;
    let id = string(board, "ancient_id")?;
    let act = number(board, "act", 3)?;
    let ancient = [Neow, Orobas, Pael, Tezcatara, Nonupeipe, Tanx, Vakuu, Darv]
        .into_iter()
        .find(|a| a.entry() == id)
        .ok_or_else(|| fail("Unknown Ancient"))?;
    if board["current_room"] != "Event"
        || !matches!(
            (ancient, act, board["offer_source"].as_str()),
            (Neow, 1, Some("NEOW" | "ancient_grid"))
                | (
                    Orobas | Pael | Tezcatara | Darv,
                    2,
                    Some("ancient" | "ancient_grid")
                )
                | (
                    Nonupeipe | Tanx | Vakuu | Darv,
                    3,
                    Some("ancient" | "ancient_grid")
                )
        )
    {
        return Err(fail("Ancient does not match the current act or room"));
    }
    if !board["map"]["current"].is_null()
        && (board["map"]["current"]["row"] != 0 || board["map"]["current"]["col"] != 3)
    {
        return Err(fail("The offer is not at the act entrance"));
    }
    let start = |node: &Value| node["row"] == 0 && node["col"] == 3;
    // GetAllMapPoints may omit the entrance. A current coordinate is
    // authoritative then. Never invent one for an unvisited map.
    if list(&board["map"], "nodes", 256)?
        .iter()
        .any(|n| n["row"] == 0 && (!start(n) || n["type"] != "Ancient"))
        || !list(&board["map"], "visited", 64)?.iter().all(start)
    {
        return Err(fail("Map history contradicts the Ancient entrance"));
    }
    Ok(ancient)
}

// Membership proof only. Never pass the probe's streams, generated rooms
// or act index into policy evaluation. The original screen order is binding.
fn validate_pool(board: &Value, run: &RunManager, ids: &[String]) -> Result<()> {
    let ancient = witness(board)?;
    let mut probe = run.run_state.clone();
    // The simulator deals the next act's offer at the previous boss.
    probe.act_index -= 1;
    let room = probe
        .generated_rooms
        .get_mut(probe.act_index as usize)
        .ok_or_else(|| fail("Missing upstream Ancient slot"))?;
    room.ancient = Some(ancient);
    if !(0..8192).any(|n| {
        probe.rng.seed = n;
        probe
            .roll_boss_relic_offers()
            .iter()
            .map(|r| r.to_python_name())
            .eq(ids.iter().map(String::as_str))
    }) {
        return Err(fail("No exact upstream witness for these Ancient options"));
    }
    Ok(())
}

pub(super) fn picked(board: &Value) -> usize {
    board["run_offers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["picked"] == true)
        .count()
}

// Single-player treasure follows InstinctAdvisor::dispatch_unloaded. This is
// a UI fact only while no independent skip is available, never a policy row.
pub(super) fn chest(board: &Value) -> Result<Value> {
    let rows = list(board, "run_offers", 16)?;
    if board["current_room"] != "Treasure"
        || board["offer_source"] != "treasure"
        || rows.len() != 1
        || board["ancient_id"] != Value::Null
    {
        return Err(fail("Unsupported treasure surface"));
    }
    let row = &rows[0];
    let id = string(row, "id")?;
    let instance = number(row, "instance_id", i64::MAX as u64)?;
    if instance == 0
        || row["index"] != 0
        || row["enabled"] != true
        || row["can_skip"] != false
        || graft::resolve_relic_id(id, crate::model::BUILD).is_none()
    {
        return Err(fail(
            "Chest has a skip, an unknown relic or no verified holder",
        ));
    }
    Ok(
        json!({"index":0,"id":id,"name":string(row,"name")?,"enabled":true,"instance_id":instance,"can_skip":false}),
    )
}

pub(super) fn project(board: &mut Value) -> Result<()> {
    if board["offer_kind"] == "chest" {
        board["run_offers"] = json!([chest(board)?]);
        return Ok(());
    }
    if board["offer_kind"] == "unsupported_grid" {
        return Err(fail(
            "Unsupported Ancient deck prompt, count or cancellation mode",
        ));
    }
    let decision = dtype(board).ok_or_else(|| fail("Unsupported native offer type"))?;
    let source = string(board, "offer_source")?;
    if !matches!(
        (decision, source),
        (dt::BOSS_RELIC, "boss" | "ancient")
            | (dt::NEOW, "NEOW")
            | (dt::CARD_REMOVE | dt::CARD_UPGRADE, "ancient_grid")
            | (dt::CARD_GRANT, "ROOM_FULL_OF_CHEESE")
            | (dt::CARD_ENCHANT, "SELF_HELP_BOOK")
            | (dt::CARD_TRANSFORM, "SYMBIOTE")
            | (dt::CARD_BUNDLE, "bundle")
            | (dt::POTION_SWAP, "reward")
    ) {
        return Err(fail("The offer source does not match the decision type"));
    }
    let mut ids = BTreeSet::new();
    let grid = source == "ancient_grid";
    if grid {
        witness(board)?;
    }
    if matches!(
        decision,
        dt::CARD_GRANT | dt::CARD_ENCHANT | dt::CARD_TRANSFORM
    ) && board["current_room"] != "Event"
    {
        return Err(fail("Expected an active event grid"));
    }
    let rows = list(
        board,
        "run_offers",
        if grid || matches!(decision, dt::CARD_ENCHANT | dt::CARD_TRANSFORM) {
            128
        } else {
            16
        },
    )?;
    if (decision == dt::CARD_GRANT && (rows.len() != 8 || picked(board) > 1))
        || (matches!(decision, dt::CARD_ENCHANT | dt::CARD_TRANSFORM) && rows.len() < 2)
    {
        return Err(fail("Unexpected event grid size or selection"));
    }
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
            dt::CARD_GRANT=>{
                super::shop::card_fields(row,&mut projected)?;
                if !row["enchantment"].is_null(){return Err(fail("Unsupported grant modifier"));}
                projected["picked"]=json!(boolean(row,"picked")?);
            }
            dt::CARD_REMOVE | dt::CARD_UPGRADE | dt::CARD_ENCHANT | dt::CARD_TRANSFORM => {
                super::shop::card_fields(row,&mut projected)?;
                projected["deck_index"]=json!(number(row,"deck_index",127)?);
            }
            dt::BOSS_RELIC | dt::NEOW => {
                if row["id"].is_null() {return Err(fail("The visible option has no native relic identity"));}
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
    let rows = list(board, "run_offers", 128)?;
    match dtype(board).ok_or_else(|| fail("Unknown native decision"))? {
        dt::CARD_TRANSFORM => run.debug_queue_deck_transforms(1, false),
        dt::CARD_ENCHANT => {
            let (name, ty) = match string(board, "offer_kind")? {
                "sharp" => ("SHARP", "Attack"),
                "swift" => ("SWIFT", "Power"),
                "nimble" => ("NIMBLE", "Skill"),
                _ => return Err(fail("Unexpected enchantment")),
            };
            graft::queue_deck_enchant_of_types(run, name, 2, false, 1, Some(ty), None)
                .map_err(fail)?;
        }
        dt::CARD_GRANT => {
            graft::queue_card_grant(run, &board["run_offers"], 2, 2).map_err(fail)?;
            // C# commits both cards together. The original driver commits one
            // at a time. Advance only the private mirror by the witnessed pick.
            if let Some(idx) = rows.iter().position(|row| row["picked"] == true) {
                sts2_e2e::env::take_run_action(run, &json!({"action":"grant_deck_card","idx":idx}))
                    .map_err(fail)?;
            }
            let grant = run
                .run_state
                .pending_card_grants
                .first()
                .ok_or_else(|| fail("Missing active grant"))?;
            if grant.pick != 2 - picked(board)
                || grant.min_pick != grant.pick
                || grant
                    .options
                    .iter()
                    .map(|c| (c.card_id.to_python_name(), c.upgrade_level()))
                    .ne(rows.iter().filter(|r| r["picked"] != true).map(|r| {
                        (
                            r["id"].as_str().unwrap(),
                            r["upgrade_level"].as_u64().unwrap() as u8,
                        )
                    }))
            {
                return Err(fail("Grant identity or count drift"));
            }
        }
        dt::CARD_REMOVE => run.debug_queue_deck_removals(1),
        dt::CARD_UPGRADE => run.debug_queue_deck_upgrades(1),
        dt::BOSS_RELIC => {
            let ids = rows
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            if ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
                return Err(fail("Repeated relic offer"));
            }
            if board.get("ancient_id").is_some() {
                validate_pool(board, run, &ids)?;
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
            if board.get("ancient_id").is_some() {
                witness(board)?;
                let target = run.run_state.neow_offers;
                if !(0..32768).any(|seed| {
                    let mut rng = sts2_core::dotnet_rng::Rng::new(seed);
                    Some(sts2_core::neow_offers::roll_neow_offers_for(
                        run.run_state.game_version,
                        &mut rng,
                    )) == target
                }) {
                    return Err(fail("No exact upstream witness for this Neow blessing set"));
                }
            }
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

pub(super) fn actions(board: &Value, run: &RunManager) -> Result<BTreeMap<Action, Value>> {
    let dtype = dtype(board).ok_or_else(|| fail("Unknown native decision"))?;
    let rows = list(board, "run_offers", 128)?;
    if matches!(
        dtype,
        dt::CARD_REMOVE | dt::CARD_UPGRADE | dt::CARD_ENCHANT | dt::CARD_TRANSFORM
    ) {
        let order = if dtype == dt::CARD_REMOVE {
            run.run_state.removal_offer_order()
        } else if dtype == dt::CARD_ENCHANT {
            run.enchant_eligible_deck_indices()
        } else if dtype == dt::CARD_TRANSFORM {
            run.transform_eligible_deck_indices()
        } else {
            run.run_state
                .master_deck
                .iter()
                .enumerate()
                .filter_map(|(i, c)| c.is_upgradable().then_some(i))
                .collect()
        };
        if order.len() != rows.len() {
            return Err(fail("Incomplete Ancient deck selection"));
        }
        let mut actions = BTreeMap::new();
        for (i, slot) in order.into_iter().enumerate() {
            let row = rows
                .iter()
                .find(|row| row["deck_index"] == slot)
                .ok_or_else(|| fail("Missing Ancient deck instance"))?;
            let deck = &board["run_state"]["master_deck"][slot];
            if ["id", "upgrade_level", "enchantment", "enchantment_amount"]
                .iter()
                .any(|k| row[*k] != deck[*k])
            {
                return Err(fail("Ancient deck instance changed"));
            }
            let key = if dtype == dt::CARD_REMOVE {
                Action::RemoveDeck(i as u64)
            } else if dtype == dt::CARD_ENCHANT {
                Action::Enchant(i as u64)
            } else if dtype == dt::CARD_TRANSFORM {
                Action::Transform(i as u64)
            } else {
                Action::SmithCard(i as u64)
            };
            actions.insert(key, json!({
                "kind":"run_offer", "offer_index":row["index"], "instance_id":row["instance_id"],
                "name":row["name"], "id":row["id"], "deck_index":slot
            }));
        }
        return Ok(actions);
    }
    rows.iter()
        .filter(|row| row["picked"] != true)
        .enumerate()
        .map(|(slot, row)| {
            let index = row["index"].as_u64().unwrap();
            let key = match dtype {
                dt::CARD_GRANT => Action::Grant(slot as u64),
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
