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

fn times(v: &mut [f64]) -> Value {
    if v.is_empty() {
        return Value::Null;
    }
    v.sort_by(f64::total_cmp);
    let at = |q: usize| v[(v.len() * q).div_ceil(100) - 1];
    json!({"n":v.len(),"p50":at(50),"p95":at(95),"max":at(100)})
}

fn mapped_root(net: &E2eNet, rm: &RunManager, d: &Decision) -> Result<(Root, Vec<usize>)> {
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
    Ok((root, map))
}

fn choose(
    net: &E2eNet,
    rm: &RunManager,
    d: &Decision,
    planned: bool,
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
    if planned {
        let at = Instant::now();
        // Fixed work rather than a machine-dependent time cap for pairs.
        let result = search(
            &root,
            &Budget {
                cancelled: &AtomicBool::new(false),
                deadline: None,
            },
        );
        stats.search.push(at.elapsed().as_secs_f64() * 1000.);
        match result {
            Err(e) => *stats.search_errors.entry(e.code).or_default() += 1,
            Ok(s) => {
                stats.capped += usize::from(s.cap_hit);
                stats.lines += s.lines_examined;
                stats.confirmed += usize::from(!s.best.confirmed.is_empty());
                stats.multi_step += usize::from(s.best.confirmed.len() > 1);
                *stats
                    .boundaries
                    .entry(format!("{:?}", s.best.boundary))
                    .or_default() += 1;
                if !s.best.confirmed.is_empty() {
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

fn run(net: &E2eNet, hero: CharacterId, a: u8, seed: i64, planned: bool) -> Result<Value> {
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
                "additional_search_ms":times(&mut stats.search),"stats":stats}));
            }
            Next::Forced(f) => {
                stats.forced_combat += usize::from(f.kind == ApplyKind::Combat);
                (f.action, f.kind)
            }
            Next::Decision(d) if d.dtype == dt::COMBAT_TURN => {
                choose(net, &rm, &d, planned, &mut stats)?
            }
            Next::Decision(d) => {
                let (logits, _) = model::infer(net, &d, &rm, &mut cache)?;
                d.class_action(argmax(&logits)).map_err(sim)?
            }
        };
        let before = env::hp_now(&rm);
        if kind == ApplyKind::Combat {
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
) -> Result<(Value, bool)> {
    let _scope = Scope::enter(BUILD);
    let net = models.selected(hero)?;
    let mut complete = true;
    let mut pairs = Vec::new();
    for seed in seed..seed + i64::from(count) {
        let mut play = |planned| {
            let result = run(net, hero, ascension, seed, planned)
                .unwrap_or_else(|e| json!({"outcome":"error","error":e}));
            complete &= matches!(result["outcome"].as_str(), Some("won" | "lost"));
            result
        };
        pairs.push(json!({"seed":seed,"baseline":play(false),"planned":play(true)}));
    }
    Ok((
        json!({"offline":true,"schema_version":1,"model":Checkpoint::for_character(hero).pin(),
        "character":character_str(hero),"ascension":ascension,"pairs":pairs,"complete":complete,
        "work":{"roots":ROOTS,"max_suffix_nodes":CAP.max_nodes,"max_suffix_plans":CAP.max_plans,"depth":DEPTH}}),
        complete,
    ))
}
