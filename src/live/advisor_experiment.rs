//! Simulator-only architecture comparison. No socket or live entry point.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Instant,
};

use serde_json::{Value, json};
use sts2_advisor::{
    advisor_mirror::AdvisorMirror,
    board_targets::BoardTargets,
    display_names::Names,
    graft,
    instinct::combat_form,
    instinct_advisor::{Context as AdvisorContext, InstinctAdvisor},
    instinct_combat,
};
use sts2_core::event_log::{EventLogEntry, LogCreature};
use sts2_core::monster_ai::WireInstanceState;
use sts2_core::{CombatState, card_by_uid, creature_by_id, run_manager::RunManager};
use sts2_e2e::{
    env::{ApplyKind, Driver, Next},
    net::{E2eNet, PolicyRow, argmax},
};
use sts2_wire::{emit, emit::run_manager as run_wire};

use super::{engine::Action, relics, sim_observation};
use crate::{Failure, Result, model};

fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn failure(code: &'static str, detail: impl ToString) -> Failure {
    Failure::new(code, detail.to_string())
}

fn remove(v: &mut Value, keys: &[&str]) {
    if let Some(obj) = v.as_object_mut() {
        for key in keys {
            obj.remove(*key);
        }
    }
}

fn seedless(board: &mut Value) {
    remove(board, &["seed", "rng", "coop_rng", "combat_log", "brain"]);
    board["seedless"] = json!(true);
    board["act1"] = json!(match board["act_name"].as_str() {
        Some("Underdocks") => "underdocks",
        _ => "overgrowth",
    });
}

type Actions = BTreeSet<Action>;

fn action(value: &Value) -> Result<Action> {
    let mut value = value.clone();
    if value.get("target_index").is_none() {
        value["target_index"] = Value::Null;
    }
    Action::from_engine(&value)
}

fn combat_action(value: &Value) -> Value {
    // Decision members use combat form. Class resolution and the action
    // stream use run form, with the same verb but a different belt-slot key.
    if value["action"] == "drink_potion" && value["slot"].is_u64() {
        value.clone()
    } else {
        combat_form(value)
    }
}

pub(super) fn board_actions(cs: &CombatState) -> Result<Actions> {
    let targets = BoardTargets::of(cs);
    rows(&emit::legal_actions(cs))
        .iter()
        .map(|a| {
            targets
                .board_action(a)
                .ok_or_else(|| failure("target_mapping", "No active board target"))
                .and_then(|a| action(&a))
        })
        .collect()
}

fn visible_hand(cs: &CombatState) -> Vec<(sts2_core::cards::CardId, u8)> {
    cs.player
        .hand
        .iter()
        .filter_map(|&uid| card_by_uid(&cs.cards, uid))
        .map(|c| (c.card_id, c.upgrade_level()))
        .collect()
}

fn visible_enemies(cs: &CombatState) -> Vec<(Option<sts2_core::MonsterKind>, i32, i32)> {
    cs.enemy_uids
        .iter()
        .enumerate()
        .filter(|(i, _)| cs.active_ordinal_of_enemy(*i).is_some())
        .filter_map(|(_, uid)| creature_by_id(&cs.creatures, uid.0))
        .map(|c| (c.species, c.current_hp, c.block))
        .collect()
}

// Projection of the native simulator into a stock producer frame, not a
// capture. These are the pinned importer's own named DynamicVar carriers.
fn stock_power_vars(board: &mut Value, wire: &Value) {
    for (p, native) in board.as_array_mut().into_iter().flatten().zip(rows(wire)) {
        let key = match p["id"].as_str().unwrap_or_default() {
            "CRIMSON_MANTLE" | "INFERNO" => "SelfDamage",
            "SKITTISH" => "HasGainedBlockThisTurn",
            "SURROUNDED" => "Facing",
            "TORIC_TOUGHNESS" => "Block",
            "POSSESS_STRENGTH" | "POSSESS_SPEED" => "Stolen",
            "THE_BOMB" => "Damage",
            "PAINFUL_STABS" => "ExtraMultiClawCount",
            "VOID_FORM" => "VoidFormCardsPlayedThisTurn",
            _ => continue,
        };
        p["vars"][key] = native["counter"].clone();
    }
}

fn stock_board(
    rm: &RunManager,
    cs: &CombatState,
    actions: &Value,
    log_offset: usize,
) -> Result<Value> {
    let wire = emit::combat_state_to_value(cs).map_err(|e| failure("stock_projection", e))?;
    let mut frame = sim_observation::combat_from(rm, cs, actions)?;
    // These numeric simulator seeds do not have a producer's text seed.
    // Upstream grafts the real visible map through its seedless entry point.
    // The stock COMBAT importer still sees the simulator's actual cursors.
    seedless(&mut frame);
    frame["seed"] = json!(format!("SIM{}", rm.seed));
    frame["rng"] = wire["rng"].clone();
    frame["brain"] = json!("instinct");
    frame["combat_log"] = json!(
        cs.combat_log
            .event_log
            .rows()
            .iter()
            .skip(log_offset)
            .map(|r| run_wire::event_row_to_value(r, Some(rm.character_id)))
            .collect::<Vec<_>>()
    );
    stock_power_vars(&mut frame["player"]["powers"], &wire["player"]["powers"]);
    if let Some(relics) = frame["run_state"]["relics"].as_array_mut() {
        for row in relics {
            if relics::id(row).is_some_and(relics::has_private_latch)
                && let Some(native) = rows(&wire["player"]["relics"])
                    .iter()
                    .find(|r| r["id"] == row["id"])
            {
                row["counter"] = native.get("counter").cloned().unwrap_or(json!(0));
            }
        }
    }
    if let Some(enemies) = frame["enemies"].as_array_mut() {
        for (enemy, native) in enemies.iter_mut().zip(rows(&wire["encounter"])) {
            // C# names the CURRENT rolled move and the completed moves, not
            // the Rust AI's internal full state dict.
            enemy["next_move_id"] = native["move_state"].clone();
            let uid = enemy["combat_id"].as_u64();
            let mut moves: Vec<_> = cs
                .combat_log
                .event_log
                .rows()
                .iter()
                .rev()
                .filter_map(|r| match r.entry {
                    EventLogEntry::MonsterMove {
                        monster: LogCreature::Monster { uid: id, .. },
                        move_id,
                    } if Some(u64::from(id)) == uid => Some(move_id),
                    _ => None,
                })
                .take(5)
                .collect();
            moves.reverse();
            enemy["move_history"] = json!(moves);
            for key in ["fabricator_last_spawned", "curse_of_knowledge_counter"] {
                if let Some(value) = native.get(key) {
                    enemy[key] = value.clone();
                }
            }
            stock_power_vars(&mut enemy["powers"], &native["powers"]);
        }
        let targets = BoardTargets::of(cs);
        let mut i = 0;
        enemies.retain(|_| {
            let present = targets.to_board(i).is_some();
            i += 1;
            present
        });
        for card in frame["hand"].as_array_mut().into_iter().flatten() {
            card["valid_target_indices"] = json!(
                rows(&card["valid_target_indices"])
                    .iter()
                    .filter_map(|t| targets.to_board(t.as_i64()?))
                    .collect::<Vec<_>>()
            );
        }
    }
    Ok(frame)
}

fn project_swipes(frame: &mut Value, rm: &RunManager, cs: &CombatState) -> Result<()> {
    for enemy in frame["enemies"].as_array_mut().into_iter().flatten() {
        if super::observation::monster_kind(enemy) != Some(sts2_core::MonsterKind::ThievingHopper) {
            continue;
        }
        let holds = cs.swipe_stolen.iter().filter(|s| {
            !s.reclaimed && Some(u64::from(s.thief.get())) == enemy["combat_id"].as_u64()
        });
        enemy["stolen_cards"] = Value::Array(
            holds
                .map(|stolen| {
                    let deck = stolen
                        .deck_index
                        .and_then(|i| rm.run_state.master_deck.get(i))
                        .filter(|card| card.card_id == stolen.card_id)
                        .ok_or_else(|| failure("stock_projection", "Missing stolen DeckVersion"))?;
                    let mut version = super::sim_observation::card_model(deck);
                    version["upgraded"] = json!(deck.upgraded);
                    Ok(json!({
                        "id":stolen.card_id.to_python_name(),
                        "upgraded":stolen.upgraded,
                        "deck_version":version
                    }))
                })
                .collect::<Result<_>>()?,
        );
    }
    if !cs.swipe_stolen.is_empty() {
        let deck = &rm.run_state.master_deck;
        let missing = cs.unreclaimed_stolen_deck_indices(deck);
        frame["run_state"]["master_deck"] = json!(
            deck.iter()
                .enumerate()
                .filter(|(index, _)| !missing.contains(index))
                .map(|(_, card)| super::sim_observation::card_model(card))
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}

// summon_pet stores the Legion in the creature arena, not in Osty's slot.
// Supply the same two independent witnesses as the SM-02 observer.
fn project_legion(frame: &mut Value, cs: &CombatState) -> Result<()> {
    use sts2_core::{MonsterKind, RelicKind};
    let invalid = || failure("native_current_pet", "Incomplete simulator Legion state");
    let mut pets = cs
        .creatures
        .iter()
        .filter(|c| c.species == Some(MonsterKind::PaelsLegion));
    let mut relics = cs
        .relics
        .iter()
        .filter(|r| r.kind == RelicKind::PaelsLegion);
    let (pet, relic) = match (pets.next(), relics.next()) {
        (None, None) => return Ok(()),
        (Some(p), Some(r)) if pets.next().is_none() && relics.next().is_none() => (p, r),
        _ => return Err(invalid()),
    };
    if relic.is_melted
        || relic.counter < 0
        || !pet.powers.is_empty()
        || pet.intent.is_some()
        || pet.ai.is_some()
        || pet.intent_history != Default::default()
        || cs.enemy_uids.iter().any(|u| u.0 == pet.id)
    {
        return Err(invalid());
    }
    let row = frame["run_state"]["relics"]
        .as_array_mut()
        .and_then(|rows| {
            rows.iter_mut()
                .find(|r| super::relics::id(r) == Some(sts2_core::RelicId::PaelsLegion))
        })
        .ok_or_else(invalid)?;
    row["status"] = json!(if relic.counter == 0 {
        "active"
    } else {
        "normal"
    });
    row["counter"] = json!((relic.counter > 0).then_some(relic.counter));
    let id = MonsterKind::PaelsLegion.python_name();
    frame["pets"]
        .as_array_mut()
        .ok_or_else(invalid)?
        .push(json!({
            "id":id,"name":id,"combat_id":pet.id.get(),"hp":pet.current_hp,
            "max_hp":pet.max_hp,"block":pet.block,"is_alive":pet.current_hp>0,
            "is_hittable":pet.current_hp>0,"powers":[],"intents":[],"move_history":[]
        }));
    Ok(())
}

pub(super) fn allchar_frame(rm: &RunManager, cs: &CombatState) -> Result<Value> {
    use sts2_core::CharacterId;
    let actions = emit::legal_actions(cs);
    let mut frame = stock_board(rm, cs, &actions, 0)?;
    seedless(&mut frame);
    frame["native_current"] = json!(super::native_current::VERSION);
    let available = frame["available_actions"]
        .as_array_mut()
        .expect("action verbs");
    if !available.contains(&json!("PLAY")) {
        available.push(json!("PLAY"));
    }
    for enemy in frame["enemies"].as_array_mut().into_iter().flatten() {
        enemy["current_move"] = enemy["next_move_id"].take();
    }
    project_swipes(&mut frame, rm, cs)?;
    let wire = emit::combat_state_to_value(cs).map_err(|e| failure("stock_projection", e))?;
    // The pinned simulator emitter falls back to Amount for this power.
    // The actual producer publishes DisplayAmount, the remaining budget.
    for enemy in frame["enemies"].as_array_mut().into_iter().flatten() {
        let Some(native) = rows(&wire["encounter"])
            .iter()
            .find(|e| e["uid"] == enemy["combat_id"])
        else {
            continue;
        };
        for power in enemy["powers"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter(|p| matches!(p["id"].as_str(), Some("HARDENED_SHELL" | "THIEVERY")))
        {
            let current = rows(&native["powers"])
                .iter()
                .find(|p| p["name"] == power["id"])
                .ok_or_else(|| failure("stock_projection", "Missing original enemy power"))?;
            let spent = current["counter"]
                .as_i64()
                .ok_or_else(|| failure("stock_projection", "Missing enemy power accumulator"))?;
            if power["id"] == "THIEVERY" {
                power["vars"]["Gold"] = json!(spent);
            } else {
                let amount = current["amount"]
                    .as_i64()
                    .ok_or_else(|| failure("stock_projection", "Missing shell amount"))?;
                power["display_amount"] = json!(amount - spent);
            }
        }
    }
    let player = &wire["player"];
    if rm.character_id == CharacterId::Regent {
        frame["player"]["stars"] = json!(cs.player.stars);
    }
    if rm.character_id == CharacterId::Defect {
        frame["orb_capacity"] = json!(cs.player.orbs.capacity);
        frame["orbs"] = json!(rows(&player["orbs"]).iter().map(|orb| {
            let kind = orb["type"].as_str().expect("upstream orb type");
            let id = format!("{}_ORB", kind.to_ascii_uppercase());
            json!({"id":id,"name":id,"passive_value":orb["passive"],"evoke_value":orb["evoke"]})
        }).collect::<Vec<_>>());
    }
    if let Some(pet) = cs
        .player
        .pet_uid
        .and_then(|uid| creature_by_id(&cs.creatures, uid.0))
    {
        let osty = &player["osty"];
        if rm.character_id == CharacterId::Necrobinder && osty.is_object() {
            frame["pets"] = json!([{"id":"OSTY","name":"OSTY","combat_id":pet.id.get(),
                "hp":osty["hp"],"max_hp":osty["max_hp"],"block":osty["block"],
                "is_alive":osty["alive"],"is_hittable":osty["alive"],"powers":[],"intents":[]}]);
        }
    }
    project_legion(&mut frame, cs)?;
    for (name, uids) in [
        ("hand", cs.player.hand.as_slice()),
        ("draw_pile", cs.player.draw.as_slice()),
        ("discard_pile", cs.player.discard.as_slice()),
        ("exhaust_pile", cs.player.exhaust.as_slice()),
        ("play_pile", cs.player.play.as_slice()),
    ] {
        let hand = name == "hand";
        let cards = if hand {
            &mut frame[name]
        } else {
            &mut frame[name]["cards"]
        };
        for ((card, &uid), w) in cards
            .as_array_mut()
            .into_iter()
            .flatten()
            .zip(uids)
            .zip(rows(&wire["deck"][name]))
        {
            let c = card_by_uid(&cs.cards, uid)
                .ok_or_else(|| failure("stock_projection", "Missing card"))?;
            let costs_x = super::native_current::game_costs_x(c);
            if hand {
                card["instance_id"] = json!(u64::from(uid.get()) + 1);
                card["costs_x"] = json!(costs_x);
            }
            if costs_x {
                card["effective_cost"] = json!(cs.player.energy.max(0));
            }
            if w["base_star_cost"].as_i64().is_some_and(|cost| cost > 0) {
                card["star_cost"] = json!(sts2_core::effective_star_cost(c));
                let mut persistent = *c;
                persistent.set_combat_var(sts2_core::cards::VarKey::StarCostFreeThisTurn, 0);
                card["persistent_star_cost"] = json!(sts2_core::effective_star_cost(&persistent));
            }
            if ["flags", "pile_flags"]
                .iter()
                .any(|key| rows(&w[key]).contains(&json!("sly")))
            {
                card["sly"] = json!(true);
            }
            if ["flags", "pile_flags"]
                .iter()
                .any(|key| rows(&w[key]).contains(&json!("sly_turn")))
            {
                card["sly_this_turn"] = json!(true);
            }
        }
    }
    let targets = BoardTargets::of(cs);
    for potion in frame["potions"].as_array_mut().into_iter().flatten() {
        // The target registry omits some potions whose actual legal action
        // explicitly has no target (Ambergris). Trust the action emitter in
        // this simulator projection. The live game still provides its own witness.
        if potion["target_type"] == "Unknown" && potion["can_use"] == true {
            let slot = &potion["slot"];
            let mut eligible = rows(&actions)
                .iter()
                .filter(|a| a["action"] == "drink_potion" && a["slot"] == *slot);
            if eligible.clone().next().is_some()
                && eligible.all(|a| a.get("target_index").is_some_and(Value::is_null))
            {
                potion["target_type"] = json!("None");
            }
        }
        if let Some(indices) = potion.get_mut("valid_target_indices") {
            *indices = json!(
                rows(indices)
                    .iter()
                    .filter_map(|t| targets.to_board(t.as_i64()?))
                    .collect::<Vec<_>>()
            );
        }
    }
    frame["run_state"]["potions"] = frame["potions"].clone();
    use super::native_current::{ENERGY_SPENT, FINISHED_PLAYS, observes_card};
    if observes_card(&frame, "HELIX_DRILL") {
        frame["player"][ENERGY_SPENT] = json!(cs.combat_log.energy_spent_this_turn);
    }
    if observes_card(&frame, "GOLD_AXE") {
        frame["player"][FINISHED_PLAYS] = json!(cs.combat_log.player_card_plays_this_combat);
    }
    Ok(frame)
}

/// A fresh run context from the public map. The only rich input is the
/// current combat; no real run manager or future run queue reaches policy.
pub(super) fn candidate_run(frame: &Value, source: &CombatState) -> Result<RunManager> {
    let mut visible = frame.clone();
    seedless(&mut visible);
    let (mut rm, notes) = graft::graft_run(&visible, model::BUILD.as_str())
        .map_err(|e| failure("candidate_graft", format!("{e:?}")))?;
    if !notes.is_empty() {
        return Err(failure("candidate_graft_notes", notes.join(" | ")));
    }
    let mut current = source.clone();
    for ai in current.creatures.iter_mut().filter_map(|c| c.ai.as_mut()) {
        if ai.forced_next_state().is_none() {
            continue;
        }
        if ai.current_move_opt().is_none() {
            return Err(failure(
                "candidate_future_override",
                "No settled current move to retain",
            ));
        }
        let log = ai.wire_move_log();
        let state = WireInstanceState {
            log: &log,
            performed_first_move: Some(ai.performed_first_move()),
            performed: Some(ai.performed_at_least_once()),
            forced: Some(ai.current_forced()),
            counter: Some(ai.counter()),
            forced_next: None,
        };
        // Reinstalling the current move clears the queued override. Restore
        // only the bookkeeping for the current and already performed moves.
        ai.force_current_state(ai.current_state_id());
        ai.restore_wire_instance_state(&state);
    }
    // Replace the whole run RNG, including cursors that are not reset by
    // belief_root. Clear pins so no committed draw order enters this test.
    current.run_rng = rm.run_state.rng.clone();
    current.enemy_side_capture = None;
    current.enemy_side_replay = None;
    current.player.pinned_top.clear();
    current.player.pinned_bottom.clear();
    sts2_core::blindfold::belief_root(&mut current, 0);
    if let Some(note) = instinct_combat::enter_live_combat(
        &mut rm,
        current,
        &visible,
        instinct_combat::room_kind(&visible),
    ) {
        return Err(failure("candidate_encounter", note));
    }
    Ok(rm)
}

#[derive(PartialEq)]
pub(super) struct FirstPolicy {
    action: Action,
    classes: Vec<usize>,
    members: Vec<Vec<usize>>,
    row: Option<PolicyRow>,
    logits: Vec<f32>,
}

pub(super) fn policy_probability_distance(a: &FirstPolicy, b: &FirstPolicy) -> Option<f64> {
    if a.classes != b.classes
        || a.members != b.members
        || a.logits.is_empty()
        || b.logits.is_empty()
    {
        return None;
    }
    let a = sts2_e2e::net::softmax(&a.logits);
    let b = sts2_e2e::net::softmax(&b.logits);
    Some(a.iter().zip(b).map(|(x, y)| (x - y).abs()).sum::<f64>() / 2.0)
}

pub(super) fn policy_difference(expected: &FirstPolicy, other: &FirstPolicy) -> Vec<String> {
    let mut fields = Vec::new();
    if expected.action != other.action {
        fields.push("preferred action".into());
    }
    if expected.classes != other.classes || expected.members != other.members {
        fields.push("action classes".into());
    }
    match (&expected.row, &other.row) {
        (Some(a), Some(b)) if a != b => {
            fields.extend(super::compatibility::different_token_fields(a, b))
        }
        (None, Some(_)) | (Some(_), None) => fields.push("row presence".into()),
        _ => {}
    }
    if expected.logits != other.logits {
        fields.push("logits".into());
    }
    fields
}

pub(super) fn candidate_policy(
    net: &E2eNet,
    mut rm: RunManager,
    expected: &Actions,
) -> Result<FirstPolicy> {
    let cs = rm
        .combat
        .as_ref()
        .ok_or_else(|| failure("candidate_board", "No combat"))?;
    if board_actions(cs)? != *expected {
        return Err(failure(
            "candidate_legality",
            "Full action/target set differs from producer",
        ));
    }
    let targets = BoardTargets::of(cs);
    let board_action = |a: &Value| {
        targets
            .board_action(&combat_action(a))
            .ok_or_else(|| failure("target_mapping", "No active board target"))
            .and_then(|a| action(&a))
    };
    let result = match Driver::new(0).peek(&mut rm) {
        Next::Forced(f) if f.kind == ApplyKind::Combat && expected.len() == 1 => FirstPolicy {
            action: board_action(&f.action)?,
            classes: vec![0],
            members: vec![vec![0]],
            row: None,
            logits: vec![],
        },
        Next::Forced(_) => {
            return Err(failure(
                "candidate_unscored",
                "Upstream did not score multiple actions",
            ));
        }
        Next::Decision(d) if d.is_combat() => {
            let decoded = d
                .actions
                .iter()
                .map(board_action)
                .collect::<Result<Actions>>()?;
            if decoded != *expected {
                return Err(failure(
                    "candidate_legality",
                    "Policy decision differs from producer",
                ));
            }
            let row = model::observed_combat_row(net, &d, &rm)?;
            let (logits, _) = model::forward(net, &d, &row)?;
            let (best, _) = d
                .class_action(argmax(&logits))
                .map_err(|e| failure("candidate_class", e))?;
            FirstPolicy {
                action: board_action(&best)?,
                classes: d.classes,
                members: d.members,
                row: Some(row),
                logits,
            }
        }
        _ => return Err(failure("candidate_screen", "Not a combat policy decision")),
    };
    if !expected.contains(&result.action) {
        return Err(failure(
            "candidate_illegal_best",
            "Best action is not on the producer board",
        ));
    }
    Ok(result)
}

#[derive(Default)]
struct Stats {
    outcomes: BTreeMap<&'static str, usize>,
    by_act: BTreeMap<u8, BTreeMap<&'static str, usize>>,
    by_room: BTreeMap<String, BTreeMap<&'static str, usize>>,
    by_run: BTreeMap<i64, BTreeMap<&'static str, usize>>,
    blockers: BTreeMap<&'static str, usize>,
    examples: BTreeMap<&'static str, String>,
    elapsed: Vec<f64>,
}

impl Stats {
    fn add(&mut self, rm: &RunManager, result: Result<&'static str>, millis: f64) {
        let outcome = result.unwrap_or_else(|e| {
            *self.blockers.entry(e.code).or_default() += 1;
            self.examples.entry(e.code).or_insert(e.message);
            "blocked"
        });
        let target = rm
            .run_state
            .current_room
            .map(|r| format!("{:?}", r.room_type))
            .unwrap_or_else(|| "Unknown".into());
        *self.outcomes.entry(outcome).or_default() += 1;
        *self
            .by_act
            .entry(rm.run_state.act_index)
            .or_default()
            .entry(outcome)
            .or_default() += 1;
        *self
            .by_room
            .entry(target)
            .or_default()
            .entry(outcome)
            .or_default() += 1;
        *self
            .by_run
            .entry(i64::from(rm.seed))
            .or_default()
            .entry(outcome)
            .or_default() += 1;
        if matches!(outcome, "ok" | "forced") {
            self.elapsed.push(millis);
        }
    }

    fn export(self) -> Value {
        let mut ms = self.elapsed;
        ms.sort_by(f64::total_cmp);
        let quantile =
            |q: usize| ms.get(ms.len().saturating_mul(q).div_ceil(100).saturating_sub(1));
        json!({
            "outcomes":self.outcomes,"denominator":self.outcomes.values().sum::<usize>(),
            "by_act": self.by_act,"by_room":self.by_room,"by_run":self.by_run,
            "blockers":self.blockers,"examples":self.examples,
            "local_elapsed_ms":{"count":ms.len(),"p50":quantile(50),"p95":quantile(95),"max":ms.last()}
        })
    }
}

pub(super) struct Experiment {
    advisor: InstinctAdvisor,
    cold_advisor: InstinctAdvisor,
    missing_advisor: InstinctAdvisor,
    mirror: AdvisorMirror,
    names: Names,
    stock: Stats,
    candidate: Stats,
    candidate_wire: Stats,
    native_diagnostic: Option<Stats>,
    wire_mismatches: BTreeMap<String, usize>,
    cold: Stats,
    missing: Stats,
    missing_mirror: AdvisorMirror,
    mirrors: BTreeMap<String, i64>,
    seen_fight: Option<(u8, i32)>,
    log_offset: usize,
    snapshots: usize,
    stock_checks: BTreeMap<&'static str, usize>,
    invariant_strata: BTreeSet<(u8, String, bool)>,
    invariance: BTreeMap<&'static str, usize>,
    cold_positions: usize,
    missing_active: bool,
}

impl Experiment {
    pub(super) fn new(weights: &Path) -> Self {
        Self {
            advisor: InstinctAdvisor::new(weights.to_owned()),
            cold_advisor: InstinctAdvisor::new(weights.to_owned()),
            missing_advisor: InstinctAdvisor::new(weights.to_owned()),
            mirror: AdvisorMirror::new(true, false),
            names: Names::default(),
            stock: Stats::default(),
            candidate: Stats::default(),
            candidate_wire: Stats::default(),
            native_diagnostic: None,
            wire_mismatches: BTreeMap::new(),
            cold: Stats::default(),
            missing: Stats::default(),
            missing_mirror: AdvisorMirror::new(true, false),
            mirrors: BTreeMap::new(),
            seen_fight: None,
            log_offset: 0,
            snapshots: 0,
            stock_checks: BTreeMap::new(),
            invariant_strata: BTreeSet::new(),
            invariance: BTreeMap::new(),
            cold_positions: 0,
            missing_active: false,
        }
    }

    pub(super) fn run_boundary(&mut self) {
        self.collect_mirror_stats();
        self.mirror = AdvisorMirror::new(true, false);
        self.missing_mirror = AdvisorMirror::new(true, false);
        self.advisor.reset("offline run boundary");
        self.missing_advisor.reset("offline run boundary");
        self.seen_fight = None;
        self.log_offset = 0;
    }

    pub(super) fn enable_native_diagnostic(&mut self) {
        self.native_diagnostic = Some(Stats::default());
    }

    fn collect_mirror_stats(&mut self) {
        if let Some(stats) = self.mirror.stats().as_object() {
            for (key, value) in stats {
                *self.mirrors.entry(key.clone()).or_default() += value.as_i64().unwrap_or(0);
            }
        }
    }

    pub(super) fn on_action(&mut self, rm: &RunManager, world: &Value, kind: ApplyKind) {
        if kind != ApplyKind::Combat {
            return;
        }
        let Some(cs) = &rm.combat else {
            return;
        };
        if self.seen_fight != Some((rm.run_state.act_index, rm.run_state.game_floor())) {
            return;
        }
        let a = combat_action(world);
        let targets = BoardTargets::of(cs);
        let Some(a) = targets.board_action(&a) else {
            return;
        };
        let mut msg = json!({
            "type":"human_action","decision_type":"combat_action",
            "action":a["action"],"target_index":a["target_index"],"advice_request_id":self.snapshots.to_string()
        });
        match a["action"].as_str() {
            Some("play") => {
                if let Some(c) = a["card_index"]
                    .as_u64()
                    .and_then(|i| cs.player.hand.get(i as usize))
                    .and_then(|&uid| card_by_uid(&cs.cards, uid))
                {
                    msg["card"] = json!({"id":c.card_id.to_python_name(),"upgraded":c.upgrade_level()>0,
                        "index":a["card_index"]});
                }
            }
            Some("drink_potion" | "potion") => {
                if let Some(p) = a["slot"]
                    .as_u64()
                    .and_then(|i| cs.player.potions.get(i as usize))
                {
                    msg["potion"] = json!({"id":p.python_name(),"slot":a["slot"]});
                }
            }
            Some("end_turn") => {}
            // A pending generated choice has no equivalent card/potion
            // human_action. Reconcile it on the next settled request as
            // the real Advisor does across a missed announcement.
            _ => return,
        }
        self.mirror.on_world_action(&msg);
        self.advisor.on_human_action(&msg);
    }

    pub(super) fn evaluate(&mut self, rm: &RunManager, actions: &Value, net: &E2eNet) {
        self.snapshots += 1;
        let Some(cs) = &rm.combat else {
            return;
        };
        let key = (rm.run_state.act_index, rm.run_state.game_floor());
        if self.seen_fight != Some(key) {
            self.seen_fight = Some(key);
            self.log_offset = 0;
            // Cold and missing-history controls on a bounded cross-section,
            // separate from B's steady-state measurements.
            self.missing_active = self.cold_positions < 96;
            if self.missing_active {
                self.missing_mirror = AdvisorMirror::new(true, false);
            }
        }
        let expected = board_actions(cs);
        let base = sim_observation::combat(rm, actions);
        let started = Instant::now();
        let full = (|| {
            let expected = expected.as_ref().map_err(|e| failure(e.code, &e.message))?;
            let mut frame = stock_board(rm, cs, actions, self.log_offset)?;
            frame["request_id"] = json!(self.snapshots.to_string());
            frame["state_id"] = json!(self.snapshots);
            if let Some(stats) = self.native_diagnostic.as_mut() {
                let start = Instant::now();
                let mut producer = frame.clone();
                producer["native_current"] = json!(super::native_current::VERSION);
                // The mod advertises the PLAY verb even when all cards
                // are disabled. Its per-card flags carry actual legality.
                if !rows(&producer["available_actions"]).contains(&json!("PLAY")) {
                    producer["available_actions"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!("PLAY"));
                }
                for (card, uid) in producer["hand"]
                    .as_array_mut()
                    .into_iter()
                    .flatten()
                    .zip(&cs.player.hand)
                {
                    card["instance_id"] = json!(u64::from(uid.get()) + 1);
                }
                for enemy in producer["enemies"].as_array_mut().into_iter().flatten() {
                    enemy["current_move"] = enemy["next_move_id"].take();
                }
                let result = project_swipes(&mut producer, rm, cs)
                    .and_then(|()| super::native_current::sanitize(&producer))
                    .and_then(|obs| super::engine::advise(net, &obs))
                    .map(|event| {
                        if event["status"] == "forced" {
                            "forced"
                        } else {
                            "ok"
                        }
                    });
                stats.add(rm, result, start.elapsed().as_secs_f64() * 1000.0);
            }
            self.log_offset = cs.combat_log.event_log.rows().len();
            let result = stock_result(
                &self.advisor,
                &self.names,
                &mut self.mirror,
                &frame,
                cs,
                expected,
                &mut self.stock_checks,
            );
            let millis = started.elapsed().as_secs_f64() * 1000.0;
            if self.missing_active && self.cold_positions < 96 {
                self.cold_positions += 1;
                let mut frame = frame.clone();
                remove(&mut frame, &["combat_log"]);
                let sense = |advisor: &InstinctAdvisor, mirror: &mut AdvisorMirror| {
                    let start = Instant::now();
                    let res = stock_result(
                        advisor,
                        &self.names,
                        mirror,
                        &frame,
                        cs,
                        expected,
                        &mut BTreeMap::new(),
                    );
                    (res, start.elapsed().as_secs_f64() * 1000.0)
                };
                // Primary Advisor's driver is not reused by the controls.
                let (missing, missing_ms) = sense(&self.missing_advisor, &mut self.missing_mirror);
                self.cold_advisor.reset("offline reconnect");
                let (cold, cold_ms) =
                    sense(&self.cold_advisor, &mut AdvisorMirror::new(true, false));
                self.missing.add(rm, missing, missing_ms);
                self.cold.add(rm, cold, cold_ms);
            }
            Ok::<_, Failure>((result, millis))
        })();
        let (stock, millis) = full.unwrap_or_else(|e| (Err(e), 0.0));
        self.stock.add(rm, stock, millis);
        let started = Instant::now();
        let result = (|| {
            let base = base?;
            let expected = expected?;
            let candidate = candidate_run(&base, cs)?;
            let result = candidate_policy(net, candidate.clone(), &expected)?;
            let millis = started.elapsed().as_secs_f64() * 1000.0;
            let room = rm
                .run_state
                .current_room
                .map(|r| format!("{:?}", r.room_type))
                .unwrap_or_default();
            let stratum = (rm.run_state.act_index, room, cs.enemy_uids.len() > 1);
            if self.invariant_strata.insert(stratum) {
                let mut changed = cs.clone();
                changed.player.pinned_top.clear();
                changed.player.pinned_bottom.clear();
                sts2_core::blindfold::blindfold_root(&mut changed, 973_611);
                for ai in changed.creatures.iter_mut().filter_map(|c| c.ai.as_mut()) {
                    if ai.current_move_opt().is_some() {
                        ai.force_next_state(ai.current_state_id());
                    }
                }
                // Use the changed native state and its independently
                // projected envelope. Candidate must erase their real dice.
                let alternate_board = sim_observation::combat_from(rm, &changed, actions)?;
                let same = candidate_run(&alternate_board, &changed)
                    .and_then(|rm| candidate_policy(net, rm, &expected))
                    .is_ok_and(|other| other == result);
                *self
                    .invariance
                    .entry(if same { "identical" } else { "different" })
                    .or_default() += 1;
                if !same {
                    return Err(failure(
                        "candidate_future_invariance",
                        "Action/row/logits changed after hidden redeal",
                    ));
                }
            }
            let outcome = if result.row.is_some() { "ok" } else { "forced" };
            let wire_start = Instant::now();
            let roundtrip = (|| {
                let wire = emit::combat_state_to_value(
                    candidate.combat.as_ref().expect("candidate combat"),
                )
                .map_err(|e| failure("candidate_wire_export", e))?;
                let replayed = sts2_advisor::combat_mirror::build_state(&wire)
                    .map_err(|e| failure("candidate_wire_import", e))?;
                let mut transported = candidate;
                let deck = run_wire::master_deck_detailed(&transported);
                let ench = run_wire::master_deck_enchantments(&transported);
                transported.combat = Some(replayed.state);
                let deck_changed = deck != run_wire::master_deck_detailed(&transported)
                    || ench != run_wire::master_deck_enchantments(&transported);
                let restored = candidate_policy(net, transported, &expected)?;
                if restored != result {
                    let mut differences = policy_difference(&result, &restored);
                    if deck_changed {
                        differences.push("effective master deck".into());
                    }
                    let detail = format!(
                        "{}: {}",
                        base["encounter_id"].as_str().unwrap_or("unknown encounter"),
                        differences.join(", ")
                    );
                    *self.wire_mismatches.entry(detail.clone()).or_default() += 1;
                    return Err(failure("candidate_wire_parity", detail));
                }
                Ok(outcome)
            })();
            self.candidate_wire
                .add(rm, roundtrip, wire_start.elapsed().as_secs_f64() * 1000.0);
            Ok((outcome, millis))
        })();
        if let Err(err) = &result {
            self.candidate_wire
                .add(rm, Err(failure(err.code, &err.message)), 0.0);
        }
        let (candidate, millis) = match result {
            Ok((outcome, millis)) => (Ok(outcome), millis),
            Err(err) => (Err(err), 0.0),
        };
        self.candidate.add(rm, candidate, millis);
    }

    pub(super) fn export(mut self) -> Value {
        self.collect_mirror_stats();
        json!({"stock":self.stock.export(),"candidate":self.candidate.export(),
            "candidate_wire_roundtrip":self.candidate_wire.export(),
            "candidate_wire_mismatches":self.wire_mismatches,
            "native_current_simulator_diagnostic":self.native_diagnostic.take().map(Stats::export),
            "stock_mirror":self.mirrors,"stock_checks":self.stock_checks,
            "stock_missing_history_control":self.missing.export(),"stock_reconnect_control":self.cold.export(),
            "candidate_hidden_redeal":self.invariance})
    }
}

fn stock_result(
    advisor: &InstinctAdvisor,
    names: &Names,
    mirror: &mut AdvisorMirror,
    frame: &Value,
    source: &CombatState,
    expected: &Actions,
    checks: &mut BTreeMap<&'static str, usize>,
) -> Result<&'static str> {
    let mut log = Vec::new();
    let result = advisor.advise(
        frame,
        "combat_action",
        AdvisorContext {
            names,
            cfg: None,
            mirror: Some(mirror),
            session: None,
            sims: None,
        },
        &mut log,
    );
    let _ = mirror.take_log();
    let _ = mirror.take_divergences();
    let result = result.map_err(|e| failure("stock_unavailable", e))?;
    if result["brain"] != "instinct" {
        return Err(failure("stock_wrong_brain", "Expected stock Instinct"));
    }
    *checks.entry("instinct_response").or_default() += 1;
    *checks.entry("has_local_plan").or_default() += usize::from(!rows(&result["plan"]).is_empty());
    let ranked = rows(&result["options"]);
    let valid = |a: &Value| action(a).is_ok_and(|a| expected.contains(&a));
    if !valid(&result["best"]) {
        return Err(failure(
            "stock_illegal_best",
            "Best action or target is not on the producer board",
        ));
    }
    *checks.entry("legal_best").or_default() += 1;
    if ranked.is_empty() || ranked.iter().any(|a| !valid(a)) {
        return Err(failure(
            "stock_illegal_ranked",
            "At least one ranked action/target is not on the producer board",
        ));
    }
    *checks.entry("legal_ranked").or_default() += 1;
    if ranked.iter().any(|a| {
        !a["prob"]
            .as_f64()
            .is_some_and(|p| p.is_finite() && (0.0..=1.0).contains(&p))
            || !a["pick_rank"].is_u64()
    }) {
        return Err(failure(
            "stock_missing_score",
            "An option has no finite probability or rank",
        ));
    }
    *checks.entry("finite_probabilities_and_ranks").or_default() += 1;
    let fallback;
    let cached = mirror
        .live_state()
        .filter(|cs| emit::pending_choice(cs).is_none());
    let rebuilt = if let Some(cached) = cached {
        cached
    } else {
        fallback = instinct_combat::combat_fight(frame, &Default::default(), None)
            .map_err(|e| failure("stock_audit_board", e))?
            .0;
        &fallback
    };
    if visible_hand(rebuilt) != visible_hand(source)
        || visible_enemies(rebuilt) != visible_enemies(source)
    {
        return Err(failure(
            "stock_instance_mapping",
            "Rebuilt hand or target identities differ",
        ));
    }
    if board_actions(rebuilt)? != *expected {
        return Err(failure(
            "stock_full_legality",
            "Full reconstructed action/target set differs",
        ));
    }
    let forced = result["note"]
        .as_str()
        .is_some_and(|s| s.split(" · ").any(|p| p == "forced"));
    if forced && expected.len() != 1 {
        return Err(failure(
            "stock_unscored",
            "Stock merged several legal actions into an unscored choice",
        ));
    }
    Ok(if forced { "forced" } else { "ok" })
}
