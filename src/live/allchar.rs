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
                    Parity::CombatDifferent { .. } => self.combat_policy_different += 1,
                    Parity::CombatOracleBlocked(_) => self.combat_oracle_blocked += 1,
                    Parity::ScreenExact => self.screen_policy_exact += 1,
                    Parity::ScreenDifferent { .. } => self.screen_policy_different += 1,
                    Parity::ForcedScreen => (),
                }
            }
        }
    }
}

enum Parity {
    CombatExact,
    CombatDifferent {
        fields: Vec<String>,
        omitted_enemy: bool,
        equal_with_active_roster: bool,
        current_values: BTreeSet<String>,
        probability_distance: Option<f64>,
    },
    CombatOracleBlocked(Failure),
    ScreenExact,
    ScreenDifferent {
        fields: BTreeSet<String>,
        equal_without_second_boss_id: bool,
    },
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
        let reconstructed = engine::reconstruct(obs)?;
        let rebuilt = advisor::candidate_policy(net, reconstructed.clone(), &expected)?;
        let fields = advisor::policy_difference(&source, &rebuilt);
        Ok::<_, Failure>(if fields.is_empty() {
            Parity::CombatExact
        } else {
            let omitted_enemy =
                cs.enemy_uids.len() > obs.board["enemies"].as_array().map_or(0, Vec::len);
            let rebuilt_cs = reconstructed.combat.as_ref().expect("combat");
            let mut current_values = BTreeSet::new();
            if fields.iter().any(|f| f == "EPOWER.P_CTR") {
                current_values.extend(enemy_counter_differences(cs, rebuilt_cs));
            }
            if fields.iter().any(|f| f.ends_with(".CALC")) {
                current_values.extend(card_calculation_differences(cs, rebuilt_cs));
            }
            let mut equal_with_active_roster = false;
            if omitted_enemy && fields.iter().any(|f| f == "token sections or flags") {
                let mut active_only = cs.clone();
                active_only.enemy_uids = cs.active_enemy_uids();
                // Diagnostic control only. Keep the primary reference's
                // stable slots and use the original encoder for both.
                equal_with_active_roster = advisor::candidate_run(&obs.board, &active_only)
                    .and_then(|rm| advisor::candidate_policy(net, rm, &expected))
                    .is_ok_and(|control| advisor::policy_difference(&control, &rebuilt).is_empty());
            }
            Parity::CombatDifferent {
                fields,
                omitted_enemy,
                equal_with_active_roster,
                current_values,
                probability_distance: advisor::policy_probability_distance(&source, &rebuilt),
            }
        })
    })();
    match result {
        Ok(parity) => parity,
        Err(e) => Parity::CombatOracleBlocked(e),
    }
}

fn card_calculation_differences(
    a: &sts2_core::CombatState,
    b: &sts2_core::CombatState,
) -> BTreeSet<String> {
    let values = |cs: &sts2_core::CombatState| {
        let mut values = BTreeMap::<String, Vec<i64>>::new();
        if let Ok(wire) = emit::combat_state_to_value(cs) {
            for pile in ["hand", "draw_pile", "discard_pile", "exhaust_pile"] {
                for card in wire["deck"][pile].as_array().into_iter().flatten() {
                    if let Some(value) = card["calculated_value"].as_i64() {
                        let key = format!(
                            "{} / {} / upgraded {}",
                            pile,
                            card["id"].as_str().unwrap_or("?"),
                            card["upgraded"]
                        );
                        values.entry(key).or_default().push(value);
                    }
                }
            }
        }
        values
            .values_mut()
            .for_each(|samples| samples.sort_unstable());
        values
    };
    let left = values(a);
    let right = values(b);
    left.keys()
        .chain(right.keys())
        .filter(|key| left.get(*key) != right.get(*key))
        .cloned()
        .collect()
}

fn enemy_counter_differences(
    a: &sts2_core::CombatState,
    b: &sts2_core::CombatState,
) -> BTreeSet<String> {
    use sts2_advisor::board_targets::BoardTargets;
    let enemies = |cs: &sts2_core::CombatState| {
        let wire = emit::combat_state_to_value(cs).ok()?;
        let targets = BoardTargets::of(cs);
        Some(
            wire["encounter"]
                .as_array()?
                .iter()
                .enumerate()
                .filter(|(index, _)| targets.to_board(*index as i64).is_some())
                .map(|(_, row)| row.clone())
                .collect::<Vec<_>>(),
        )
    };
    enemies(a)
        .into_iter()
        .flatten()
        .zip(enemies(b).into_iter().flatten())
        .flat_map(|(a, b)| {
            let mut found = Vec::new();
            for p in a["powers"].as_array().into_iter().flatten() {
                if let Some(q) = b["powers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|q| p["name"] == q["name"] && p["amount"] == q["amount"])
                    && p["counter"].as_i64().unwrap_or_default()
                        != q["counter"].as_i64().unwrap_or_default()
                {
                    found.push(format!("{} / {}", a["kind"], p["name"]));
                }
            }
            found
        })
        .collect()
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
    let row = |d, rm| {
        model::policy_tokens(net, d, rm, &mut TokCache::new()).map(sts2_e2e::net::PolicyRow::from)
    };
    let source_row = row(source, rm)?;
    let actual_row = row(&d, &rebuilt)?;
    let mut fields = super::compatibility::different_token_fields(&source_row, &actual_row);
    if source.actions != d.actions || source.classes != d.classes || source.members != d.members {
        fields.insert("actions or classes".into());
    }
    let source_logits = model::forward(net, source, &source_row)?.0;
    let actual_logits = model::forward(net, &d, &actual_row)?.0;
    if source_logits != actual_logits {
        fields.insert("logits".into());
    }
    if source
        .class_action(argmax(&source_logits))
        .map_err(|e| issue("screen_class", e))?
        .0
        != d.class_action(argmax(&actual_logits))
            .map_err(|e| issue("screen_class", e))?
            .0
    {
        fields.insert("preferred screen action".into());
    }
    if fields.is_empty() {
        return Ok(Parity::ScreenExact);
    }
    // The presence of a second map point is admitted. Its identity is only
    // supplied when the producer actually observed it.
    let mut equal_without_second_boss_id = false;
    if obs.context == Context::Map && obs.board["map"]["second_boss"]["id"].is_null() {
        let mut reference = rm.clone();
        let index = usize::from(reference.run_state.act_index - 1);
        if let Some(rooms) = reference.run_state.generated_rooms.get_mut(index)
            && rooms.second_boss_id.take().is_some()
            && let Next::Decision(control_decision) = Driver::new(0).peek(&mut reference)
            && let Ok(control) = row(&control_decision, &reference)
        {
            equal_without_second_boss_id = control == actual_row;
            if !equal_without_second_boss_id {
                let mut counts = BTreeMap::<u8, (usize, usize)>::new();
                for &sec in &control.sec {
                    counts.entry(sec).or_default().0 += 1;
                }
                for &sec in &actual_row.sec {
                    counts.entry(sec).or_default().1 += 1;
                }
                for (id, (left, right)) in counts {
                    if left != right {
                        let name = sts2_e2e::schema::section_name(id);
                        fields.insert(format!("without second boss ID {name} {left}->{right}"));
                    }
                }
                for field in super::compatibility::different_token_fields(&control, &actual_row) {
                    fields.insert(format!("without second boss ID {field}"));
                }
            }
        }
    }
    Ok(Parity::ScreenDifferent {
        fields,
        equal_without_second_boss_id,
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
            (_, Some(_)) => Parity::ScreenDifferent {
                fields: BTreeSet::from(["unscored reconstruction".into()]),
                equal_without_second_boss_id: false,
            },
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
    parity_attribution: BTreeMap<String, usize>,
    #[serde(skip)]
    bridge: Vec<f64>,
    #[serde(skip)]
    forward: Vec<f64>,
    #[serde(skip)]
    probability_distances: Vec<f64>,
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
                Context::Shop => "shop",
                Context::ShopRemoval => "shop_removal",
                Context::RestSite => "rest_site",
                Context::RestUpgrade => "rest_upgrade",
                Context::Event => "event",
                Context::CombatChoice => "combat_choice",
                Context::RunOffer => "run_offer",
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
                    Parity::CombatDifferent {
                        fields,
                        omitted_enemy,
                        equal_with_active_roster,
                        current_values,
                        probability_distance,
                    } => {
                        if fields
                            .iter()
                            .any(|f| f == "token sections or flags" || f == "row presence")
                        {
                            let id = if *omitted_enemy {
                                "row_shape_with_omitted_enemy"
                            } else {
                                "row_shape_without_omitted_enemy"
                            };
                            *self.parity_attribution.entry(id.into()).or_default() += 1;
                        }
                        for value in current_values {
                            *self.parity_attribution.entry(value.clone()).or_default() += 1;
                        }
                        if *equal_with_active_roster {
                            *self
                                .parity_attribution
                                .entry("combat_equal_with_active_roster".into())
                                .or_default() += 1;
                        }
                        if let Some(distance) = probability_distance {
                            self.probability_distances.push(*distance);
                        }
                        Some(fields.join(", "))
                    }
                    Parity::CombatOracleBlocked(e) => Some(format!("{}: {}", e.code, e.message)),
                    Parity::ScreenDifferent {
                        fields,
                        equal_without_second_boss_id,
                    } => {
                        if *equal_without_second_boss_id {
                            *self
                                .parity_attribution
                                .entry("map_equal_without_second_boss_id".into())
                                .or_default() += 1;
                        }
                        Some(format!(
                            "screen: {}",
                            fields.iter().cloned().collect::<Vec<_>>().join(", ")
                        ))
                    }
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
        out["changed_combat_aligned_class_total_variation"] =
            measure(&mut self.probability_distances);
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
    boss_only: bool,
) -> Result<()> {
    let mut driver = Driver::new(seed);
    let mut cache = TokCache::new();
    let act = rm.run_state.act_index;
    let mut ending = "step_limit".to_owned();
    for _ in 0..steps {
        let next = driver.peek(&mut rm);
        if boss_only && rm.combat.as_ref().is_none_or(|cs| cs.is_over) {
            ending = "combat_ended".into();
            break;
        }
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
                    walk(net, rm, seed, steps, &mut cohort, &mut seen, false)?;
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

fn boss_approach(
    character: CharacterId,
    act: u8,
    ascension: u8,
    second: bool,
    seed: i64,
) -> Result<(RunManager, i32)> {
    use std::collections::VecDeque;
    use sts2_content::cards::spec_index::card_pod_from_id;
    use sts2_core::cards::CardId;
    let mut rm = new_run_for(seed, character, ascension);
    rm.debug_park_at_act_entrance(act, i32::from(act - 1) * 16)
        .map_err(|e| issue("boss_fixture", e))?;
    let extra: &[CardId] = match character {
        CharacterId::Silent => &[
            CardId::Acrobatics,
            CardId::HiddenDaggers,
            CardId::HandTrick,
            CardId::Backflip,
            CardId::DeadlyPoison,
        ],
        CharacterId::Defect => &[
            CardId::Glacier,
            CardId::Coolheaded,
            CardId::DarknessCard,
            CardId::LoopCard,
            CardId::Capacitor,
        ],
        CharacterId::Regent => &[
            CardId::FallingStar,
            CardId::AstralPulse,
            CardId::VoidForm,
            CardId::Glow,
            CardId::Glimmer,
        ],
        CharacterId::Necrobinder => &[
            CardId::PullAggro,
            CardId::Protector,
            CardId::GraveWarden,
            CardId::SleightOfFlesh,
            CardId::DrainPower,
        ],
        _ => return Err(issue("boss_fixture", "An AllChar hero is required")),
    };
    let mut deck = rm.run_state.master_deck.clone();
    for (i, &id) in extra.iter().cycle().take(usize::from(act) + 4).enumerate() {
        deck.push(
            card_pod_from_id(id, i < usize::from(act))
                .ok_or_else(|| issue("boss_fixture", id.to_python_name()))?,
        );
    }
    rm.debug_set_master_deck(deck);
    let map = rm
        .run_state
        .current_act_map
        .as_ref()
        .ok_or_else(|| issue("boss_fixture", "No act graph"))?;
    let start = map
        .start
        .ok_or_else(|| issue("boss_fixture", "No entrance"))?;
    let boss = (if second { map.second_boss } else { map.boss })
        .ok_or_else(|| issue("boss_fixture", "No requested boss node"))?;
    let destination = map.point(boss).coord;
    let mut queue = VecDeque::from([vec![start]]);
    let mut seen = BTreeSet::from([start]);
    let route = loop {
        let route = queue
            .pop_front()
            .ok_or_else(|| issue("boss_fixture", "Boss is unreachable"))?;
        let node = *route.last().expect("map route");
        if node == boss {
            break route;
        }
        for &child in map.children_idx_of(node) {
            if seen.insert(child) {
                let mut next = route.clone();
                next.push(child);
                queue.push_back(next);
            }
        }
    };
    let path: Vec<_> = route[1..route.len() - 1]
        .iter()
        .map(|&i| map.point(i).coord)
        .collect();
    let parent = *path
        .last()
        .ok_or_else(|| issue("boss_fixture", "No boss approach node"))?;
    rm.debug_place_on_map(
        act,
        parent,
        path,
        parent.row + 1,
        i32::from(act - 1) * 16 + parent.row + 1,
    )
    .map_err(|e| issue("boss_fixture", e))?;
    Ok((rm, destination.col))
}

pub(crate) fn boss_panel(models: &mut LiveModels, steps: u32) -> Result<Value> {
    let _scope = sts2_e2e::build::Scope::enter(BUILD);
    let mut fights = Vec::new();
    for &character in sts2_e2e::env::characters_for(BUILD)
        .iter()
        .filter(|&&id| id != CharacterId::Ironclad)
    {
        let net = models.selected(character)?;
        for (index, (act, ascension, second)) in
            [(1, 0, false), (2, 3, false), (3, 10, false), (3, 10, true)]
                .into_iter()
                .enumerate()
        {
            let seed = 809160 + index as i64;
            let (mut rm, destination) = boss_approach(character, act, ascension, second, seed)?;
            let mut driver = Driver::new(seed);
            let mut cohort = Cohort::default();
            let mut seen = BTreeSet::new();
            let next = driver.peek(&mut rm);
            let decision = match &next {
                Next::Decision(d) => Some(d.as_ref()),
                _ => None,
            };
            let outcome = evaluate(net, &rm, Context::Map, decision, &mut seen);
            cohort.record(&rm, Context::Map, &outcome);
            driver
                .apply(
                    &mut rm,
                    &json!({"action":"move","col":destination}),
                    ApplyKind::Run { strict: true },
                )
                .map_err(|e| issue("boss_fixture", e))?;
            let encounter = run_wire::combat_encounter_id(&rm)
                .ok_or_else(|| issue("boss_fixture", "The simulator did not start combat"))?;
            walk(net, rm, seed, steps, &mut cohort, &mut seen, true)?;
            fights.push(
                json!({"character":character_str(character),"act":act,"ascension":ascension,
                "second_boss":second,"encounter":encounter,"seed":seed,"metrics":cohort.report()}),
            );
        }
    }
    Ok(
        json!({"source":"configured_simulator_boss_fights","upstream_revision":model::REVISION,"fights":fights}),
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
    #[ignore = "requires original AllChar weights"]
    fn golden_compass_model_smoke_keeps_visible_path_and_later_forks() {
        use sts2_core::{RelicId::GoldenCompass, map_generator::generate_golden_path_map};
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let pin = model::Checkpoint::AllChar;
        let net = model::load_checkpoint(pin, &pin.default_weights()).unwrap();
        for act in [2, 3] {
            let mut run = new_run_for(742090, CharacterId::Defect, 2);
            run.debug_park_at_act_entrance(act, i32::from(act - 1) * 16)
                .unwrap();
            run.run_state.relics.push(GoldenCompass);
            if act == 2 {
                run.run_state.relic_counters.insert(GoldenCompass, 2);
                run.run_state.current_act_map = Some(generate_golden_path_map(1));
            }
            for ctx in [Context::Map, Context::CardReward] {
                let mut original = run.clone();
                if ctx == Context::CardReward {
                    let coord = original
                        .run_state
                        .current_act_map
                        .as_ref()
                        .unwrap()
                        .points
                        .iter()
                        .find(|p| {
                            p.coord.row == 1
                                && p.point_type == sts2_core::map::MapPointType::Monster
                        })
                        .unwrap()
                        .coord;
                    original
                        .debug_place_on_map(act, coord, vec![coord], 2, i32::from(act - 1) * 16 + 1)
                        .unwrap();
                    sts2_wire::graft::open_card_offer(
                        &mut original,
                        &json!(["GLACIER", "SKIM"]),
                        true,
                        false,
                        None,
                    )
                    .unwrap();
                }
                let next = Driver::new(0).peek(&mut original);
                let actions = match &next {
                    Next::Decision(d) => d.actions.as_slice(),
                    Next::Forced(f) => std::slice::from_ref(&f.action),
                    _ => panic!("missing decision"),
                };
                let mut raw = sim_observation::screen(&original, ctx, actions).unwrap();
                let relic = raw["run_state"]["relics"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|r| r["id"] == "GOLDEN_COMPASS")
                    .unwrap();
                relic["counter"] = json!(3);
                let obs = observation::sanitize(&raw, ctx).unwrap();
                let rebuilt = engine::reconstruct(&obs).unwrap();
                assert!(rebuilt.run_state.relics.contains(&GoldenCompass));
                assert_eq!(
                    rebuilt
                        .run_state
                        .relic_counters
                        .get(&GoldenCompass)
                        .copied(),
                    (act == 2).then_some(2)
                );
                let result = engine::advise(&net, &obs).unwrap();
                if ctx == Context::Map && act == 2 {
                    assert_eq!(result["status"], "forced");
                    assert_eq!(result["legal_actions"][0]["action"]["col"], 3);
                } else {
                    let Next::Decision(d) = next else {
                        panic!("expected a choice")
                    };
                    assert!(matches!(
                        compare_screen(&net, &original, &obs, &d).unwrap(),
                        Parity::ScreenExact
                    ));
                }
                let mut incomplete = obs;
                incomplete.board["map"] = Value::Null;
                assert!(engine::reconstruct(&incomplete).is_err());
            }
        }
    }

    #[test]
    #[ignore = "requires original Ironclad weights"]
    fn toy_box_model_smoke_restores_map_and_card_reward_after_each_melt() {
        use sts2_core::RelicId::*;
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let net = model::load(&model::default_weights()).unwrap();
        let mut run = new_run_for(742090, CharacterId::Ironclad, 3);
        run.debug_park_at_act_entrance(2, 16).unwrap();
        let wax = [
            RedSkull,
            BookOfFiveRings,
            Permafrost,
            VenerableTeaSet,
            MercuryHourglass,
        ];
        run.run_state.relics.push(ToyBox);
        run.run_state.relics.extend(wax);
        run.run_state.wax_relics.extend(wax);
        for count in 0..=15 {
            run.run_state.relic_counters.insert(ToyBox, count);
            if count > 0 && count % sts2_content::relics::shop_event::TOY_BOX_COMBATS == 0 {
                run.run_state.melt_next_wax_relic().unwrap();
            }
            for ctx in [Context::Map, Context::CardReward] {
                let mut original = run.clone();
                if ctx == Context::CardReward {
                    let map = original.run_state.current_act_map.as_ref().unwrap();
                    let coord = map
                        .points
                        .iter()
                        .find(|p| {
                            p.coord.row == 1
                                && p.point_type == sts2_core::map::MapPointType::Monster
                        })
                        .unwrap()
                        .coord;
                    original
                        .debug_place_on_map(2, coord, vec![coord], 2, 17)
                        .unwrap();
                    sts2_wire::graft::open_card_offer(
                        &mut original,
                        &json!(["ANGER", "SHRUG_IT_OFF"]),
                        true,
                        false,
                        None,
                    )
                    .unwrap();
                }
                let Next::Decision(decision) = Driver::new(0).peek(&mut original) else {
                    panic!("Missing {ctx:?} decision");
                };
                let raw = sim_observation::screen(&original, ctx, &decision.actions).unwrap();
                let obs = observation::sanitize(&raw, ctx).unwrap();
                let rebuilt = engine::reconstruct(&obs).unwrap();
                assert_eq!(rebuilt.run_state.wax_relics, run.run_state.wax_relics);
                assert_eq!(rebuilt.run_state.melted_relics, run.run_state.melted_relics);
                assert_eq!(rebuilt.run_state.relic_counters[&ToyBox], count);
                assert!(
                    matches!(
                        compare_screen(&net, &original, &obs, &decision).unwrap(),
                        Parity::ScreenExact
                    ),
                    "{count} {ctx:?}"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires the original AllChar weights"]
    fn allchar_model_smoke_neow_card_reward_and_nested_event_fights() {
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let mut models = LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
        let net = models.selected(CharacterId::Defect).unwrap();
        // The original policy picks a card at the entrance and later enters
        // Punch Off (A6) or Dense Vegetation (A9) from a question mark.
        for (level, seed, fights) in [(6, 892715, 10), (9, 895715, 15)] {
            let mut cohort = Cohort::default();
            walk(
                net,
                new_run_for(seed, CharacterId::Defect, level),
                seed,
                100,
                &mut cohort,
                &mut BTreeSet::new(),
                false,
            )
            .unwrap();
            assert!(cohort.blocked.is_empty(), "A{level}: {:?}", cohort.blocked);
            let event = &cohort.combat_by_tier["Event"];
            assert_eq!(event.ok + event.forced, fights);
            assert_eq!(event.combat_oracle_blocked, 0);
            let rewards = &cohort.contexts["card_reward"];
            assert!(rewards.ok > 0);
            assert_eq!(rewards.ok, rewards.screen_policy_exact);
        }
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
    fn native_allchar_projects_the_remaining_shell_budget() {
        use sts2_core::{card_effects::apply_power_to_creature, powers::PowerKind};
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let mut rm = opening_combat(CharacterId::Silent);
        let source = rm.combat.as_mut().unwrap();
        let enemy = source.enemy_uids[0];
        apply_power_to_creature(source, enemy, PowerKind::HardenedShell, 20);
        source
            .powers
            .iter_mut()
            .find(|p| p.kind == PowerKind::HardenedShell)
            .unwrap()
            .counter = 17;
        let frame = advisor::allchar_frame(&rm, rm.combat.as_ref().unwrap()).unwrap();
        assert!(
            frame["enemies"][0]["powers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == "HARDENED_SHELL" && p["display_amount"] == 3)
        );
        let obs = native_current::sanitize(&frame).unwrap();
        let rm = engine::reconstruct(&obs).unwrap();
        let shell = rm
            .combat
            .as_ref()
            .unwrap()
            .powers
            .iter()
            .find(|p| p.kind == PowerKind::HardenedShell)
            .unwrap();
        assert_eq!(shell.counter, 17);
    }

    #[test]
    fn native_allchar_admits_only_confirmed_thievery_tally() {
        use sts2_core::{card_effects::apply_power_to_creature, powers::PowerKind};
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let mut rm = opening_combat(CharacterId::Necrobinder);
        let source = rm.combat.as_mut().unwrap();
        let enemy = source.enemy_uids[0];
        apply_power_to_creature(source, enemy, PowerKind::Thievery, 20);
        for already_stolen in [0, 7, 40] {
            rm.combat
                .as_mut()
                .unwrap()
                .powers
                .iter_mut()
                .find(|p| p.kind == PowerKind::Thievery)
                .unwrap()
                .counter = already_stolen;
            let mut frame = advisor::allchar_frame(&rm, rm.combat.as_ref().unwrap()).unwrap();
            let obs = native_current::sanitize(&frame).unwrap();
            let rebuilt = engine::reconstruct(&obs).unwrap();
            engine::checked_actions(&obs, &rebuilt).unwrap();
            let fight = rebuilt.combat.unwrap();
            let power = fight
                .powers
                .iter()
                .find(|p| p.kind == PowerKind::Thievery)
                .unwrap();
            assert_eq!(power.amount, 20);
            assert_eq!(power.counter, already_stolen);
            frame["enemies"][0]["powers"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|p| p["id"] == "THIEVERY")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("vars");
            let obs = native_current::sanitize(&frame).unwrap();
            assert_eq!(
                engine::reconstruct(&obs).err().unwrap().code,
                "native_current_thievery"
            );
        }
    }

    #[test]
    fn a10_second_boss_uses_the_visible_second_map_node() {
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let (mut rm, col) = boss_approach(CharacterId::Regent, 3, 10, true, 809163).unwrap();
        let actions = run_wire::available_actions(&rm);
        let screen =
            sim_observation::screen(&rm, Context::Map, actions.as_array().unwrap()).unwrap();
        let obs = observation::sanitize(&screen, Context::Map).unwrap();
        let rebuilt = engine::reconstruct(&obs).unwrap();
        let (_, legal) = engine::checked_actions(&obs, &rebuilt).unwrap();
        assert_eq!(legal.len(), 1);
        assert_eq!(legal[0]["action"]["col"], col);
        assert_eq!(
            legal[0]["action"]["row"],
            obs.board["map"]["second_boss"]["row"]
        );
        let mut driver = Driver::new(809163);
        let expected = rm.run_state.generated_rooms[2].second_boss_id.unwrap();
        driver
            .apply(
                &mut rm,
                &json!({"action":"move","col":col}),
                ApplyKind::Run { strict: true },
            )
            .unwrap();
        assert_eq!(run_wire::combat_encounter_id(&rm), Some(expected));
    }

    #[test]
    fn live_character_switch_requires_the_new_characters_map() {
        use super::super::session::{Position, Session};
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let mut session = Session::new(1);
        for (index, ch) in [CharacterId::Silent, CharacterId::Defect]
            .into_iter()
            .enumerate()
        {
            let rm = opening_combat(ch);
            let mut frame = advisor::allchar_frame(&rm, rm.combat.as_ref().unwrap()).unwrap();
            frame["capabilities"]["spiremind_allchar"] = json!(1);
            let map = frame["map"].clone();
            frame["state_id"] = json!(index + 1);
            frame["request_id"] = json!(format!("a{}", index + 1));
            let p = Position {
                session: 1,
                state_id: index as u64 + 1,
                request_id: index as u64 + 1,
            };
            if index != 0 {
                frame.as_object_mut().unwrap().remove("map");
                assert_eq!(
                    session.observe_native(&frame, p).err().unwrap().code,
                    "missing_visible_map"
                );
            }
            frame["map"] = map;
            let obs = session.observe_native(&frame, p).unwrap();
            assert_eq!(
                model::observed_character(&obs.board["run_state"]).unwrap(),
                ch
            );
        }
    }

    #[test]
    fn live_calculated_cards_require_current_history_totals() {
        use super::super::session::{Position, Session};
        use sts2_content::cards::spec_index::card_pod_from_id;
        use sts2_core::cards::CardId;
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let mut rm = opening_combat(CharacterId::Defect);
        let fight = rm.combat.as_mut().unwrap();
        fight.add_card_to_draw_pile(card_pod_from_id(CardId::HelixDrill, false).unwrap());
        fight.add_card_to_draw_pile(card_pod_from_id(CardId::GoldAxe, false).unwrap());
        fight.combat_log.energy_spent_this_turn = 2;
        fight.combat_log.player_card_plays_this_combat = 7;
        let mut frame = advisor::allchar_frame(&rm, rm.combat.as_ref().unwrap()).unwrap();
        frame["capabilities"]["spiremind_allchar"] = json!(1);
        let p = Position {
            session: 1,
            state_id: 1,
            request_id: 1,
        };
        let obs = Session::new(1).observe_native(&frame, p).unwrap();
        let fight = engine::reconstruct(&obs).unwrap().combat.unwrap();
        assert_eq!(fight.combat_log.energy_spent_this_turn, 2);
        assert_eq!(fight.combat_log.player_card_plays_this_combat, 7);
        for field in [native_current::ENERGY_SPENT, native_current::FINISHED_PLAYS] {
            let mut missing = frame.clone();
            missing["player"].as_object_mut().unwrap().remove(field);
            assert_eq!(
                Session::new(1)
                    .observe_native(&missing, p)
                    .err()
                    .unwrap()
                    .code,
                "native_current_card_history"
            );
            let legacy = native_current::sanitize(&missing).unwrap();
            assert!(engine::reconstruct(&legacy).is_ok());
        }
    }

    #[test]
    #[ignore = "requires the original AllChar checkpoint"]
    fn allchar_model_smoke_ignores_nested_future_fields() {
        let _scope = sts2_e2e::build::Scope::enter(BUILD);
        let pin = Checkpoint::AllChar;
        let net = model::load_checkpoint(pin, &pin.default_weights()).unwrap();
        for &ch in sts2_e2e::env::characters_for(BUILD)
            .iter()
            .filter(|&&id| id != CharacterId::Ironclad)
        {
            let rm = opening_combat(ch);
            let mut frame = advisor::allchar_frame(&rm, rm.combat.as_ref().unwrap()).unwrap();
            let expected = native_current::sanitize(&frame).unwrap();
            frame["rng"] = json!({"future_result": 31});
            frame["run_state"]["future_rewards"] = json!(["canary"]);
            frame["draw_pile"]["pinned_top"] = json!([0]);
            frame["draw_pile"]["cards"]
                .as_array_mut()
                .unwrap()
                .reverse();
            frame["enemies"][0]["ai"] = json!({"forced_next":"canary"});
            frame["enemies"][0]["future_intents"] = json!(["canary"]);
            let actual = native_current::sanitize(&frame).unwrap();
            assert_eq!(actual.board, expected.board);
            let source = rm.combat.as_ref().unwrap();
            let actions = advisor::board_actions(source).unwrap();
            let policy = |obs| {
                advisor::candidate_policy(&net, engine::reconstruct(obs).unwrap(), &actions)
                    .unwrap()
            };
            assert!(advisor::policy_difference(&policy(&expected), &policy(&actual)).is_empty());
        }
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
                false,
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
