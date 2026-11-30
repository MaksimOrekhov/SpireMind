//! Offline samples from the pinned engine. This module never connects to the game.
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sts2_core::{CharacterId, run_manager::RunManager};
use sts2_e2e::{
    env::{ApplyKind, Decision, Driver, Next, new_run_for},
    net::{E2eNet, argmax},
    tokens::TokCache,
};
use sts2_wire::emit::{self, names::character_str, run_manager as run_wire};

use super::{advisor_experiment as advisor, engine, native_current, observation, sim_observation};
use crate::{
    Failure, Result,
    contract::Context,
    model::{self, BUILD, Checkpoint, LiveModels},
};

#[derive(Default, Serialize)]
struct Counts {
    ok: usize,
    forced: usize,
    blocked: usize,
    duplicates: usize,
    combat_policy_exact: usize,
    combat_policy_different: usize,
    combat_oracle_blocked: usize,
    screen_policy_exact: usize,
    screen_policy_different: usize,
}

impl Counts {
    fn add(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Duplicate => self.duplicates += 1,
            Outcome::Blocked(_) => self.blocked += 1,
            Outcome::Accepted { event, parity, .. } => {
                if event["status"] == "forced" {
                    self.forced += 1
                } else {
                    self.ok += 1
                }
                match parity {
                    Parity::CombatExact => self.combat_policy_exact += 1,
                    Parity::CombatDifferent(_) => self.combat_policy_different += 1,
                    Parity::CombatOracleBlocked(_) => self.combat_oracle_blocked += 1,
                    Parity::ScreenExact => self.screen_policy_exact += 1,
                    Parity::ScreenDifferent => self.screen_policy_different += 1,
                    Parity::ForcedScreen => (),
                }
            }
        }
    }
}

enum Parity {
    CombatExact,
    CombatDifferent(Vec<String>),
    CombatOracleBlocked(Failure),
    ScreenExact,
    ScreenDifferent,
    ForcedScreen,
}

enum Outcome {
    Duplicate,
    Blocked(Failure),
    Accepted {
        event: Value,
        parity: Parity,
        bridge_ms: f64,
    },
}

fn issue(code: &'static str, message: impl ToString) -> Failure {
    Failure::new(code, message.to_string())
}

fn key(mut board: Value) -> [u8; 32] {
    for enemy in board["enemies"].as_array_mut().into_iter().flatten() {
        enemy
            .as_object_mut()
            .expect("projected enemy")
            .remove("combat_id");
    }
    for card in board["hand"].as_array_mut().into_iter().flatten() {
        card.as_object_mut()
            .expect("projected card")
            .remove("instance_id");
    }
    Sha256::digest(board.to_string().as_bytes()).into()
}

fn compare_combat(net: &E2eNet, rm: &RunManager, obs: &observation::Observation) -> Parity {
    let result = (|| {
        let cs = rm.combat.as_ref().expect("combat decision");
        let expected = advisor::board_actions(cs)?;
        let source =
            advisor::candidate_policy(net, advisor::candidate_run(&obs.board, cs)?, &expected)?;
        let rebuilt = advisor::candidate_policy(net, engine::reconstruct(obs)?, &expected)?;
        Ok::<_, Failure>(advisor::policy_difference(&source, &rebuilt))
    })();
    match result {
        Ok(fields) if fields.is_empty() => Parity::CombatExact,
        Ok(fields) => Parity::CombatDifferent(fields),
        Err(e) => Parity::CombatOracleBlocked(e),
    }
}

fn compare_screen(
    net: &E2eNet,
    rm: &RunManager,
    obs: &observation::Observation,
    source: &Decision,
) -> Result<Parity> {
    let mut rebuilt = engine::reconstruct(obs)?;
    let (rows, _) = engine::checked_actions(obs, &rebuilt)?;
    let d = engine::checked_decision(obs, &mut rebuilt, &rows)?;
    let mut cache = TokCache::new();
    let source_row = model::policy_tokens(net, source, rm, &mut cache)?;
    let actual_row = model::policy_tokens(net, &d, &rebuilt, &mut TokCache::new())?;
    let identical = source.actions == d.actions
        && source.classes == d.classes
        && source.members == d.members
        && model::forward(net, source, &source_row.clone().into())?.0
            == model::forward(net, &d, &actual_row.clone().into())?.0
        && sts2_e2e::net::PolicyRow::from(source_row) == sts2_e2e::net::PolicyRow::from(actual_row);
    Ok(if identical {
        Parity::ScreenExact
    } else {
        Parity::ScreenDifferent
    })
}

fn evaluate(
    net: &E2eNet,
    rm: &RunManager,
    context: Context,
    decision: Option<&Decision>,
    seen: &mut BTreeSet<[u8; 32]>,
) -> Outcome {
    let started = Instant::now();
    let result = (|| {
        let raw = if context == Context::Combat {
            let cs = rm
                .combat
                .as_ref()
                .ok_or_else(|| issue("sim_projection", "No combat"))?;
            native_current::project_frame(&advisor::allchar_frame(rm, cs)?)?
        } else {
            let actions = run_wire::available_actions(rm);
            let rows = actions
                .as_array()
                .ok_or_else(|| issue("sim_projection", "No run actions"))?;
            sim_observation::screen(rm, context, rows)?
        };
        if !seen.insert(key(raw.clone())) {
            return Ok(Outcome::Duplicate);
        }
        let obs = if context == Context::Combat {
            native_current::sanitize(&raw)?
        } else {
            observation::sanitize(&raw, context)?
        };
        let event = engine::advise(net, &obs)?;
        let bridge_ms = started.elapsed().as_secs_f64() * 1000.0;
        let parity = match (context, decision) {
            (Context::Combat, _) => compare_combat(net, rm, &obs),
            (_, Some(d)) if event["status"] == "ok" => compare_screen(net, rm, &obs, d)?,
            (_, Some(_)) => Parity::ScreenDifferent,
            _ => Parity::ForcedScreen,
        };
        Ok(Outcome::Accepted {
            event,
            parity,
            bridge_ms,
        })
    })();
    result.unwrap_or_else(Outcome::Blocked)
}

#[derive(Default, Serialize)]
struct Cohort {
    contexts: BTreeMap<&'static str, Counts>,
    combat_by_tier: BTreeMap<String, Counts>,
    blocked: BTreeMap<String, usize>,
    parity_differences: BTreeMap<String, usize>,
    specific_features: BTreeMap<&'static str, Counts>,
    endings: BTreeMap<String, usize>,
    #[serde(skip)]
    bridge: Vec<f64>,
    #[serde(skip)]
    forward: Vec<f64>,
}

fn measure(values: &mut [f64]) -> Value {
    values.sort_by(f64::total_cmp);
    let percentile = |p: usize| values.get((values.len() * p).div_ceil(100).saturating_sub(1));
    json!({"samples":values.len(),"p50":percentile(50),"p95":percentile(95),"max":values.last()})
}

impl Cohort {
    fn record(&mut self, rm: &RunManager, context: Context, outcome: &Outcome) {
        self.contexts
            .entry(match context {
                Context::Combat => "combat",
                Context::CardReward => "card_reward",
                Context::Map => "map",
            })
            .or_default()
            .add(outcome);
        if let Some(cs) = &rm.combat
            && context == Context::Combat
        {
            let tier = rm
                .run_state
                .current_room
                .map_or_else(|| "unknown".to_owned(), |r| format!("{:?}", r.room_type));
            self.combat_by_tier.entry(tier).or_default().add(outcome);
            for (mechanic, present) in [
                ("nonzero_stars", cs.player.stars > 0),
                (
                    "orb_queue",
                    cs.player.orbs.slots.iter().any(|o| !o.is_empty()),
                ),
                (
                    "osty",
                    rm.character_id == CharacterId::Necrobinder && cs.player.pet_uid.is_some(),
                ),
                (
                    "sly_in_hand",
                    cs.player.hand.iter().any(|&uid| {
                        sts2_core::card_by_uid(&cs.cards, uid).is_some_and(|c| {
                            sts2_core::card_effects::card_sly_in(c.card_id, cs.game_version)
                                || cs.player.sly_this_combat.contains(&uid)
                                || cs.player.sly_this_turn.contains(&uid)
                        })
                    }),
                ),
                (
                    "multiple_enemies",
                    cs.enemy_uids
                        .iter()
                        .filter(|&&uid| cs.is_hittable_enemy(uid))
                        .count()
                        > 1,
                ),
            ] {
                if present {
                    self.specific_features
                        .entry(mechanic)
                        .or_default()
                        .add(outcome);
                }
            }
        }
        match outcome {
            Outcome::Blocked(e) => {
                *self
                    .blocked
                    .entry(format!("{}: {}", e.code, e.message))
                    .or_default() += 1
            }
            Outcome::Accepted {
                event,
                parity,
                bridge_ms,
            } => {
                self.bridge.push(*bridge_ms);
                if let Some(ms) = event["forward_ms"].as_f64() {
                    self.forward.push(ms);
                }
                let details = match parity {
                    Parity::CombatDifferent(fields) => Some(fields.join(", ")),
                    Parity::CombatOracleBlocked(e) => Some(format!("{}: {}", e.code, e.message)),
                    Parity::ScreenDifferent => Some("screen tokens, logits or actions".into()),
                    _ => None,
                };
                if let Some(details) = details {
                    *self.parity_differences.entry(details).or_default() += 1;
                }
            }
            _ => (),
        }
    }

    fn report(&mut self) -> Value {
        let mut out = json!(&*self);
        out["projection_and_bridge_ms"] = measure(&mut self.bridge);
        out["forward_ms"] = measure(&mut self.forward);
        out
    }
}

fn walk(
    net: &E2eNet,
    mut rm: RunManager,
    seed: i64,
    steps: u32,
    cohort: &mut Cohort,
    seen: &mut BTreeSet<[u8; 32]>,
) -> Result<()> {
    let mut driver = Driver::new(seed);
    let mut cache = TokCache::new();
    let act = rm.run_state.act_index;
    let mut ending = "step_limit".to_owned();
    for _ in 0..steps {
        let next = driver.peek(&mut rm);
        if rm.run_state.act_index != act {
            ending = "act_cleared".into();
            break;
        }
        let context = match &next {
            Next::Decision(d) => Context::from_dtype(d.dtype).ok(),
            Next::Forced(f) if f.kind == ApplyKind::Combat => Some(Context::Combat),
            Next::Forced(f) if f.action["action"] == "move" => Some(Context::Map),
            Next::Forced(f) if f.action["action"] == "pick_card_reward" => {
                Some(Context::CardReward)
            }
            _ => None,
        };
        if let Some(ctx) = context
            && (ctx != Context::Combat
                || rm
                    .combat
                    .as_ref()
                    .is_some_and(|cs| emit::pending_choice(cs).is_none()))
        {
            let decision = if let Next::Decision(d) = &next {
                Some(d.as_ref())
            } else {
                None
            };
            let outcome = evaluate(net, &rm, ctx, decision, seen);
            cohort.record(&rm, ctx, &outcome);
        }
        let (action, kind) = match next {
            Next::Decision(d) => {
                let (logits, _) = model::infer(net, &d, &rm, &mut cache)?;
                d.class_action(argmax(&logits))
                    .map_err(|e| issue("sim_generation", e))?
            }
            Next::Forced(f) => (f.action, f.kind),
            Next::Terminal(t) => {
                ending = format!("{} {:?}", t.outcome, t.error);
                break;
            }
        };
        driver
            .apply(&mut rm, &action, kind)
            .map_err(|e| issue("sim_generation", e))?;
    }
    *cohort.endings.entry(ending).or_default() += 1;
    Ok(())
}

pub(crate) fn run(
    models: &mut LiveModels,
    seeds_per_act: u8,
    steps: u32,
    first_seed: i64,
    only_character: Option<CharacterId>,
    only_act: Option<u8>,
    only_ascension: Option<u8>,
) -> Result<Value> {
    let _scope = sts2_e2e::build::Scope::enter(BUILD);
    let mut characters = Vec::new();
    for &character in sts2_e2e::env::characters_for(BUILD) {
        if only_character.is_some_and(|chosen| character != chosen) {
            continue;
        }
        let net = models.selected(character)?;
        let mut cohorts = Vec::new();
        let ascensions = if only_ascension.is_some() {
            only_ascension.as_slice()
        } else {
            &[0, 3, 10]
        };
        for &ascension in ascensions {
            for act in (1..=3).filter(|act| only_act.is_none_or(|a| *act == a)) {
                let mut cohort = Cohort::default();
                let mut seen = BTreeSet::new();
                for offset in 0..seeds_per_act {
                    let seed = first_seed
                        + i64::from(offset)
                        + 100 * i64::from(act)
                        + 1000 * i64::from(ascension);
                    let mut rm = new_run_for(seed, character, ascension);
                    if act > 1 {
                        rm.debug_park_at_act_entrance(act, i32::from(act - 1) * 16)
                            .map_err(|e| issue("sim_generation", e))?;
                    }
                    walk(net, rm, seed, steps, &mut cohort, &mut seen)?;
                }
                cohorts.push(json!({"ascension":ascension,"act":act,"metrics":cohort.report()}));
            }
        }
        characters.push(json!({"character":character_str(character),"model":Checkpoint::for_character(character).pin(),"cohorts":cohorts}));
    }
    Ok(
        json!({"source":"simulator_derived","upstream_revision":model::REVISION,"build":BUILD.as_str(),
        "first_seed":first_seed,"seeds_per_act":seeds_per_act,"steps_per_run":steps,"characters":characters}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opening_combat(character: CharacterId) -> RunManager {
        let mut rm = new_run_for(641120, character, 0);
        let mut driver = Driver::new(641120);
        for _ in 0..40 {
            let (action, kind) = match driver.peek(&mut rm) {
                Next::Decision(d) => d.member_action(0).unwrap(),
                Next::Forced(f) => (f.action, f.kind),
                Next::Terminal(t) => panic!("Unexpected ending: {:?}", t.error),
            };
            if kind == ApplyKind::Combat {
                return rm;
            }
            driver.apply(&mut rm, &action, kind).unwrap();
        }
        panic!("No combat")
    }

    #[test]
    fn native_allchar_preserves_character_resources() {
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        for ch in [
            CharacterId::Silent,
            CharacterId::Regent,
            CharacterId::Defect,
            CharacterId::Necrobinder,
        ] {
            let rm = opening_combat(ch);
            let source = rm.combat.as_ref().unwrap();
            let mut frame = advisor::allchar_frame(&rm, source).unwrap();
            let mut session = super::super::session::Session::new(1);
            let position = super::super::session::Position {
                session: 1,
                state_id: 1,
                request_id: 1,
            };
            assert_eq!(
                session.observe_native(&frame, position).err().unwrap().code,
                "allchar_producer_required"
            );
            frame["capabilities"]["spiremind_allchar"] = json!(1);
            session.observe_native(&frame, position).unwrap();
            if ch == CharacterId::Silent {
                frame["hand"][0]["sly_this_turn"] = json!(true);
                frame["draw_pile"]["cards"][0]["sly"] = json!(true);
            }
            let obs = native_current::sanitize(&frame).unwrap();
            let rebuilt = engine::reconstruct(&obs).unwrap();
            engine::checked_actions(&obs, &rebuilt).unwrap();
            let fight = rebuilt.combat.unwrap();
            assert_eq!(fight.player.character, Some(ch));
            match ch {
                CharacterId::Silent => {
                    assert!(fight.player.sly_this_turn.contains(&fight.player.hand[0]));
                    assert_eq!(fight.player.sly_this_combat.len(), 1);
                    assert!(fight.player.draw.contains(&fight.player.sly_this_combat[0]));
                }
                CharacterId::Regent => {
                    assert_eq!(fight.player.stars, source.player.stars);
                    frame["player"].as_object_mut().unwrap().remove("stars");
                    assert_eq!(
                        native_current::sanitize(&frame).err().unwrap().code,
                        "native_current_stars"
                    );
                }
                CharacterId::Defect => {
                    assert_eq!(fight.player.orbs.capacity, source.player.orbs.capacity);
                    assert!(!frame["orbs"].as_array().unwrap().is_empty());
                    frame["orbs"][0]["passive_value"] = json!(999);
                    let obs = native_current::sanitize(&frame).unwrap();
                    assert_eq!(
                        engine::reconstruct(&obs).err().unwrap().code,
                        "native_current_orbs"
                    );
                }
                CharacterId::Necrobinder => {
                    assert!(fight.player.pet_uid.is_some());
                    frame["pets"][0]["is_alive"] = json!(false);
                    let obs = native_current::sanitize(&frame).unwrap();
                    assert_eq!(
                        engine::reconstruct(&obs).err().unwrap().code,
                        "native_current_osty"
                    );
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn native_allchar_void_form_uses_its_own_tally() {
        use sts2_core::{
            Power, PowerUid, combat_loop::void_form_cards_played_this_turn, powers::PowerKind,
        };

        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let mut rm = opening_combat(CharacterId::Regent);
        let source = rm.combat.as_mut().unwrap();
        let id = std::num::NonZeroU32::new(77).unwrap();
        source.powers.push(Power::new(id, PowerKind::VoidForm, 2));
        source.player.powers.push(PowerUid(id));
        for played in [0, 1, 2] {
            let source = rm.combat.as_mut().unwrap();
            source
                .powers
                .iter_mut()
                .find(|p| p.id == id)
                .unwrap()
                .counter = played;
            let mut frame = advisor::allchar_frame(&rm, rm.combat.as_ref().unwrap()).unwrap();
            let obs = native_current::sanitize(&frame).unwrap();
            let rebuilt = engine::reconstruct(&obs).unwrap();
            engine::checked_actions(&obs, &rebuilt).unwrap();
            assert_eq!(
                void_form_cards_played_this_turn(rebuilt.combat.as_ref().unwrap()),
                played
            );
            let power = frame["player"]["powers"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|p| p["id"] == "VOID_FORM")
                .unwrap();
            power.as_object_mut().unwrap().remove("vars");
            let obs = native_current::sanitize(&frame).unwrap();
            assert_eq!(
                engine::reconstruct(&obs).err().unwrap().code,
                "native_current_void_form"
            );
        }
    }

    #[test]
    fn native_allchar_projects_ambergris_using_the_legal_action() {
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let mut rm = opening_combat(CharacterId::Silent);
        let fight = rm.combat.as_mut().unwrap();
        fight.player.potions.clear();
        fight.player.potion_slot_indices.clear();
        fight.player.potions.push(sts2_core::PotionKind::Ambergris);
        fight.player.potion_slot_indices.push(0);
        let frame = advisor::allchar_frame(&rm, rm.combat.as_ref().unwrap()).unwrap();
        assert_eq!(frame["potions"][0]["target_type"], "None");
        let obs = native_current::sanitize(&frame).unwrap();
        let rebuilt = engine::reconstruct(&obs).unwrap();
        let (_, actions) = engine::checked_actions(&obs, &rebuilt).unwrap();
        assert!(actions.iter().any(|a| a["action"]["kind"] == "potion"
            && a["action"]["slot"] == 0
            && a["action"]["target"].is_null()));
    }

    #[test]
    #[ignore = "requires both checked original checkpoints"]
    fn allchar_model_smoke_real_instinct_all_contexts() {
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let specialized = model::load(&model::default_weights()).unwrap();
        let mut models = LiveModels::new(specialized, None);
        let ironclad = std::ptr::from_ref(models.selected(CharacterId::Ironclad).unwrap());
        let shared = std::ptr::from_ref(models.selected(CharacterId::Silent).unwrap());
        assert_ne!(ironclad, shared);
        for &ch in sts2_e2e::env::characters_for(BUILD) {
            let net = models.selected(ch).unwrap();
            assert_eq!(
                std::ptr::from_ref(net),
                if ch == CharacterId::Ironclad {
                    ironclad
                } else {
                    shared
                }
            );
            let mut cohort = Cohort::default();
            let seed = 641120;
            walk(
                net,
                new_run_for(seed, ch, 0),
                seed,
                60,
                &mut cohort,
                &mut BTreeSet::new(),
            )
            .unwrap();
            for ctx in ["combat", "card_reward", "map"] {
                assert!(
                    cohort.contexts.get(ctx).is_some_and(|c| c.ok > 0),
                    "{} {ctx}: {}",
                    character_str(ch),
                    cohort.report()
                );
            }
        }
        let mut wrong = LiveModels::new(
            model::load(&model::default_weights()).unwrap(),
            Some(model::default_weights()),
        );
        assert_eq!(
            wrong.selected(CharacterId::Silent).err().unwrap().code,
            "weights_integrity"
        );
        assert!(wrong.selected(CharacterId::Ironclad).is_ok());
    }
}
