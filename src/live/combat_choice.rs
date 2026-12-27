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
    match raw["choice_failure"].as_str() {
        Some("missing_source_witness") => {
            return Err(fail("No verified source action for this combat selection"));
        }
        Some(_) => {
            return Err(fail(
                "The active selector or its features differ from the observed source",
            ));
        }
        None => {}
    }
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
    let (kind, pile, instance, min, max, normalized_source) = if relic || source["kind"] == "power"
    {
        let n = original.len() as u64;
        let key = source_id.strip_suffix("_POWER").unwrap_or(source_id);
        let (kind, prompt, min, max) = if relic {
            for run in [&b["run_state"], &raw["run_state"]] {
                if list(run, "relics", 128)?
                    .iter()
                    .filter(|r| r["id"] == source_id)
                    .count()
                    != 1
                {
                    return Err(fail("Missing unique source relic"));
                }
            }
            match source_id {
                MITTENS if n >= 2 && raw["can_confirm"] == false => ("exhaust", "TO_EXHAUST", 1, 1),
                "GAMBLING_CHIP" if b["round"] == 1 && n > 0 => {
                    ("cycle", "GAMBLING_CHIP.selectionScreenPrompt", 0, n)
                }
                _ => return Err(fail("Not an active hand selection relic")),
            }
        } else {
            let (kind, prompt) = match key {
                "TYRANNY" => ("exhaust", "TO_EXHAUST"),
                "TOOLS_OF_THE_TRADE" => ("discard", "TO_DISCARD"),
                _ => return Err(fail("Unknown turn-start power")),
            };
            let mut active = list(&b["player"], "powers", 128)?.iter().filter(|r| {
                r["id"]
                    .as_str()
                    .is_some_and(|id| id.strip_suffix("_POWER").unwrap_or(id) == key)
            });
            let amount = number(
                active.next().ok_or_else(|| fail("Missing source power"))?,
                "amount",
                32,
            )?;
            if active.next().is_some() || amount == 0 || amount >= n {
                return Err(fail("Unexpected source power count"));
            }
            (kind, prompt, amount, amount)
        };
        if *version != 2
            || source["method"] != "FromHand"
            || source["prompt"] != prompt
            || ["instance_id", "upgrade_level", "target_id", "slot"]
                .iter()
                .any(|k| !source[*k].is_null())
            || raw["current"]["stable_features"] != true
            || list(raw, "cards", 128)?.len() + raw["selected"].as_array().map_or(0, Vec::len)
                != original.len()
        {
            return Err(fail("Missing turn-start hand selection witness"));
        }
        (
            kind,
            "hand",
            None,
            min,
            max,
            json!({"kind":source["kind"],"id":source_id,"method":"FromHand","prompt":prompt}),
        )
    } else {
        let contract = &contracts()[source_id];
        let kind = string(contract, "kind")
            .map_err(|_| fail("The source has no validated choice contract"))?;
        let pile = string(contract, "pile")?;
        if (*version == 1 && !matches!(source_id, "ARMAMENTS" | "BURNING_PACT" | "TRUE_GRIT"))
            || (*version == 2 && raw["current"]["stable_features"] != true)
        {
            return Err(fail("Missing the current model-feature witness"));
        }
        let potion = contract["potion"] == true;
        let (instance, mut normalized) = if potion {
            let slot = number(source, "slot", 15)?;
            if source["kind"] != "potion"
                || list(b, "potions", 16)?.get(slot as usize).is_none_or(|p| {
                    p["slot"] != slot
                        || p["id"] != source_id
                        || p["empty"] != false
                        || p["can_use"] != true
                })
                || !source["instance_id"].is_null()
                || !source["upgrade_level"].is_null()
            {
                return Err(fail("Missing usable potion in the witnessed slot"));
            }
            (None, json!({"kind":"potion","id":source_id,"slot":slot}))
        } else {
            if !source["kind"].is_null() {
                return Err(fail("Unknown combat choice source"));
            }
            let instance = number(source, "instance_id", i64::MAX as u64)?;
            let row = original
                .iter()
                .find(|r| r["instance_id"] == instance)
                .ok_or_else(|| fail("The played instance is missing from the pre-play hand"))?;
            if row["id"] != source_id
                || row["upgrade_level"] != source["upgrade_level"]
                || (!contract["upgrade"].is_null() && row["upgrade_level"] != contract["upgrade"])
            {
                return Err(fail("Source or upgrade mismatch"));
            }
            (
                Some(instance),
                json!({"id":source_id,"instance_id":instance,"upgrade_level":row["upgrade_level"]}),
            )
        };
        let mut min = contract["min"].as_u64().unwrap_or(1);
        let mut max = (source["upgrade_level"] == 1)
            .then(|| contract["upgradedMax"].as_u64())
            .flatten()
            .or_else(|| contract["max"].as_u64())
            .unwrap_or(1);
        let count = list(raw, "cards", 128)?.len() + raw["selected"].as_array().map_or(0, Vec::len);
        if source_id == "PREPARED" {
            min = max;
        }
        if contract["all"] == true {
            max = count as u64;
        }
        if contract["space"] == true {
            max = max.min(
                sts2_core::cards::HAND_LIMIT
                    .saturating_sub(list(&raw["current"], "hand", 32)?.len())
                    as u64,
            );
        }
        max = max.min(count as u64);
        min = min.min(max);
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
        if !potion {
            normalized["target_id"] = json!(target);
        }
        (kind, pile, instance, min, max, normalized)
    };
    let generated = pile == "generated";
    let selected = if max == 1 && raw["selected"].is_null() {
        &[][..]
    } else {
        list(raw, "selected", 32)?
    };
    let can_confirm = raw["can_confirm"] == true;
    if raw["choice_kind"] != kind
        || raw["min_select"] != min
        || raw["max_select"] != max
        || raw["selected_count"] != selected.len()
        || max == 0
        || selected.len() as u64 > max
        || (selected.len() as u64 == max && (!can_confirm || generated || max == 1))
        || raw["can_cancel"] != false
        || (generated
            && (max != 1 || min != 1 || !can_confirm || list(raw, "cards", 128)?.len() != 3))
        || (max == 1 && min > 0 && !generated && can_confirm)
        || (max > 1 && !raw["can_confirm"].is_boolean())
    {
        return Err(fail("The selection bounds or active confirmation differ"));
    }
    let combined;
    let candidates = if source_id == "PREPARED" {
        combined = original
            .iter()
            .chain(list(&b["draw_pile"], "cards", 256)?)
            .cloned()
            .collect::<Vec<_>>();
        let mut handles = BTreeSet::new();
        for row in &combined {
            let handle = number(row, "instance_id", i64::MAX as u64)?;
            if handle == 0 || !handles.insert(handle) {
                return Err(fail("Missing unique Prepared handle"));
            }
        }
        combined.as_slice()
    } else if pile == "hand" || generated {
        original
    } else {
        list(&b[pile], "cards", 256)?
    };

    let mut generated_ids = BTreeSet::new();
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
    let offers = list(raw, "cards", 128)?.iter().enumerate().map(|(index, row)| {
        let id = number(row, "instance_id", i64::MAX as u64)?;
        let upgrade = number(row, "upgrade_level", 16)?;
        let card = string(row, "id")?;
        let name = string(row, "name")?;
        if row["index"] != index || Some(id) == instance || !instances.insert(id)
            || id == 0
            || if generated {
                upgrade!=u64::from(matches!(source_id,"SPLASH"|"QUASAR") && source["upgrade_level"]==1) || !generated_ids.insert(card) || candidates.iter().any(|c|c["instance_id"]==id)
            } else { candidates.iter().filter(|c| c["instance_id"] == id && c["id"] == card && c["upgrade_level"] == upgrade).count() != 1 }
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
            "choice_screen":match pile {"generated"=>"NChooseACardSelectionScreen","hand"=>"NPlayerHand",_=>"NCombatPileCardSelectScreen"},
            "source":normalized_source,
            "choice_kind":kind, "min_select":min, "max_select":max, "selected_count":selected.len(), "can_cancel":false,
            "selected":selected, "can_confirm":can_confirm,
            "cards":offers, "current":current_frame
        }),
    })
}

// There is no PlayCardAction to replay at turn start. The choice is already
// open in the game. Keep native hand order even when UI holders are reversed.
fn open_turn_start(before: &Observation, run: &mut RunManager, b: &Value) -> Result<()> {
    engine::screen_actions(before, run)?;
    let fight = run
        .combat
        .as_mut()
        .ok_or_else(|| fail("Missing turn-start combat"))?;
    let id = string(&b["source"], "id")?;
    let key = id.strip_suffix("_POWER").unwrap_or(id);
    let kind = match key {
        MITTENS | "TYRANNY" => "exhaust_from_hand",
        "GAMBLING_CHIP" => "discard_from_hand_and_draw",
        "TOOLS_OF_THE_TRADE" => "discard_from_hand",
        _ => return Err(fail("Unsupported start trigger")),
    };
    if fight.pending_cluster_resume.is_some() {
        return Err(fail("Overlapping turn-start choices"));
    }
    let relic = b["source"]["kind"] == "relic";
    if relic {
        let r = sts2_wire::state_dict::relic_kind_from_python_name(id)
            .ok_or_else(|| fail("Unknown relic"))?;
        if !fight.relics.iter().any(|v| v.kind == r && !v.is_melted) {
            return Err(fail("Inactive source relic"));
        }
    } else {
        let power = sts2_wire::state_dict::power_kind_from_python_name(key)
            .ok_or_else(|| fail("Unknown power"))?;
        if b["max_select"] != fight.player_power_amount(power) {
            return Err(fail("Power stack mismatch"));
        }
    }
    let options = list(&before.board, "hand", 32)?
        .iter()
        .enumerate()
        .map(|(index, row)| {
            json!({"pile":"hand","index":index,
            "id":instinct_screens::registry_id(&row["id"]), "upgraded":row["upgrade_level"] == 1})
        })
        .collect::<Vec<_>>();
    let min = number(b, "min_select", 32)? as u8;
    let max = number(b, "max_select", 32)? as u8;
    mirror_state::open_injected_choice(fight, kind, &options, min, max, min == 0, false)
        .map_err(|why| fail(&why))?;
    let armed = if relic {
        mirror_state::arm_turn_start_resume(fight, id)
    } else {
        mirror_state::arm_turn_start_resume_after_power(fight, key)
    };
    if !armed.map_err(|why| fail(&why))? {
        return Err(fail("Cannot resume turn-start choice"));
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
        ("draw_pile", &fight.player.draw),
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
    let mut draw = fight.player.draw.clone();
    let discard = fight.player.discard.clone();
    let exhaust = fight.player.exhaust.clone();
    let mut rng = (fight.rng.clone(), fight.run_rng.clone());
    // BeforeCardPlayed arms transient counters without changing public power stacks.
    // Predict exactly this upstream transition on an isolated copy. The actual
    // action still runs once, and all other power mutations remain disallowed.
    let mut powers = if b["source"]["id"] == "HOLOGRAM" {
        let mut expected = fight.clone();
        sts2_core::hooks::arm_storm_snapshot(&mut expected);
        expected.powers
    } else {
        fight.powers.clone()
    };
    if matches!(b["source"]["id"].as_str(), Some("SURVIVOR" | "PREPARED"))
        && fight.player_power_amount(sts2_core::PowerKind::Afterimage) > 0
    {
        // Only accept the BeforeCardPlayed snapshot, never the later block
        // grant. The full powers comparison rejects all other mutations.
        let mut expected = fight.clone();
        let card = hand
            .iter()
            .position(|r| r["instance_id"] == b["source"]["instance_id"])
            .ok_or_else(|| fail("Missing source"))?;
        let cost = hand[card]["effective_cost"]
            .as_i64()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| fail("Missing source cost"))?;
        sts2_core::hooks::dispatch_before_card_played_powers_for_card(
            &mut expected,
            cost,
            false,
            Some(fight.player.hand[card]),
        );
        for p in &mut powers {
            if p.kind == sts2_core::PowerKind::Afterimage {
                p.counter = expected
                    .powers
                    .iter()
                    .find(|q| q.id == p.id && q.kind == p.kind)
                    .ok_or_else(|| fail("Missing Afterimage snapshot"))?
                    .counter;
            }
        }
    }
    let relics = fight.relics.clone();
    let played = if matches!(b["source"]["kind"].as_str(), Some("relic" | "power")) {
        open_turn_start(&before, &mut run, b)?;
        None
    } else if b["source"]["kind"] == "potion" {
        let (rows, legal) = engine::checked_actions(&before, &run)?;
        let index = legal
            .iter()
            .position(|row| {
                let a = &row["action"];
                a["kind"] == "potion"
                    && a["slot"] == b["source"]["slot"]
                    && a["id"] == b["source"]["id"]
                    && a["target"].is_null()
            })
            .ok_or_else(|| fail("Potion unavailable before selection"))?;
        let action = combat_to_rm(
            &rows[legal[index]["action_id"]
                .as_u64()
                .ok_or_else(|| fail("Missing potion index"))? as usize],
        )
        .map_err(|_| fail("Native potion slot missing"))?;
        if !matches!(
            sts2_wire::emit::run_action_from_value(&action),
            Ok(RunAction::DrinkPotion { target: None, .. })
        ) {
            return Err(fail("Unexpected potion target"));
        }
        take_run_action(&mut run, &action).map_err(|_| fail("Cannot replay potion prologue"))?;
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
        if b["source"]["id"] == "PREPARED" {
            // The producer assigns handles independently of the face-down
            // order. Only move cards already seen in the new hand to the
            // front of the private, canonical bag. Never simulate a shuffle.
            let n = if b["source"]["upgrade_level"] == 1 {
                2
            } else {
                1
            };
            let shown = list(&b["current"], "hand", 32)?;
            let retained = hand.len() - 1;
            if shown.len() != retained + n
                || draw.len() < n
                || b["min_select"] != n
                || b["max_select"] != n
            {
                return Err(fail("Prepared needs the complete observed draw"));
            }
            let mut prefix = Vec::new();
            for id in &shown[retained..] {
                let pos = draw
                    .iter()
                    .position(|u| identities.get(u).is_some_and(|r| r["instance_id"] == *id))
                    .ok_or_else(|| fail("Prepared draw not in witnessed bag"))?;
                let drawn = draw.remove(pos);
                let native =
                    card_by_uid(&fight.cards, drawn).ok_or_else(|| fail("Missing drawn card"))?;
                if native.card_id.to_python_name()
                    != instinct_screens::registry_id(&identities[&drawn]["id"])
                    || identities[&drawn]["upgrade_level"] != native.upgrade_level()
                {
                    return Err(fail("Prepared card differs"));
                }
                prefix.push(drawn);
            }
            let private = run
                .combat
                .as_mut()
                .ok_or_else(|| fail("Missing Prepared combat"))?;
            if private.player.deferred_draw_order {
                for &uid in prefix.iter().rev() {
                    sts2_core::cards::pin_top(&mut private.player, uid);
                }
            }
            private.player.draw = prefix.into_iter().chain(draw.iter().copied()).collect();
        }
        take_run_action(
            &mut run,
            &combat_to_rm(&play)
                .map_err(|_| fail("The native action could not identify the manual play"))?,
        )
        .map_err(|_| fail("The native engine could not reconstruct the manual play"))?;
        Some(uid)
    };
    let offers = list(b, "cards", 128)?;
    let generated = matches!(
        b["choice_kind"].as_str(),
        Some("generated" | "generated_free")
    );
    if b["source"]["id"] == "SEEKER_STRIKE" {
        // Only the subset ALREADY offered by the grid is known. Bind every
        // displayed instance to the canonical bag, never to its draw order.
        let fight = run
            .combat
            .as_mut()
            .ok_or_else(|| fail("Missing draw choice"))?;
        let parked = fight
            .pending_choice
            .as_ref()
            .ok_or_else(|| fail("Missing subset"))?;
        if parked.kind != ChoiceKind::AddFromDrawByType
            || parked.can_skip
            || parked.min_select != 1
            || parked.max_select != 1
            || parked.options.len() != offers.len()
        {
            return Err(fail("Draw subset size or bounds differ"));
        }
        let bag = list(&before.board["draw_pile"], "cards", 256)?;
        let options=offers.iter().map(|r|{
            let index=bag.iter().position(|c|c["instance_id"]==r["instance_id"])
                .ok_or_else(||fail("Unknown instance in offered subset"))?;
            Ok(json!({"pile":"draw","index":index,"id":r["id"],"upgraded":r["upgrade_level"]==1}))
        }).collect::<Result<Vec<_>>>()?;
        mirror_state::open_injected_choice(
            fight,
            "add_from_draw_by_type",
            &options,
            1,
            1,
            false,
            true,
        )
        .map_err(|_| fail("Mismatched draw subset"))?;
        rng.1.combat_card_selection = fight.run_rng.combat_card_selection.clone();
    }
    if generated {
        // Only a private synthetic generation stream may advance. Discard its
        // samples and keep the exact order already mounted by the game.
        let fight = run
            .combat
            .as_mut()
            .ok_or_else(|| fail("Missing generated choice"))?;
        let parked = fight
            .pending_choice
            .as_ref()
            .ok_or_else(|| fail("No generated choice"))?;
        if parked.options.len() != offers.len()
            || !parked.can_skip
            || parked.min_select != 1
            || parked.max_select != 1
            || !matches!(
                (b["choice_kind"].as_str(), parked.kind),
                (Some("generated"), ChoiceKind::AddGeneratedToHand)
                    | (Some("generated_free"), ChoiceKind::AddGeneratedFreeToHand)
            )
        {
            return Err(fail("Generation contract differs from native screen"));
        }
        let options = offers
            .iter()
            .map(|r| json!({"id":r["id"],"upgraded":r["upgrade_level"]==1}))
            .collect::<Vec<_>>();
        let name = if parked.kind == ChoiceKind::AddGeneratedToHand {
            "add_generated_to_hand"
        } else {
            "add_generated_free_to_hand"
        };
        mirror_state::open_injected_choice(fight, name, &options, 1, 1, true, true)
            .map_err(|_| fail("Unknown generated option"))?;
        rng.1.combat_card_generation = fight.run_rng.combat_card_generation.clone();
    }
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
        || pending.can_skip != (generated || b["min_select"] == 0)
        || !pending.picked.is_empty()
        || !matches!(
            (b["choice_kind"].as_str(), &pending.kind),
            (Some("upgrade"), ChoiceKind::UpgradeInHand)
                | (Some("exhaust"), ChoiceKind::ExhaustFromHand)
                | (Some("discard"), ChoiceKind::DiscardFromHand)
                | (Some("return"), ChoiceKind::AddFromDiscardToHand)
                | (Some("put_back"), ChoiceKind::PutBack)
                | (Some("retain"), ChoiceKind::ApplyRetainInHand)
                | (Some("generated"), ChoiceKind::AddGeneratedToHand)
                | (Some("generated_free"), ChoiceKind::AddGeneratedFreeToHand)
                | (Some("draw"), ChoiceKind::AddFromDrawToHand)
                | (Some("draw_type"), ChoiceKind::AddFromDrawByType)
                | (Some("soul"), ChoiceKind::TransformDrawCardToSoul)
                | (Some("dive"), ChoiceKind::TransformDrawCardsToMinionDiveBomb)
                | (
                    Some("sacrifice"),
                    ChoiceKind::TransformInHandToMinionSacrifice
                )
                | (Some("strike"), ChoiceKind::TransformInHandToMinionStrike)
                | (Some("clone"), ChoiceKind::CloneChosenCardNextTurn)
                | (Some("ethereal"), ChoiceKind::ApplyEtherealInHand)
                | (Some("sly"), ChoiceKind::ApplySlyInHand)
                | (Some("transfigure"), ChoiceKind::TransfigureCardInHand)
                | (Some("free"), ChoiceKind::MakeFreeInHand)
                | (Some("cycle"), ChoiceKind::DiscardFromHandAndDraw)
                | (Some("return_free"), ChoiceKind::AddFromDiscardFree)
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

    let selected = list(b, "selected", 32)?;
    let mapped = pending
        .options
        .iter()
        .enumerate()
        .map(|(i, option)| {
            if generated {
                let row = &offers[i];
                if option.card_uid.is_some()
                    || option.card_id.to_python_name() != instinct_screens::registry_id(&row["id"])
                    || row["upgrade_level"] != u8::from(option.upgraded)
                {
                    return Err(fail("Generated option differs from display"));
                }
                use sts2_core::cards::CardType;
                let required = match b["source"]["id"].as_str() {
                    Some("POWER_POTION") => Some(CardType::Power),
                    Some("ATTACK_POTION" | "SPLASH") => Some(CardType::Attack),
                    Some("SKILL_POTION") => Some(CardType::Skill),
                    _ => None,
                };
                if let Some(expected) = required
                    && sts2_core::build_card_for_version(option.card_id, false, model::BUILD)
                        .is_none_or(|card| card.card_type != expected)
                {
                    return Err(fail("Wrong generated card type for this source"));
                }
                return Ok((row["instance_id"].clone(), Some(row)));
            }
            let uid = option
                .card_uid
                .ok_or_else(|| fail("A native offer lacks a card UID"))?;
            let identity = identities
                .get(&uid)
                .ok_or_else(|| fail("The native offered instance was not witnessed"))?;
            let card = card_by_uid(&fight.cards, uid)
                .ok_or_else(|| fail("Missing offered native card"))?;
            let instance = &identity["instance_id"];
            if card.card_id.to_python_name() != instinct_screens::registry_id(&identity["id"])
                || identity["upgrade_level"] != card.upgrade_level()
            {
                return Err(fail("Native pile order or upgrade differs"));
            }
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
    let full = selected.len() == usize::from(pending.max_select);
    let mut picked = Vec::new();
    for instance in selected {
        let index = mapped
            .iter()
            .position(|(id, _)| id == instance)
            .ok_or_else(|| fail("The selected instance is not a native choice"))?;
        let index = u8::try_from(index).map_err(|_| fail("Invalid selected index"))?;
        if full && picked.len() + 1 == selected.len() {
            // The UI can wait for an explicit confirm where the simulator
            // would resolve the final pick immediately. Never resolve it here.
            let state = run
                .combat
                .as_ref()
                .ok_or_else(|| fail("Choice ended before confirmation"))?;
            let legal = legal_actions(state);
            let native = legal
                .as_array()
                .ok_or_else(|| fail("No confirmation choices"))?;
            let rm = native
                .iter()
                .map(combat_to_rm)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| fail("Unknown confirmation action"))?;
            if json!(rm) != run_wire::available_actions(&run) || b["can_confirm"] != true {
                return Err(fail("Missing explicit confirmation"));
            }
            let last = native
                .iter()
                .find(|row| row["selection"] == json!([index]))
                .ok_or_else(|| fail("The final selected card is not legal"))?
                .clone();
            return Ok((
                run,
                vec![last],
                vec![
                    json!({"action_id":0,"action":{"kind":"combat_choice_confirm","selected_count":selected.len()}}),
                ],
            ));
        }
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
    let decision = match Driver::new(0).peek(&mut run) {
        Next::Decision(d) => d,
        Next::Forced(step) if step.kind == sts2_e2e::env::ApplyKind::Combat => {
            // Instinct collapses equivalent options into a single class. Use
            // exactly its representative while retaining every legal instance.
            let index = rows
                .iter()
                .position(|row| combat_to_rm(row).ok().as_ref() == Some(&step.action))
                .ok_or_else(|| fail("Forced representative missing from displayed options"))?;
            return Ok(json!({"status":"forced","legal_actions":actions,"forced_action_id":index}));
        }
        _ => return Err(fail("Instinct did not expose a combat choice")),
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
