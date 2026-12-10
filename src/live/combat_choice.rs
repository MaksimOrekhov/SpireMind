//! A single already-started manual play on a private native combat snapshot.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sts2_core::{ChoiceKind, card_by_uid, creature_by_id, run_manager::RunManager};
use sts2_e2e::{
    build::Scope,
    contracts::dt,
    env::{Driver, Next, combat_to_rm, take_run_action},
    net::E2eNet,
};
use sts2_wire::emit::{legal_actions, run_manager as run_wire};

use super::{
    engine, native_current,
    observation::{Observation, list, number, string},
};
use crate::{
    Failure, Result,
    contract::{self, Context},
    model,
};

pub(super) const CAPABILITY: &str = "spiremind_combat_choice";

fn fail(message: &str) -> Failure {
    Failure::new("combat_choice_observation", message)
}

pub(super) fn sanitize(raw: &Value) -> Result<Observation> {
    let before = native_current::sanitize(&raw["before"])?;
    let b = &before.board;
    let position = number(raw, "state_id", i64::MAX as u64)?;
    if raw["type"] != "advice_request"
        || raw["advice_for"] != "combat_choice"
        || raw["choice_version"] != 1
        || b["state_id"].as_u64().is_none_or(|id| id >= position)
        || [
            "game_version",
            "mod_version",
            "player_count",
            "act",
            "floor",
        ]
        .into_iter()
        .any(|key| raw[key] != b[key])
        || ["character", "ascension", "game_mode"]
            .into_iter()
            .any(|key| raw["run_state"][key] != b["run_state"][key])
    {
        return Err(fail("Combat choice does not belong to this pre-play frame"));
    }
    let source = &raw["source"];
    let source_id = string(source, "id")?;
    let kind = match source_id {
        "ARMAMENTS" => "upgrade",
        "BURNING_PACT" | "TRUE_GRIT" => "exhaust",
        _ => return Err(fail("The source card has no validated choice contract")),
    };
    if raw["choice_kind"] != kind
        || raw["min_select"] != 1
        || raw["max_select"] != 1
        || raw["selected_count"] != 0
        || raw["can_cancel"] != false
    {
        return Err(fail(
            "Only a fresh mandatory one-card selection is supported",
        ));
    }
    let instance = number(source, "instance_id", i64::MAX as u64)?;
    let original = list(b, "hand", 32)?;
    let source_row = original
        .iter()
        .find(|row| row["instance_id"] == instance)
        .ok_or_else(|| fail("The played instance is missing from the pre-play hand"))?;
    if source_row["id"] != source_id
        || source_row["upgrade_level"] != source["upgrade_level"]
        || (source_id == "ARMAMENTS" && source_row["upgrade_level"] != 0)
        || (source_id == "TRUE_GRIT" && source_row["upgrade_level"] != 1)
    {
        return Err(fail(
            "The source card or its upgrade does not match the pre-play frame",
        ));
    }

    let mut instances = BTreeSet::new();
    let offers = list(raw, "cards", 32)?.iter().enumerate().map(|(index, row)| {
        let id = number(row, "instance_id", i64::MAX as u64)?;
        let upgrade = number(row, "upgrade_level", 16)?;
        let card = string(row, "id")?;
        let name = string(row, "name")?;
        if row["index"] != index || id == instance || !instances.insert(id)
            || !original.iter().any(|c| c["instance_id"] == id && c["id"] == card && c["upgrade_level"] == upgrade)
        {
            return Err(fail("An offered card is not the same instance and upgrade as in the pre-play hand"));
        }
        Ok(json!({"index":index, "instance_id":id, "id":card, "name":name, "upgrade_level":upgrade}))
    }).collect::<Result<Vec<_>>>()?;
    if offers.is_empty() {
        return Err(fail("The choice has no selectable instances"));
    }
    let current = &raw["current"];
    let hand = list(current, "hand", 32)?
        .iter()
        .map(|id| {
            id.as_u64()
                .filter(|n| *n > 0 && *n <= i64::MAX as u64)
                .ok_or_else(|| fail("Invalid current hand identity"))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut current_frame = json!({"hand":hand});
    for key in [
        "hp",
        "block",
        "energy",
        "stars",
        "draw_count",
        "discard_count",
        "exhaust_count",
    ] {
        current_frame[key] = json!(number(current, key, i32::MAX as u64)?);
    }
    current_frame["enemies"] = json!(
        list(current, "enemies", 32)?
            .iter()
            .map(|row| {
                Ok(json!({
                    "combat_id":number(row, "combat_id", u32::MAX as u64)?,
                    "hp":number(row, "hp", i32::MAX as u64)?,
                    "block":number(row, "block", i32::MAX as u64)?
                }))
            })
            .collect::<Result<Vec<_>>>()?
    );
    Ok(Observation {
        context: Context::CombatChoice,
        board: json!({
            "type":"advice_request", "advice_for":"combat_choice", "choice_version":1,
            "state_id":position, "game_version":b["game_version"], "mod_version":b["mod_version"],
            "floor":b["floor"], "act":b["act"], "player_count":1,
            "run_state":b["run_state"], "map":b["map"], "before":b,
            "source":{"id":source_id, "instance_id":instance, "upgrade_level":source_row["upgrade_level"]},
            "choice_kind":kind, "min_select":1, "max_select":1, "selected_count":0, "can_cancel":false,
            "cards":offers, "current":current_frame
        }),
    })
}

pub(super) fn prepare(obs: &Observation) -> Result<(RunManager, Vec<Value>, Vec<Value>)> {
    let _scope = Scope::enter(model::BUILD);
    let b = &obs.board;
    let before = Observation {
        context: Context::Combat,
        board: b["before"].clone(),
    };
    let mut run = engine::reconstruct(&before)?;
    let (_, legal) = engine::checked_actions(&before, &run)?;
    let fight = run
        .combat
        .as_ref()
        .ok_or_else(|| fail("Missing pre-play combat"))?;
    let hand = list(&before.board, "hand", 32)?;
    let identities: BTreeMap<_, _> = fight.player.hand.iter().copied().zip(hand).collect();
    let source = b["source"]["instance_id"].clone();
    let index = hand
        .iter()
        .position(|row| row["instance_id"] == source)
        .ok_or_else(|| fail("The manual source is missing"))?;
    let uid = fight.player.hand[index];
    if !legal.iter().any(|row| {
        let a = &row["action"];
        a["kind"] == "play" && a["card"]["hand_index"] == index && a["target"].is_null()
    }) {
        return Err(fail(
            "The already-started play was not legal on the pre-play frame",
        ));
    }
    let rng = (fight.rng.clone(), fight.run_rng.clone());
    let draw = fight.player.draw.clone();
    let discard = fight.player.discard.clone();
    let exhaust = fight.player.exhaust.clone();
    take_run_action(
        &mut run,
        &combat_to_rm(&json!({"action":"play", "card_index":index}))
            .map_err(|_| fail("The native action could not identify the manual play"))?,
    )
    .map_err(|_| fail("The native engine could not reconstruct the manual play"))?;
    let fight = run
        .combat
        .as_ref()
        .ok_or_else(|| fail("The play did not leave a combat choice"))?;
    let pending = fight
        .pending_choice
        .as_ref()
        .ok_or_else(|| fail("The play did not open a native choice"))?;
    if fight.rng != rng.0
        || fight.run_rng != rng.1
        || fight.player.draw != draw
        || fight.player.discard != discard
        || fight.player.exhaust != exhaust
        || fight.player.play.as_slice() != [uid]
        || pending.min_select != 1
        || pending.max_select != 1
        || pending.can_skip
        || !pending.picked.is_empty()
        || !matches!(
            (b["choice_kind"].as_str(), &pending.kind),
            (Some("upgrade"), ChoiceKind::UpgradeInHand)
                | (Some("exhaust"), ChoiceKind::ExhaustFromHand)
        )
    {
        return Err(fail(
            "The native prologue crossed an unsupported or random transition",
        ));
    }
    let shown = &b["current"];
    let player = fight
        .player
        .creature_uid
        .and_then(|uid| creature_by_id(&fight.creatures, uid.0))
        .ok_or_else(|| fail("Missing player after the manual play"))?;
    let current_hand = fight
        .player
        .hand
        .iter()
        .map(|uid| {
            identities
                .get(uid)
                .map(|row| row["instance_id"].clone())
                .ok_or_else(|| fail("A card entered the hand before the choice"))
        })
        .collect::<Result<Vec<_>>>()?;
    let enemies = before.board["enemies"]
        .as_array()
        .ok_or_else(|| fail("Missing enemy roster"))?;
    let enemy_rows = enemies
        .iter()
        .zip(fight.enemy_uids.iter())
        .map(|(row, uid)| {
            let enemy = creature_by_id(&fight.creatures, uid.0)
                .ok_or_else(|| fail("Enemy roster changed"))?;
            Ok(json!({"combat_id":row["combat_id"], "hp":enemy.current_hp, "block":enemy.block}))
        })
        .collect::<Result<Vec<_>>>()?;
    if enemies.len() != fight.enemy_uids.len()
        || shown["enemies"] != json!(enemy_rows)
        || shown["hand"] != json!(current_hand)
        || shown["hp"] != player.current_hp
        || shown["block"] != player.block
        || shown["energy"] != fight.player.energy
        || shown["stars"] != fight.player.stars
        || shown["draw_count"] != draw.len()
        || shown["discard_count"] != discard.len()
        || shown["exhaust_count"] != exhaust.len()
    {
        return Err(fail("The current board differs from the native prologue"));
    }
    let offers = list(b, "cards", 32)?;
    let mapped = pending
        .options
        .iter()
        .map(|option| {
            let uid = option
                .card_uid
                .ok_or_else(|| fail("A native offer lacks a card UID"))?;
            let identity = identities
                .get(&uid)
                .ok_or_else(|| fail("The native offered instance was not witnessed"))?;
            let card = card_by_uid(&fight.cards, uid)
                .ok_or_else(|| fail("Missing offered native card"))?;
            offers
                .iter()
                .find(|row| {
                    row["instance_id"] == identity["instance_id"]
                        && row["id"] == identity["id"]
                        && row["upgrade_level"].as_u64() == Some(u64::from(card.upgraded))
                })
                .ok_or_else(|| fail("Missing native selectable instance in the game"))
        })
        .collect::<Result<Vec<_>>>()?;
    if mapped.len() != offers.len()
        || mapped
            .iter()
            .map(|row| row["index"].as_u64())
            .collect::<BTreeSet<_>>()
            .len()
            != offers.len()
    {
        return Err(fail("The full set of selectable instances differs"));
    }
    let rows = legal_actions(fight);
    let rows = rows
        .as_array()
        .ok_or_else(|| fail("Missing native choices"))?;
    let engine_rows = rows
        .iter()
        .map(|action| combat_to_rm(action).map_err(|_| fail("Unknown native choice action")))
        .collect::<Result<Vec<_>>>()?;
    if rows.len() != offers.len() || json!(engine_rows) != run_wire::available_actions(&run) {
        return Err(fail("Native choice action sets differ"));
    }
    let mut indices = BTreeSet::new();
    let actions = rows.iter().enumerate().map(|(i, a)| {
        let [picked] = list(a, "selection", 1)? else { return Err(fail("The native choice is not a single pick")); };
        let index = picked.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or_else(|| fail("Invalid native choice index"))?;
        let row = mapped.get(index).filter(|_| indices.insert(index)).ok_or_else(|| fail("Missing or repeated native option"))?;
        Ok(json!({"action_id":i, "action":{"kind":"combat_choice_pick", "choice_kind":b["choice_kind"],
            "offer_index":row["index"], "id":row["id"], "name":row["name"], "instance_id":row["instance_id"]}}))
    }).collect::<Result<Vec<_>>>()?;
    Ok((run, rows.clone(), actions))
}

pub(super) fn advise(net: &E2eNet, obs: &Observation) -> Result<Value> {
    let _scope = Scope::enter(model::BUILD);
    let (mut run, rows, actions) = prepare(obs)?;
    if actions.len() == 1 {
        return Ok(json!({"status":"forced","legal_actions":actions,"forced_action_id":0}));
    }
    let Next::Decision(decision) = Driver::new(0).peek(&mut run) else {
        return Err(fail("Instinct did not expose a combat choice"));
    };
    if decision.dtype != dt::COMBAT_CHOICE || decision.actions != rows {
        return Err(fail(
            "Instinct does not score the full set of native choices",
        ));
    }
    let row = model::observed_combat_row(net, &decision, &run)?;
    let (logits, forward_ms) = model::forward(net, &decision, &row)?;
    let ranked = contract::rank(&decision.classes, &decision.members, &logits)?;
    Ok(
        json!({"status":"ok","legal_actions":actions,"recommendations":ranked,"forward_ms":forward_ms}),
    )
}
