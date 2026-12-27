//! Offline counterfactual search. Input is a projected observation, never the evaluator's run.
use super::*;
use std::path::PathBuf;
use sts2_core::run_manager::RunManager;
mod panel;

#[derive(Clone, Debug, clap::Args, Serialize)]
pub(crate) struct Args {
    #[arg(long, default_value = "defect")]
    character: String,
    #[arg(long,default_value_t=6,value_parser=clap::value_parser!(u8).range(0..=10))]
    ascension: u8,
    #[arg(long,default_value_t=97031001,value_parser=clap::value_parser!(i64).range(1..=2000000000))]
    seed: i64,
    #[arg(long,default_value_t=3,value_parser=clap::value_parser!(u8).range(3..=5))]
    top: u8,
    #[arg(long,default_value_t=2,value_parser=clap::value_parser!(u8).range(1..=3))]
    horizon: u8,
    #[arg(long,default_value_t=2,value_parser=clap::value_parser!(u8).range(2..=16))]
    worlds: u8,
    /// Isolate one campaign for profiling, without extra paired fights.
    #[arg(long, value_enum)]
    only: Option<Arm>,
    /// Optional offline timing mode. Repeat to simulate superseding positions.
    #[arg(long)]
    capture: Vec<PathBuf>,
    #[arg(long,default_value_t=500,value_parser=clap::value_parser!(u64).range(1..=5000))]
    budget_ms: u64,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, clap::ValueEnum)]
enum Arm {
    A,
    B,
    C,
    D,
}
const ARMS: [Arm; 4] = [Arm::A, Arm::B, Arm::C, Arm::D];

#[derive(Debug, Serialize)]
struct Pick {
    id: usize,
    reason: &'static str,
    evidence: Value,
}
fn pick(id: usize, reason: &'static str, evidence: Value) -> Pick {
    Pick {
        id,
        reason,
        evidence,
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
struct Leaf {
    hp: i32,
    drinks: usize,
    won: bool,
    dead: bool,
    turns: u16,
    value: f32,
}
fn leaf(cs: &CombatState, drinks: usize, start: u16) -> Leaf {
    Leaf {
        hp: cs.player.current_hp,
        drinks,
        won: cs.is_over && cs.player_won,
        dead: cs.is_over && !cs.player_won,
        turns: cs.round.saturating_sub(start),
        value: outcome(cs).upstream_value,
    }
}

fn project(
    net: &E2eNet,
    base: &RunManager,
    first: &Action,
    horizon: u8,
    budget: &Budget,
) -> Result<Leaf> {
    let mut rm = base.clone();
    let start = rm.combat.as_ref().ok_or_else(invalid)?.round;
    let mut drinks = 0;
    for step in 0..64 {
        budget.check()?;
        let a = if step == 0 {
            first.clone()
        } else {
            scenarios::policy(net, &rm)?
        };
        budget.check()?;
        let cs = rm.combat.as_mut().ok_or_else(invalid)?;
        if !legal_actions(cs).contains(&a) {
            return Err(invalid());
        }
        drinks += usize::from(matches!(a, Action::DrinkPotion { .. }));
        if matches!(
            apply(cs, a),
            StepResult::IllegalPlay | StepResult::InvalidTarget
        ) {
            return Err(invalid());
        }
        if cs.is_over || cs.round.saturating_sub(start) >= u16::from(horizon) {
            return Ok(leaf(cs, drinks, start));
        }
    }
    Err(Failure::new(
        "hybrid_depth",
        "Synthetic continuation exceeded 64 actions",
    ))
}

// Pareto vetoes across every paired world. No compensating score or fitted weights.
// A survival rescue may spend resources. All other changes preserve both HP and potions.
fn dominates(base: &[Leaf], alt: &[Leaf]) -> Option<&'static str> {
    if base.len() < 2 || base.len() != alt.len() || alt.iter().any(|a| a.dead) {
        return None;
    }
    if base.iter().all(|b| b.dead) {
        return Some("sampled_rescue");
    }
    let all = |p: fn(&Leaf, &Leaf) -> bool| base.iter().zip(alt).all(|(b, a)| p(b, a));
    if !all(|b, a| {
        !b.dead
            && (!b.won || a.won)
            && a.hp >= b.hp
            && a.drinks <= b.drinks
            && (a.won || a.value >= b.value)
    }) {
        return None;
    }
    if all(|b, a| a.won && !b.won) {
        Some("sampled_finish")
    } else if all(|b, a| a.hp - b.hp >= 5) {
        Some("hp_saved")
    } else if all(|b, a| a.drinks < b.drinks) {
        Some("potion_saved")
    } else {
        None
    }
}

fn sampled(
    net: &E2eNet,
    obs: &Observation,
    root: &Root,
    args: &Args,
    budget: &Budget,
) -> Result<Pick> {
    let count = root.priors.len().min(args.top.into());
    let mut results = vec![Vec::new(); count];
    let base = engine::reconstruct(obs)?;
    for world in 0..args.worlds {
        let mut synthetic = base.clone();
        let cs = synthetic.combat.as_mut().ok_or_else(invalid)?;
        // Fixed common random numbers, independent of campaign, trajectory and action.
        blindfold::belief_root(cs, 0x71_0000 + u64::from(world));
        if legal_actions(cs).as_slice() != root.actions.as_slice() {
            return Err(invalid());
        }
        for (samples, (idx, _)) in results.iter_mut().zip(&root.priors) {
            samples.push(project(
                net,
                &synthetic,
                &root.actions[*idx],
                args.horizon,
                budget,
            )?);
        }
    }
    budget.check()?;
    let b = &results[0];
    for (i, samples) in results.iter().enumerate().skip(1) {
        if let Some(reason) = dominates(b, samples) {
            return Ok(pick(
                root.priors[i].0,
                reason,
                json!({"base":b,"other":samples}),
            ));
        }
    }
    Ok(pick(root.greedy(), "veto", json!({"by_rank":results})))
}

struct Node {
    first: usize,
    cs: CombatState,
    line: Vec<Value>,
    q: f32,
}
fn tactical(root: &Root, width: usize, budget: &Budget) -> Result<Option<Pick>> {
    // One-step terminal checks include low-prior classes. A beam keeps the
    // best prefixes by the original simulator's in-progress estimate only.
    let mut frontier = vec![];
    let mut direct_death = false;
    let mut safe = None;
    for &(id, _) in &root.priors {
        budget.check()?;
        let a = &root.actions[id];
        let Ok(cs) = advance(&root.fight, a)? else {
            continue;
        };
        if cs.is_over && !cs.player_won {
            direct_death |= id == root.greedy();
            continue;
        }
        safe.get_or_insert(id);
        if cs.is_over && cs.player_won && id == root.greedy() {
            return Ok(Some(pick(id, "already_won", Value::Null)));
        }
        if matches!(a, Action::DrinkPotion { .. })
            || cs.player.current_hp < root.fight.player.current_hp
        {
            continue;
        }
        if cs.is_over {
            return Ok(Some(pick(
                id,
                "lethal",
                json!([root.details[id]["action"]]),
            )));
        }
        if frontier.len() < width
            && root.priors[..width.min(root.priors.len())]
                .iter()
                .any(|p| p.0 == id)
        {
            frontier.push(Node {
                first: id,
                cs,
                line: vec![root.details[id]["action"].clone()],
                q: 0.,
            });
        }
    }
    if direct_death && let Some(id) = safe {
        return Ok(Some(pick(id, "immediate_rescue", Value::Null)));
    }
    for _ in 1..4 {
        let mut next = Vec::new();
        for n in frontier {
            for a in legal_actions(&n.cs) {
                budget.check()?;
                if !matches!(a, Action::PlayCard { .. }) {
                    continue;
                }
                let Some(label) = root.label(&n.cs, &a) else {
                    continue;
                };
                let Ok(cs) = advance(&n.cs, &a)? else {
                    continue;
                };
                if cs.player.current_hp < root.fight.player.current_hp {
                    continue;
                }
                let mut line = n.line.clone();
                line.push(label);
                if cs.is_over {
                    if cs.player_won {
                        return Ok(Some(pick(n.first, "beam_lethal", json!(line))));
                    }
                    continue;
                }
                next.push(Node {
                    first: n.first,
                    q: sts2_core::evaluate_in_progress(&cs),
                    cs,
                    line,
                });
            }
        }
        next.sort_by(|a, b| b.q.total_cmp(&a.q));
        next.truncate(width);
        frontier = next;
        if frontier.is_empty() {
            break;
        }
    }
    Ok(None)
}

fn decide(
    net: &E2eNet,
    obs: &Observation,
    root: &Root,
    arm: Arm,
    args: &Args,
    spent: &mut bool,
    budget: &Budget,
) -> Result<Pick> {
    budget.check()?;
    let id = root.greedy();
    if root.priors.is_empty() || arm == Arm::A {
        return Ok(pick(id, "baseline", Value::Null));
    }
    if arm == Arm::B {
        let best = search(root, budget, Profile::Iteration1.settings())?.best;
        return Ok(pick(
            if best.confirmed.is_empty() {
                id
            } else {
                best.root_action_id
            },
            "sm05",
            json!(best),
        ));
    }
    if let Some(p) = tactical(root, args.top.into(), budget)? {
        return Ok(p);
    }
    let endangered = paired::incoming(&root.fight)
        .is_some_and(|x| x >= i64::from(root.fight.player.current_hp + root.fight.player.block));
    if *spent || (!endangered && root.priors[0].1 >= 0.7) {
        return Ok(pick(id, "gate", Value::Null));
    }
    *spent = true;
    sampled(net, obs, root, args, budget)
}
fn guarded(
    net: &E2eNet,
    obs: &Observation,
    root: &Root,
    arm: Arm,
    args: &Args,
    spent: &mut bool,
    budget: &Budget,
) -> Result<Pick> {
    let p = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        decide(net, obs, root, arm, args, spent, budget)
    }))
    .unwrap_or_else(|_| {
        Err(Failure::new(
            "hybrid_panic",
            "Discarded failed private simulation",
        ))
    })?;
    budget.check()?;
    Ok(p)
}
pub(crate) fn study(models: &mut LiveModels, args: Args) -> Result<(Value, bool)> {
    let _scope = Scope::enter(BUILD);
    model::check_build(BUILD.as_str())?;
    if args.top == 4 {
        return Err(Failure::new("top", "Select top 3 or 5"));
    }
    if args.capture.is_empty() {
        let hero = sts2_e2e::env::parse_character_for(&args.character, BUILD)
            .map_err(|e| Failure::new("character", e))?;
        return panel::compare(models.selected(hero)?, hero, &args);
    }
    if args.only.is_some() {
        return Err(Failure::new("mode", "--only is for campaign timing"));
    }
    // A replay stream has one hero. A superseding frame cancels the scoped worker.
    if args.capture.len() > 8 {
        return Err(Failure::new(
            "batch",
            "Replay up to eight frames per cancellation test",
        ));
    }
    let first = native_current::sanitize(&read_capture(&args.capture[0])?)?;
    let hero = model::observed_character(&first.board["run_state"])?;
    let net = models.selected(hero)?;
    let mut frames = vec![];
    for path in &args.capture {
        let obs = native_current::sanitize(&read_capture(path)?)?;
        if model::observed_character(&obs.board["run_state"])? != hero {
            return Err(invalid());
        }
        let at = Instant::now();
        let root = prepare(net, &obs)?;
        let ms = at.elapsed().as_secs_f64() * 1000.;
        frames.push((obs, root, ms));
    }
    let cancels: Vec<_> = frames.iter().map(|_| AtomicBool::new(false)).collect();
    let rows = std::thread::scope(|s| {
        let mut jobs = Vec::new();
        let mut out = vec![];
        // Joined before leaving scope. The previous token is retired on publication.
        for (i, (obs, root, ms)) in frames.iter().enumerate() {
            if i > 0 {
                cancels[i - 1].store(true, Ordering::Release)
            }
            let token = &cancels[i];
            let cfg = &args;
            let worker = move || {
                let _scope = Scope::enter(BUILD);
                let at = Instant::now();
                let budget = Budget {
                    cancelled: token,
                    deadline: Some(at + Duration::from_millis(cfg.budget_ms)),
                };
                let p = guarded(net, obs, root, Arm::D, cfg, &mut false, &budget);
                json!({"state":obs.board["state_id"],"baseline":root.details[root.greedy()],"baseline_ms":ms,
                    "search_ms":at.elapsed().as_secs_f64()*1000.,"pick":p.as_ref().ok(),"action":p.as_ref().ok().map(|x|&root.details[x.id]),"error":p.err()})
            };
            jobs.push(s.spawn(worker));
        }
        for (i, j) in jobs.into_iter().enumerate() {
            let mut r = j.join().map_err(|_| invalid())?;
            if cancels[i].load(Ordering::Acquire) {
                r["pick"] = Value::Null;
                r["action"] = Value::Null;
                r["superseded"] = json!(true);
            }
            out.push(r)
        }
        Ok::<_, Failure>(out)
    })?;
    Ok((
        json!({"offline":true,"model":Checkpoint::for_character(hero).pin(),"probe":net.has_probe(),"results":rows}),
        true,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::tests::native_board;
    fn leaf_at(hp: i32, drinks: usize) -> Leaf {
        Leaf {
            hp,
            drinks,
            won: false,
            dead: hp <= 0,
            turns: 1,
            value: 0.,
        }
    }
    #[test]
    fn veto_unpaired_hp_potion_and_survival_tradeoffs() {
        let a = leaf_at(10, 1);
        let b = leaf_at(15, 1);
        let dead = leaf_at(0, 0);
        assert_eq!(dominates(&[a, a], &[b, b]), Some("hp_saved"));
        assert_eq!(dominates(&[a, a], &[b, a]), None);
        assert_eq!(dominates(&[a, a], &[b, dead]), None);
        assert_eq!(dominates(&[a, a], &[b, leaf_at(20, 2)]), None);
        assert_eq!(dominates(&[a], &[b]), None);
        assert_eq!(
            dominates(&[a, a], &[leaf_at(10, 0); 2]),
            Some("potion_saved")
        );
        assert_eq!(dominates(&[dead, dead], &[a, b]), Some("sampled_rescue"));
        assert_eq!(
            dominates(&[a, a], &[Leaf { won: true, ..a }; 2]),
            Some("sampled_finish")
        );
        assert_eq!(dominates(&[a, a], &[Leaf { value: -0.1, ..b }; 2]), None);
        assert_eq!(dominates(&[Leaf { won: true, ..a }; 2], &[b, b]), None);
    }
    #[test]
    fn cancellation_and_expired_budget_are_not_decisions() {
        for cancel in [true, false] {
            let flag = AtomicBool::new(cancel);
            let budget = Budget {
                cancelled: &flag,
                deadline: Some(Instant::now()),
            };
            assert_eq!(
                budget.check().unwrap_err().code,
                if cancel {
                    "plan_cancelled"
                } else {
                    "plan_timeout"
                }
            );
        }
    }
    #[test]
    #[ignore = "requires original Ironclad weights"]
    fn hybrid_model_smoke_uses_only_projected_information() {
        let _scope = Scope::enter(BUILD);
        let net = model::load(&model::default_weights()).unwrap();
        assert!(!net.has_probe());
        let mut frame = native_board();
        let config = Args {
            character: "ironclad".into(),
            seed: 123,
            ascension: 6,
            worlds: 2,
            horizon: 2,
            top: 3,
            only: None,
            capture: vec![],
            budget_ms: 500,
        };
        let test = |frame: &Value| {
            let obs = native_current::sanitize(frame).unwrap();
            let root = prepare(&net, &obs).unwrap();
            let before = root.fight.clone();
            let budget = Budget {
                cancelled: &AtomicBool::new(false),
                deadline: None,
            };
            let pick = sampled(&net, &obs, &root, &config, &budget).unwrap();
            assert!(root.priors.iter().take(3).any(|p| p.0 == pick.id));
            assert_eq!(
                guarded(&net, &obs, &root, Arm::A, &config, &mut false, &budget)
                    .unwrap()
                    .id,
                root.greedy()
            );
            let _ = tactical(&root, 5, &budget).unwrap();
            assert_eq!(root.fight, before);
            json!(pick)
        };
        let expected = test(&frame);
        frame["rng"] = json!({"seed":123});
        frame["draw_pile"]["cards"]
            .as_array_mut()
            .unwrap()
            .reverse();
        frame["enemies"][0]["ai"] = json!({"forced_next":"SECRET"});
        frame["cached_combat"] = json!({"future_intent":"SECRET"});
        assert_eq!(test(&frame), expected);
    }
}
