//! Development only. The driver that owns the panel seed is outside the
//! experiment. Each triple starts at a seedless graft of an observation.
use super::super::advisor_experiment;
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use sts2_core::{CharacterId, PowerKind, run_manager::RunManager};
use sts2_e2e::{
    contracts::dt,
    env::{self, ApplyKind, Driver, Next},
    net::argmax,
    tokens::TokCache,
};
use sts2_wire::emit::{combat::combat_action_to_value, names::character_str};

const WORLDS: usize = 8;
const WINDOW: usize = 120;
const HORIZON: usize = 32;

fn failed() -> Failure {
    Failure::new(
        "scenario_step",
        "Unable to validate the synthetic transition",
    )
}

// Drive every continuation with the actual checkpoint, including intermediate
// card selections. The original observation mask still applies after EndTurn.
pub(super) fn policy(net: &E2eNet, rm: &RunManager) -> Result<Action> {
    let cs = rm.combat.as_ref().ok_or_else(failed)?;
    let mut snapshot = rm.clone();
    let mut driver = Driver::new(0);
    let a = match driver.peek(&mut snapshot) {
        Next::Decision(d) if d.is_combat() => {
            let row = model::observed_combat_row(net, &d, &snapshot)?;
            let (logits, _) = model::forward(net, &d, &row)?;
            let id = d.members[argmax(&logits)][0];
            env::bridge_action(&d.actions[id]).map_err(|_| failed())?
        }
        Next::Forced(f) if f.kind == ApplyKind::Combat => legal_actions(cs)
            .into_iter()
            .find(|a| env::combat_to_rm(&combat_action_to_value(a)).is_ok_and(|v| v == f.action))
            .ok_or_else(failed)?,
        _ => return Err(failed()),
    };
    if !legal_actions(cs).contains(&a) {
        return Err(failed());
    }
    Ok(a)
}

fn metrics(cs: &CombatState, drinks: usize, steps: usize) -> Value {
    let effects = |kind| cs.player_power_amount(kind);
    json!({"won":cs.is_over && cs.player_won,"dead":cs.is_over && !cs.player_won,
        "state":outcome(cs),"drinks":drinks,"steps":steps,
        "strength":effects(PowerKind::Strength),"weak":effects(PowerKind::Weak),
        "vulnerable":effects(PowerKind::Vulnerable),"powers":cs.player_power_uids().len()})
}

fn rollout(net: &E2eNet, world: &RunManager, root: &Root, prefix: &[Value]) -> Result<Value> {
    let mut rm = world.clone();
    let start = rm.combat.as_ref().ok_or_else(failed)?.round;
    let mut drinks = 0;
    let mut next = None;
    for ply in 0..HORIZON {
        let cs = rm.combat.as_ref().ok_or_else(failed)?;
        let action = if let Some(label) = prefix.get(ply) {
            let mut candidates = legal_actions(cs)
                .into_iter()
                .filter(|a| root.label(cs, a).as_ref() == Some(label));
            let a = candidates.next().ok_or_else(failed)?;
            if candidates.next().is_some() {
                return Err(failed());
            }
            a
        } else {
            let a = policy(net, &rm)?;
            if ply == 0 && a != root.actions[root.greedy()] {
                return Err(failed());
            }
            a
        };
        let cs = rm.combat.as_mut().unwrap();
        drinks += usize::from(matches!(action, Action::DrinkPotion { .. }));
        // EndTurn and unknown transitions are legal only in this synthetic world.
        if matches!(
            apply(cs, action),
            StepResult::IllegalPlay | StepResult::InvalidTarget
        ) {
            return Err(failed());
        }
        if cs.is_over || cs.round > start {
            if ply + 1 < prefix.len() {
                return Err(failed());
            }
            if next.is_none() {
                next = Some(metrics(cs, drinks, ply + 1));
            }
            if cs.is_over || cs.round > start + 1 {
                return Ok(json!({"next":next,"second":metrics(cs,drinks,ply+1)}));
            }
        }
    }
    Err(Failure::new("scenario_cap", "32 actions reached"))
}

fn experiment(
    net: &E2eNet,
    obs: &Observation,
    root: &Root,
    b: &Line,
    c: Option<&Line>,
    index: usize,
) -> Result<Vec<Value>> {
    let base = engine::reconstruct(obs)?;
    let mut rows = Vec::new();
    for i in 0..WORLDS {
        let id = 700_500_000 + (index * WORLDS + i) as u64;
        let mut world = base.clone();
        let cs = world.combat.as_mut().ok_or_else(failed)?;
        blindfold::belief_root(cs, id);
        let eval = |prefix: &[Value]| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rollout(net, &world, root, prefix)
            }))
            .unwrap_or_else(|_| Err(Failure::new("scenario_panic", "Synthetic scenario aborted")))
            .unwrap_or_else(|e| json!({"error":e.code}))
        };
        let a = eval(&[]);
        let planned = eval(&b.confirmed);
        let screened = match c {
            None => a.clone(),
            Some(line) if line.confirmed == b.confirmed => planned.clone(),
            Some(line) => eval(&line.confirmed),
        };
        rows.push(json!({"world":id,"a":a,"b":planned,"c":screened}));
    }
    Ok(rows)
}

fn screen<'a>(lines: &'a [Line], base: &Line) -> Option<&'a Line> {
    let cfg = Profile::Conservative.settings();
    let mut best = None;
    for line in lines {
        if line.root_action_id != base.root_action_id
            && line.beats(base, cfg.prior)
            && admits(base, line, cfg)
            && best.is_none_or(|old| line.beats(old, cfg.prior))
        {
            best = Some(line);
        }
    }
    best
}

#[derive(Default, Serialize)]
struct Panel {
    examined: usize,
    accepted: usize,
    blocked: BTreeMap<&'static str, usize>,
    capped: usize,
    rows: Vec<Value>,
    changed: usize,
    same: usize,
    #[serde(skip)]
    used: BTreeSet<(i32, u16)>,
}

impl Panel {
    fn sample(&mut self, net: &E2eNet, obs: &Observation, floor: i32, hero: usize) -> Result<()> {
        let root = prepare(net, obs)?;
        self.accepted += 1;
        let key = (floor, root.fight.round);
        if self.used.contains(&key) {
            return Ok(());
        }
        let mut lines = Vec::new();
        let result = enumerate(
            &root,
            &Budget {
                cancelled: &AtomicBool::new(false),
                deadline: None,
            },
            Profile::Iteration1.settings(),
            |l| lines.push(l.clone()),
        )?;
        self.capped += usize::from(result.cap_hit);
        let best = &result.best;
        let different = best.root_action_id != root.greedy();
        let plays = best
            .confirmed
            .iter()
            .filter(|v| v["kind"] != "end_turn")
            .count();
        if plays == 0
            || (different && self.changed >= 4)
            || (!different && (plays < 2 || self.same >= 2))
        {
            return Ok(());
        }
        let base = std::iter::once(best)
            .chain(&result.alternatives)
            .find(|l| l.root_action_id == root.greedy())
            .ok_or_else(failed)?;
        let candidate = screen(&lines, base);
        let before = outcome(&root.fight);
        let incoming = paired::incoming(&root.fight);
        let recovered = candidate.is_some_and(|c| c.confirmed != best.confirmed);
        let worlds = experiment(net, obs, &root, best, candidate, hero * 6 + self.rows.len())?;
        self.rows.push(json!({"decision":self.examined,"floor":floor,"turn":root.fight.round,
            "changed":different,"incoming":incoming,"before":before,"candidate":candidate.is_some(),
            "alternative":recovered,"greedy_id":root.greedy(),"line":best,"screened":candidate,"worlds":worlds}));
        self.used.insert(key);
        if different {
            self.changed += 1;
        } else {
            self.same += 1;
        }
        Ok(())
    }
}

fn collect(net: &E2eNet, hero: CharacterId, index: usize, panel: &mut Panel) -> Result<()> {
    let seed = 8_613_500 + index as i64;
    let mut rm = env::new_run_for(seed, hero, 10);
    let mut driver = Driver::new(seed);
    let mut cache = TokCache::new();
    for _ in 0..5000 {
        if panel.examined == WINDOW || panel.rows.len() == 6 {
            return Ok(());
        }
        let (action, kind) = match driver.peek(&mut rm) {
            Next::Terminal(t) if matches!(t.outcome, "won" | "lost") => return Ok(()),
            Next::Terminal(_) => return Err(failed()),
            Next::Forced(f) => (f.action, f.kind),
            Next::Decision(d) => {
                let logits = if d.dtype == dt::COMBAT_TURN {
                    panel.examined += 1;
                    let result = advisor_experiment::allchar_frame(
                        &rm,
                        rm.combat.as_ref().ok_or_else(failed)?,
                    )
                    .and_then(|frame| native_current::sanitize(&frame))
                    .and_then(|obs| panel.sample(net, &obs, rm.run_state.game_floor(), index));
                    if let Err(e) = result {
                        *panel.blocked.entry(e.code).or_default() += 1;
                    }
                    let row = model::observed_combat_row(net, &d, &rm)?;
                    model::forward(net, &d, &row)?.0
                } else {
                    model::infer(net, &d, &rm, &mut cache)?.0
                };
                d.class_action(argmax(&logits)).map_err(|_| failed())?
            }
        };
        driver.apply(&mut rm, &action, kind).map_err(|_| failed())?;
    }
    Err(failed())
}

pub(crate) fn study(models: &mut LiveModels) -> Result<(Value, bool)> {
    use CharacterId::*;
    let _scope = Scope::enter(BUILD);
    let mut panels = Vec::new();
    let mut complete = true;
    for (i, hero) in [Ironclad, Silent, Defect, Regent, Necrobinder]
        .into_iter()
        .enumerate()
    {
        let mut panel = Panel::default();
        let error = collect(models.selected(hero)?, hero, i, &mut panel).err();
        complete &= error.is_none()
            && panel.rows.iter().all(|r| {
                r["worlds"].as_array().unwrap().iter().all(|w| {
                    ["a", "b", "c"]
                        .iter()
                        .all(|arm| w[arm].get("error").is_none())
                })
            });
        panels.push(
            json!({"hero":character_str(hero),"model":Checkpoint::for_character(hero).pin(),
            "error":error,"panel":panel}),
        );
    }
    Ok((
        json!({"schema_version":1,"offline":true,"synthetic":true,"ascension":10,
        "complete":complete,"panels":panels}),
        complete,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::tests::native_board;

    #[test]
    fn pre_pruning_screen_can_keep_an_admissible_runner_up() {
        let line = |id, value, belt| Line {
            root_action_id: id,
            policy_probability: Some(0.25),
            confirmed: vec![json!({"kind":"play"})],
            boundary: Stop::EndTurn,
            next_unresolved: None,
            after_prefix: Outcome {
                energy: 0,
                hp: 20,
                enemy_hp: 10,
                potions: belt,
                block: 4,
                upstream_value: value,
            },
        };
        let greedy = line(0, 0.2, 1);
        let options = [line(1, 0.8, 0), line(1, 0.3, 1), line(2, 0.24, 1)];
        assert!(screen(&options[..1], &greedy).is_none());
        let chosen = screen(&options, &greedy).unwrap();
        assert_eq!(chosen.after_prefix.upstream_value, 0.3);
        assert_eq!(chosen.after_prefix.potions, 1);
    }

    #[test]
    #[ignore = "original Ironclad checkpoint"]
    fn scenarios_model_smoke_common_worlds_never_read_original_futures() {
        let _scope = Scope::enter(BUILD);
        let net = model::load(&model::default_weights()).unwrap();
        let mut b = native_board();
        let paired = |frame: &Value| {
            let obs = native_current::sanitize(frame).unwrap();
            let root = prepare(&net, &obs).unwrap();
            let mut world = engine::reconstruct(&obs).unwrap();
            blindfold::belief_root(world.combat.as_mut().unwrap(), 700_500_001);
            let before = world.combat.clone();
            let a = rollout(&net, &world, &root, &[]).unwrap();
            assert_eq!(before, world.combat);
            let start = root
                .label(&root.fight, &root.actions[root.greedy()])
                .unwrap();
            let b = rollout(&net, &world, &root, &[start]).unwrap();
            assert_eq!(a, b);
            assert_eq!(before, world.combat);
            assert!(a["next"]["steps"].as_u64().unwrap() <= a["second"]["steps"].as_u64().unwrap());
            a
        };
        let reference = paired(&b);
        b["rng"] = json!({"run_seed":271828,"counters":{"monster_ai":39}});
        b["draw_pile"]["cards"].as_array_mut().unwrap().reverse();
        b["enemies"][0]["ai"] = json!({"forced_next":"SECRET"});
        b["cached_combat"] = json!({"future_intent":"SECRET"});
        assert_eq!(reference, paired(&b));
    }
}
