//! A manual play or a witnessed turn-start choice on a private native snapshot.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use serde_json::{Value, json};
use sts2_advisor::{board_targets::BoardTargets, instinct_screens, mirror_state};
use sts2_core::{
    ChoiceKind, card_by_uid, creature_by_id,
    run_manager::{RunAction, RunManager},
};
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
const MITTENS: &str = "TOASTY_MITTENS";

fn fail(message: &str) -> Failure {
    Failure::new("combat_choice_observation", message)
}

fn contracts() -> &'static Value {
    static CONTRACTS: OnceLock<Value> = OnceLock::new();
    CONTRACTS.get_or_init(|| {
        serde_json::from_str(include_str!("../../patches/combat-choice-contracts.json"))
            .expect("pinned combat choice contracts")
    })
}

pub(super) fn sanitize(raw: &Value) -> Result<Observation> {
    let before = native_current::sanitize(&raw["before"])?;
    let b = &before.board;
    let position = number(raw, "state_id", i64::MAX as u64)?;
    if raw["type"] != "advice_request"
        || raw["advice_for"] != "combat_choice"
        || !matches!(raw["choice_version"].as_u64(), Some(1 | 2))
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
    let relic = source["kind"] == "relic";
    let original = list(b, "hand", 32)?;
    let version = &raw["choice_version"];
    let (kind, pile, instance, min, max, normalized_source) = if relic {
        if *version != 2
            || source_id != MITTENS
            || source["method"] != "FromHand"
            || source["prompt"] != "TO_EXHAUST"
            || ["instance_id", "upgrade_level", "target_id"]
                .iter()
                .any(|key| !source[*key].is_null())
            || raw["current"]["stable_features"] != true
            || raw["can_confirm"] != false
            || original.len() < 2
            || list(raw, "cards", 32)?.len() != original.len()
            || list(&b["run_state"], "relics", 128)?
                .iter()
                .filter(|r| r["id"] == MITTENS)
                .count()
                != 1
            || list(&raw["run_state"], "relics", 128)?
                .iter()
                .filter(|r| r["id"] == MITTENS)
                .count()
                != 1
        {
            return Err(fail("Missing the mandatory Toasty Mittens hand selection"));
        }
        (
            "exhaust",
            "hand",
            None,
            1,
            1,
            json!({"kind":"relic","id":MITTENS,"method":"FromHand","prompt":"TO_EXHAUST"}),
        )
    } else {
        if !source["kind"].is_null() {
            return Err(fail("Unknown combat choice source"));
        }
        let contract = &contracts()[source_id];
        let kind = string(contract, "kind")
            .map_err(|_| fail("The source card has no validated choice contract"))?;
        let pile = string(contract, "pile")?;
        if (*version == 1 && !matches!(source_id, "ARMAMENTS" | "BURNING_PACT" | "TRUE_GRIT"))
            || (*version == 2 && raw["current"]["stable_features"] != true)
        {
            return Err(fail("Missing the current model-feature witness"));
        }
        let instance = number(source, "instance_id", i64::MAX as u64)?;
        let source_row = original
            .iter()
            .find(|row| row["instance_id"] == instance)
            .ok_or_else(|| fail("The played instance is missing from the pre-play hand"))?;
        if source_row["id"] != source_id
            || source_row["upgrade_level"] != source["upgrade_level"]
            || (!contract["upgrade"].is_null()
                && source_row["upgrade_level"] != contract["upgrade"])
        {
            return Err(fail(
                "The source card or its upgrade does not match the pre-play frame",
            ));
        }
        let min = contract["min"].as_u64().unwrap_or(1);
        let max = if source_row["upgrade_level"] == 1 {
            contract["upgradedMax"].as_u64()
        } else {
            None
        }
        .or_else(|| contract["max"].as_u64())
        .unwrap_or(1);
        let target = if contract["target"] == true {
            let target = number(source, "target_id", u32::MAX.into())?;
            if !list(b, "enemies", 32)?
                .iter()
                .any(|e| e["combat_id"] == target && e["is_alive"] == true)
            {
                return Err(fail("The target is not in the live pre-play enemy roster"));
            }
            Some(target)
        } else {
            if !source["target_id"].is_null() {
                return Err(fail("This choice does not have a target"));
            }
            None
        };
        (
            kind,
            pile,
            Some(instance),
            min,
            max,
            json!({"id":source_id, "instance_id":instance, "upgrade_level":source_row["upgrade_level"], "target_id":target}),
        )
    };
    let selected = if max == 1 && raw["selected"].is_null() {
        &[][..]
    } else {
        list(raw, "selected", 5)?
    };
    let can_confirm = raw["can_confirm"] == true;
    if raw["choice_kind"] != kind
        || raw["min_select"] != min
        || raw["max_select"] != max
        || raw["selected_count"] != selected.len()
        || selected.len() as u64 >= max
        || raw["can_cancel"] != false
        || (max == 1 && can_confirm)
        || (max > 1 && !raw["can_confirm"].is_boolean())
    {
        return Err(fail("The selection bounds or active confirmation differ"));
    }
    let candidates = if pile == "hand" {
        original
    } else {
        list(&b[pile], "cards", 256)?
    };

    let mut instances = BTreeSet::new();
    for selected_id in selected {
        let id = selected_id
            .as_u64()
            .filter(|id| *id > 0 && Some(*id) != instance)
            .ok_or_else(|| fail("Invalid already-selected instance"))?;
        if !instances.insert(id)
            || candidates.iter().filter(|c| c["instance_id"] == id).count() != 1
        {
            return Err(fail("An already-selected instance is absent or repeated"));
        }
    }
    let offers = list(raw, "cards", 32)?.iter().enumerate().map(|(index, row)| {
        let id = number(row, "instance_id", i64::MAX as u64)?;
        let upgrade = number(row, "upgrade_level", 16)?;
        let card = string(row, "id")?;
        let name = string(row, "name")?;
        if row["index"] != index || Some(id) == instance || !instances.insert(id)
            || id == 0
            || candidates.iter().filter(|c| c["instance_id"] == id && c["id"] == card && c["upgrade_level"] == upgrade).count() != 1
        {
            return Err(fail("An offered card is not the same instance and upgrade as in the pre-play hand"));
        }
        Ok(json!({"index":index, "instance_id":id, "id":card, "name":name, "upgrade_level":upgrade}))
    }).collect::<Result<Vec<_>>>()?;
    if offers.is_empty() && !can_confirm {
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
    if *version == 2 {
        current_frame["stable_features"] = json!(true);
    }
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
            "type":"advice_request", "advice_for":"combat_choice", "choice_version":version,
            "state_id":position, "game_version":b["game_version"], "mod_version":b["mod_version"],
            "floor":b["floor"], "act":b["act"], "player_count":1,
            "run_state":b["run_state"], "map":b["map"], "before":b,
            "source":normalized_source,
            "choice_kind":kind, "min_select":min, "max_select":max, "selected_count":selected.len(), "can_cancel":false,
            "selected":selected, "can_confirm":can_confirm,
            "cards":offers, "current":current_frame
        }),
    })
}

// There is no PlayCardAction to replay at turn start. The choice is already
// open in the game. Keep native hand order even when UI holders are reversed.
fn open_mittens(before: &Observation, run: &mut RunManager) -> Result<()> {
    // Validate the hand, enemy roster, costs and belt against the mirror.
    // The legal actions at this point are the picks checked below, not plays.
    engine::screen_actions(before, run)?;
    let fight = run
        .combat
        .as_mut()
        .ok_or_else(|| fail("Missing turn-start combat"))?;
    if !fight
        .relics
        .iter()
        .any(|r| r.kind == sts2_core::RelicKind::ToastyMittens && !r.is_melted)
        || fight.pending_cluster_resume.is_some()
    {
        return Err(fail("No active Toasty Mittens hook"));
    }
    let options = list(&before.board, "hand", 32)?
        .iter()
        .enumerate()
        .map(|(index, row)| {
            json!({"pile":"hand","index":index,
            "id":instinct_screens::registry_id(&row["id"]), "upgraded":row["upgrade_level"] == 1})
        })
        .collect::<Vec<_>>();
    mirror_state::open_injected_choice(fight, "exhaust_from_hand", &options, 1, 1, false, false)
        .map_err(|why| fail(&why))?;
    if !mirror_state::arm_turn_start_resume(fight, MITTENS).map_err(|why| fail(&why))? {
        return Err(fail("Cannot resume the Toasty Mittens selection"));
    }
    Ok(())
}

pub(super) fn prepare(obs: &Observation) -> Result<(RunManager, Vec<Value>, Vec<Value>)> {
    let _scope = Scope::enter(model::BUILD);
    let b = &obs.board;
    let before = Observation {
        context: Context::Combat,
        board: b["before"].clone(),
    };
    let mut run = engine::reconstruct(&before)?;
    let fight = run
        .combat
        .as_ref()
        .ok_or_else(|| fail("Missing pre-play combat"))?;
    let hand = list(&before.board, "hand", 32)?;
    let mut identities: BTreeMap<_, _> = fight.player.hand.iter().copied().zip(hand).collect();
    for (name, uids) in [
        ("discard_pile", &fight.player.discard),
        ("exhaust_pile", &fight.player.exhaust),
    ] {
        let cards = list(&before.board[name], "cards", 256)?;
        if match contracts()[string(&b["source"], "id")?]["pile"].as_str() {
            Some(pile) if pile == name => {
                cards.len() != uids.len()
                    || cards
                        .iter()
                        .any(|row| row["instance_id"].as_u64().is_none_or(|id| id == 0))
            }
            _ => false,
        } {
            return Err(fail("Visible pile identities are incomplete"));
        }
        identities.extend(uids.iter().copied().zip(cards));
    }
    let draw = fight.player.draw.clone();
    let discard = fight.player.discard.clone();
    let exhaust = fight.player.exhaust.clone();
    let rng = (fight.rng.clone(), fight.run_rng.clone());
    let powers: Vec<_> = fight.powers.iter().cloned().collect();
    let relics = fight.relics.clone();
    let played = if b["source"]["kind"] == "relic" {
        open_mittens(&before, &mut run)?;
        None
    } else {
        let (_, legal) = engine::checked_actions(&before, &run)?;
        let source = b["source"]["instance_id"].clone();
        let index = hand
            .iter()
            .position(|row| row["instance_id"] == source)
            .ok_or_else(|| fail("The manual source is missing"))?;
        let uid = fight.player.hand[index];
        let target_id = &b["source"]["target_id"];
        let intended = legal
            .iter()
            .find(|row| {
                let a = &row["action"];
                a["kind"] == "play"
                    && a["card"]["hand_index"] == index
                    && a["target"]["combat_id"] == *target_id
            })
            .ok_or_else(|| fail("The already-started play was not legal on the pre-play frame"))?;
        let play = BoardTargets::of(fight)
            .engine_action(&json!({"action":"play", "card_index":index,
        "target_index":intended["action"]["target"]["enemy_index"]}))
            .ok_or_else(|| fail("The native target is missing"))?;
        take_run_action(
            &mut run,
            &combat_to_rm(&play)
                .map_err(|_| fail("The native action could not identify the manual play"))?,
        )
        .map_err(|_| fail("The native engine could not reconstruct the manual play"))?;
        Some(uid)
    };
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
        || (b["choice_version"] == 2
            && (!fight.powers.iter().eq(powers.iter()) || fight.relics != relics))
        || fight.player.play.as_slice() != played.as_slice()
        || b["min_select"] != pending.min_select
        || b["max_select"] != pending.max_select
        || pending.can_skip != (b["min_select"] == 0)
        || !pending.picked.is_empty()
        || !matches!(
            (b["choice_kind"].as_str(), &pending.kind),
            (Some("upgrade"), ChoiceKind::UpgradeInHand)
                | (Some("exhaust"), ChoiceKind::ExhaustFromHand)
                | (Some("discard"), ChoiceKind::DiscardFromHand)
                | (Some("return"), ChoiceKind::AddFromDiscardToHand)
                | (Some("put_back"), ChoiceKind::PutBack)
                | (Some("retain"), ChoiceKind::ApplyRetainInHand)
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
    let selected = list(b, "selected", 5)?;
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
            let instance = &identity["instance_id"];
            if selected.contains(instance) {
                return Ok((instance.clone(), None));
            }
            let row = offers
                .iter()
                .find(|row| {
                    row["instance_id"] == identity["instance_id"]
                        && row["id"] == identity["id"]
                        && row["upgrade_level"].as_u64() == Some(u64::from(card.upgraded))
                })
                .ok_or_else(|| fail("Missing native selectable instance in the game"))?;
            Ok((instance.clone(), Some(row)))
        })
        .collect::<Result<Vec<_>>>()?;
    if mapped.len() != offers.len() + selected.len()
        || mapped
            .iter()
            .map(|(instance, _)| instance.as_u64())
            .collect::<BTreeSet<_>>()
            .len()
            != mapped.len()
    {
        return Err(fail("The full set of selectable instances differs"));
    }
    let mut picked = Vec::new();
    for instance in selected {
        let index = mapped
            .iter()
            .position(|(id, _)| id == instance)
            .ok_or_else(|| fail("The selected instance is not a native choice"))?;
        let index = u8::try_from(index).map_err(|_| fail("Invalid selected index"))?;
        picked.push(index);
        let _ = run.take_action(RunAction::CombatResolveChoice {
            option: Some(usize::from(index)),
        });
        if run
            .combat
            .as_ref()
            .and_then(|state| state.pending_choice.as_ref())
            .is_none_or(|current| current.picked.as_slice() != picked)
        {
            return Err(fail(
                "Applying an already selected instance crossed the current selection",
            ));
        }
    }
    let fight = run
        .combat
        .as_ref()
        .ok_or_else(|| fail("Missing combat choices"))?;
    let rows = legal_actions(fight);
    let rows = rows
        .as_array()
        .ok_or_else(|| fail("Missing native choices"))?;
    let engine_rows = rows
        .iter()
        .map(|action| combat_to_rm(action).map_err(|_| fail("Unknown native choice action")))
        .collect::<Result<Vec<_>>>()?;
    let can_confirm = b["can_confirm"] == true;
    if rows.len() != offers.len() + usize::from(can_confirm)
        || json!(engine_rows) != run_wire::available_actions(&run)
    {
        return Err(fail("Native choice action sets differ"));
    }
    let mut indices = BTreeSet::new();
    let actions = rows.iter().enumerate().map(|(i, a)| {
        let [picked] = list(a, "selection", 1)? else {
            if can_confirm && indices.insert(usize::MAX) {
                return Ok(json!({"action_id":i, "action":{"kind":"combat_choice_confirm","selected_count":selected.len()}}));
            }
            return Err(fail("Native confirmation differs from the active game button"));
        };
        let index = picked.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or_else(|| fail("Invalid native choice index"))?;
        let row = mapped.get(index).filter(|_| indices.insert(index)).and_then(|(_, row)| *row)
            .ok_or_else(|| fail("Missing or repeated native option"))?;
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
