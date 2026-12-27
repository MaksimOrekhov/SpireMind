//! The evaluator alone owns the simulator seed. Only the sanitized observation
//! crosses into prepare(); the returned line is never played open-loop.
use super::super::advisor_experiment;
use super::*;
use std::collections::BTreeMap;
use sts2_advisor::board_targets::BoardTargets;
use sts2_core::{CharacterId, run_manager::RunManager};
use sts2_e2e::{
    contracts::dt,
    env::{self, ApplyKind, Decision, Driver, Next},
    net::argmax,
    tokens::TokCache,
};
use sts2_wire::emit::{combat::combat_action_to_value, names::character_str};

fn sim(e: impl ToString) -> Failure {
    Failure::new("simulator", e.to_string())
}

#[derive(Default, Serialize)]
struct Stats {
    decisions: usize,
    forced_combat: usize,
    native: usize,
    blocked: BTreeMap<&'static str, usize>,
    search_errors: BTreeMap<&'static str, usize>,
    boundaries: BTreeMap<String, usize>,
    confirmed: usize,
    multi_step: usize,
    changed: usize,
    vetoed: usize,
    root_classes: usize,
    examined_classes: usize,
    matched: usize,
    matched_changes: usize,
    changes: BTreeMap<&'static str, usize>,
    new_potion_first: usize,
    encounters: usize,
    legion_positions: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    trace: Vec<Value>,
    #[serde(skip)]
    total: Vec<f64>,
    capped: usize,
    lines: usize,
    potion_actions: usize,
    end_turns: usize,
    hp_loss: i64,
    hp_gain: i64,
    measured_steps: usize,
    enemy_hp_reduction: i64,
    block_delta: i64,
    next_turn_count: usize,
    next_turn_hp: i64,
    next_turn_value: f64,
    #[serde(skip)]
    baseline: Vec<f64>,
    #[serde(skip)]
    search: Vec<f64>,
}

fn micros(samples: &[f64]) -> Vec<u64> {
    samples
        .iter()
        .map(|ms| (1000. * ms).round() as u64)
        .collect()
}

fn times(v: &mut [f64]) -> Value {
    if v.is_empty() {
        return Value::Null;
    }
    v.sort_by(f64::total_cmp);
    let at = |q: usize| v[(v.len() * q).div_ceil(100) - 1];
    json!({"n":v.len(),"p50":at(50),"p95":at(95),"p99":at(99),"max":at(100)})
}

fn mapped_root(net: &E2eNet, rm: &RunManager, d: &Decision) -> Result<(Root, Vec<usize>)> {
    mapped_position(net, rm, d).map(|(root, map, _)| (root, map))
}

pub(super) fn mapped_position(
    net: &E2eNet,
    rm: &RunManager,
    d: &Decision,
) -> Result<(Root, Vec<usize>, Observation)> {
    let source = rm.combat.as_ref().ok_or_else(invalid)?;
    let frame = advisor_experiment::allchar_frame(rm, source)?;
    let obs = native_current::sanitize(&frame)?;
    let root = prepare(net, &obs)?;
    // Removed corpses leave holes on the simulator side. Prove a bijection
    // instead of relying on the two action lists sharing ordinal numbers.
    let live = BoardTargets::of(&root.fight);
    let actual = BoardTargets::of(source);
    let mut map = Vec::new();
    for a in &root.actions {
        let board = live
            .board_action(&combat_action_to_value(a))
            .ok_or_else(invalid)?;
        let key = actual.engine_action(&board).ok_or_else(invalid)?;
        let i = d
            .actions
            .iter()
            .position(|v| *v == key)
            .ok_or_else(invalid)?;
        if map.contains(&i) {
            return Err(invalid());
        }
        map.push(i);
    }
    if map.len() != d.actions.len() {
        return Err(invalid());
    }
    Ok((root, map, obs))
}

#[derive(Clone, Copy)]
struct Arm {
    planned: bool,
    settings: Settings,
    diagnose: bool,
}

pub(super) fn incoming(cs: &CombatState) -> Option<i64> {
    let rows = sts2_wire::emit::combat::enemy_telegraphs(cs).ok()?;
    let mut total = 0;
    for row in rows.as_array()? {
        for icon in row.as_array()? {
            if let Some(amount) = icon.get("effective_amount") {
                total += amount.as_i64()? * icon["times"].as_i64().unwrap_or(1);
            }
        }
    }
    Some(total)
}

// Compare the two proposed first actions on exactly the same accepted
// root, without a second inference and without peeking at the next state.
fn matched(root: &Root, s: &Search, stats: &mut Stats, arm: Arm, floor: i32) {
    stats.matched += 1;
    let greedy = root.greedy();
    let changed = !s.best.confirmed.is_empty() && s.best.root_action_id != greedy;
    stats.matched_changes += usize::from(changed);
    if !changed {
        return;
    }
    let original = s
        .alternatives
        .iter()
        .find(|line| line.root_action_id == greedy)
        .expect("greedy root included");
    let best = &s.best;
    if arm.planned {
        let reason = match (original.boundary, best.boundary) {
            (Stop::Defeat, _) => "avoid_defeat",
            (Stop::Victory, Stop::Victory) => "victory_carry",
            (_, Stop::Victory) => "verified_victory",
            _ => "end_turn_score",
        };
        *stats.changes.entry(reason).or_default() += 1;
        stats.new_potion_first += usize::from(
            matches!(
                root.actions[best.root_action_id],
                Action::DrinkPotion { .. }
            ) && !matches!(root.actions[greedy], Action::DrinkPotion { .. }),
        );
    }
    if arm.diagnose {
        let describe = |line: &Line| {
            json!({"action":root.details[line.root_action_id]["action"],
            "q":line.after_prefix.upstream_value,"policy":line.policy_probability,
            "score":line.score(arm.settings.prior),"end":line.boundary,"prefix":line.after_prefix,
            "steps":line.confirmed.iter().map(|a| a["card"]["id"].as_str().or(a["id"].as_str()).or(a["kind"].as_str())).collect::<Vec<_>>()})
        };
        stats.trace.push(
            json!({"decision":stats.decisions,"floor":floor,"turn":root.fight.round,
            "before":outcome(&root.fight),"incoming":incoming(&root.fight),"cap_hit":s.cap_hit,
            "greedy":describe(original),"plan":describe(best)}),
        );
    }
}

fn choose(
    net: &E2eNet,
    rm: &RunManager,
    d: &Decision,
    arm: Arm,
    stats: &mut Stats,
) -> Result<(Value, ApplyKind)> {
    stats.decisions += 1;
    let start = Instant::now();
    let (root, map) = match mapped_root(net, rm, d) {
        Ok(x) => x,
        Err(e) => {
            // Keep the run measurable with the same original policy on
            // both arms. Never count an oracle continuation as coverage.
            *stats.blocked.entry(e.code).or_default() += 1;
            let row = model::observed_combat_row(net, d, rm)?;
            let (logits, _) = model::forward(net, d, &row)?;
            return d.class_action(argmax(&logits)).map_err(sim);
        }
    };
    stats.native += 1;
    stats.baseline.push(start.elapsed().as_secs_f64() * 1000.);
    let mut idx = root.greedy();
    if root
        .fight
        .relics
        .iter()
        .any(|r| r.kind == sts2_core::RelicKind::PaelsLegion)
    {
        stats.legion_positions += 1;
    }
    if arm.planned || arm.diagnose {
        let at = Instant::now();
        // Fixed work rather than a machine-dependent time cap for pairs.
        let result = search(
            &root,
            &Budget {
                cancelled: &AtomicBool::new(false),
                deadline: None,
            },
            arm.settings,
        );
        stats.search.push(at.elapsed().as_secs_f64() * 1000.);
        stats.total.push(start.elapsed().as_secs_f64() * 1000.);
        match result {
            Err(e) => *stats.search_errors.entry(e.code).or_default() += 1,
            Ok(s) => {
                matched(&root, &s, stats, arm, rm.run_state.game_floor());
                stats.root_classes += root.priors.len();
                stats.examined_classes += root.priors.len().min(arm.settings.roots);
                stats.vetoed += usize::from(s.vetoed);
                stats.capped += usize::from(s.cap_hit);
                stats.lines += s.lines_examined;
                stats.confirmed += usize::from(!s.best.confirmed.is_empty());
                stats.multi_step += usize::from(s.best.confirmed.len() > 1);
                *stats
                    .boundaries
                    .entry(format!("{:?}", s.best.boundary))
                    .or_default() += 1;
                if arm.planned && !s.best.confirmed.is_empty() {
                    stats.changed += usize::from(s.best.root_action_id != idx);
                    idx = s.best.root_action_id;
                }
            }
        }
    }
    // Local deltas for the action actually selected by each arm. Do not
    // sample an unknown transition or advance through EndTurn for metrics.
    if let Ok(after) = advance(&root.fight, &root.actions[idx])? {
        stats.measured_steps += 1;
        stats.enemy_hp_reduction += outcome(&root.fight).enemy_hp - outcome(&after).enemy_hp;
        stats.block_delta += i64::from(after.player.block) - i64::from(root.fight.player.block);
    }
    d.member_action(map[idx]).map_err(sim)
}

fn run(net: &E2eNet, hero: CharacterId, a: u8, seed: i64, arm: Arm) -> Result<Value> {
    let mut rm = env::new_run_for(seed, hero, a);
    let mut driver = Driver::new(seed);
    let mut cache = TokCache::new();
    let mut stats = Stats::default();
    let mut last_turn = None;
    let mut checkpoints = Vec::new();
    for _ in 0..5000 {
        let next = driver.peek(&mut rm);
        if checkpoints.len() < usize::from(rm.run_state.act_index) {
            checkpoints.push(json!({"act":rm.run_state.act_index,"hp":env::hp_now(&rm),
                "gold":rm.run_state.gold,"relics":rm.run_state.relics.len(),"potions":rm.run_state.potions.len()}));
        }
        let (action, kind) = match next {
            Next::Terminal(t) => {
                return Ok(json!({"outcome":t.outcome,"error":t.error,"cap":t.cap,
                "floor":t.floor,"act":t.act,"hp":env::hp_now(&rm),"steps":t.steps,
                "gold":rm.run_state.gold,"relics":rm.run_state.relics.len(),"potions":rm.run_state.potions.len(),
                "act_entries":checkpoints,"baseline_ms":times(&mut stats.baseline),
                "additional_search_ms":times(&mut stats.search),"total_ms":times(&mut stats.total),
                "samples_us":{"baseline":micros(&stats.baseline),"search":micros(&stats.search),"total":micros(&stats.total)},
                "stats":stats}));
            }
            Next::Forced(f) => {
                stats.forced_combat += usize::from(f.kind == ApplyKind::Combat);
                (f.action, f.kind)
            }
            Next::Decision(d) if d.dtype == dt::COMBAT_TURN => {
                choose(net, &rm, &d, arm, &mut stats)?
            }
            Next::Decision(d) => {
                let (logits, _) = model::infer(net, &d, &rm, &mut cache)?;
                d.class_action(argmax(&logits)).map_err(sim)?
            }
        };
        let before = env::hp_now(&rm);
        if kind != ApplyKind::Combat {
            last_turn = None;
        } else {
            if last_turn.is_none() {
                stats.encounters += 1;
            }
            stats.potion_actions += usize::from(action["action"] == "drink_potion");
            stats.end_turns += usize::from(action["action"] == "end_turn");
            if let Some(cs) = rm.combat.as_ref() {
                let turn = (rm.run_state.game_floor(), cs.round);
                if last_turn != Some(turn) && cs.round > 1 {
                    stats.next_turn_count += 1;
                    stats.next_turn_hp += before;
                    stats.next_turn_value += f64::from(sts2_core::evaluate_in_progress(cs));
                }
                last_turn = Some(turn);
            }
        }
        driver.apply(&mut rm, &action, kind).map_err(sim)?;
        if kind == ApplyKind::Combat {
            let delta = env::hp_now(&rm) - before;
            stats.hp_gain += delta.max(0);
            stats.hp_loss += (-delta).max(0);
        }
    }
    Err(sim("5000-step guard"))
}

pub(crate) fn benchmark(
    models: &mut LiveModels,
    hero: CharacterId,
    ascension: u8,
    seed: i64,
    count: u8,
    profile: Profile,
    diagnose: bool,
) -> Result<(Value, bool)> {
    let _scope = Scope::enter(BUILD);
    let net = models.selected(hero)?;
    let mut complete = true;
    let mut pairs = Vec::new();
    for seed in seed..seed + i64::from(count) {
        let mut play = |planned| {
            let result = run(
                net,
                hero,
                ascension,
                seed,
                Arm {
                    planned,
                    settings: profile.settings(),
                    diagnose,
                },
            )
            .unwrap_or_else(|e| json!({"outcome":"error","error":e}));
            complete &= matches!(result["outcome"].as_str(), Some("won" | "lost"));
            result
        };
        pairs.push(json!({"seed":seed,"baseline":play(false),"planned":play(true)}));
    }
    Ok((
        json!({"offline":true,"schema_version":2,"model":Checkpoint::for_character(hero).pin(),
        "character":character_str(hero),"ascension":ascension,"pairs":pairs,"complete":complete,
        "profile":profile,"settings":profile.settings(),"depth":DEPTH,"shadow_on_greedy":diagnose}),
        complete,
    ))
}

#[cfg(test)]
mod tests;
