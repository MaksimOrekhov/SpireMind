//! Display-only lane. One running job, one replaceable slot, no model or game commands.
use super::super::{Job, Live, hud};
use super::*;
use std::sync::Arc;

const LIMIT: Duration = Duration::from_millis(150);
pub(in crate::live) struct Input(Vec<(usize, f64, Value)>);

pub(in crate::live) fn preview_input(result: &Value) -> Option<Input> {
    if result["status"] == "forced"
        && result["context"] == "combat"
        && result["forced_action_id"] == 0
        && result["legal_actions"].as_array()?.len() == 1
    {
        return Some(Input(vec![(0, 1., result["legal_actions"][0].clone())]));
    }
    if result["status"] != "ok" || result["context"] != "combat" {
        return None;
    }
    let actions = result["legal_actions"].as_array()?;
    let ranked = result["recommendations"]
        .as_array()?
        .iter()
        .map(|p| {
            let id = usize::try_from(p["representative_action_id"].as_u64()?).ok()?;
            let prob = p["policy_probability"].as_f64()?;
            let proof = actions.get(id)?;
            (proof["action_id"] == id && (0.0..=1.0).contains(&prob))
                .then(|| (id, prob, proof.clone()))
        })
        .collect::<Option<Vec<_>>>()?;
    (!ranked.is_empty()).then_some(Input(ranked))
}

#[derive(Default)]
pub(in crate::live) struct TurnSlot {
    pub(in crate::live) sent: bool,
    cancel: Arc<AtomicBool>,
    work: Option<(Job, Input)>,
    frame: Option<(Instant, Value)>,
}
impl Drop for TurnSlot {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
impl TurnSlot {
    pub(in crate::live) fn enqueue(&mut self, job: Job, input: Input) {
        self.work = Some((job, input));
    }
    fn ready(&self) -> bool {
        self.sent && self.work.is_some()
    }
    pub(in crate::live) fn take_frame(&mut self) -> Option<Value> {
        let (deadline, value) = self.frame.take()?;
        (self.sent && Instant::now() < deadline).then_some(value)
    }
}

pub(in crate::live) fn display_worker(live: &Live, plan: bool, find: bool) {
    let wake = live.plan_wake.as_ref().unwrap();
    loop {
        let ((job, input), token) = {
            let l = live.latest.lock().unwrap();
            let mut l = wake
                .wait_while(l, |l| !l.turn.as_ref().is_some_and(TurnSlot::ready))
                .unwrap();
            let slot = l.turn.as_mut().unwrap();
            (slot.work.take().unwrap(), slot.cancel.clone())
        };
        let deadline = Instant::now() + LIMIT;
        let budget = Budget {
            cancelled: &token,
            deadline: Some(deadline),
        };
        let mut report = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            preview(&job.observation, input, &budget, plan, find, &mut report)
        }));
        let failed = !matches!(result, Ok(Ok(_)));
        let mut queued = false;
        if let Ok(Ok(Some(plan))) = result {
            let mut l = live.latest.lock().unwrap();
            if l.display
                && l.confirmed
                && l.valid(job.position, Instant::now(), live.ttl)
                && budget.check().is_ok()
                && let Some(slot) = l.turn.as_mut()
                && Arc::ptr_eq(&slot.cancel, &token)
            {
                let mut frame = hud::frame(job.position, "plan");
                frame["context"] = json!("combat");
                frame["plan"] = plan;
                slot.frame = Some((deadline, frame));
                queued = true;
            }
        }
        // Never hold the lease lock while emitting diagnostics.
        if find && live.trace_lethal {
            live.terminal
                .emit(&json!({"schema_version":1,"status":"lethal_search",
                "position":job.position,"report":report,
                "cancelled":token.load(std::sync::atomic::Ordering::Acquire),
                "queued":queued,"failed":failed}));
        }
    }
}

fn preview(
    obs: &Observation,
    input: Input,
    budget: &Budget,
    plan: bool,
    find: bool,
    report: &mut Option<lethal::Report>,
) -> Result<Option<Value>> {
    budget.check()?;
    let _scope = Scope::enter(BUILD);
    if obs.context != contract::Context::Combat
        || obs.board["native_current"] != native_current::VERSION
    {
        return Err(invalid());
    }
    let mut rm = engine::reconstruct(obs)?;
    let (rows, details) = engine::checked_actions(obs, &rm)?;
    let mut priors = Vec::new();
    for (idx, p, proof) in input.0 {
        if details.get(idx) != Some(&proof) {
            return Err(invalid());
        }
        priors.push((idx, p));
    }
    let mut fight = rm.combat.take().ok_or_else(invalid)?;
    blindfold::belief_root(&mut fight, 0);
    if sts2_wire::emit::legal_actions(&fight) != rows {
        return Err(invalid());
    }
    let actions = legal_actions(&fight).into_vec();
    let root = Root {
        fight,
        actions,
        details,
        priors,
    };
    if find {
        let search = report.insert(lethal::live(&root, obs, budget));
        if let Some(proof) = &search.plan {
            return Ok(Some(proof.clone()));
        }
    }
    if !plan || root.actions.len() == 1 {
        return Ok(None);
    }
    let mut root = root;
    root.priors.truncate(3);
    // Informational only: a verified win or a line beginning with Instinct.
    // No conservative override, no transfer of the plan to the baseline.
    let s = search(&root, budget, Profile::Iteration1.settings())?;
    let line = if s.best.boundary == Stop::Victory || s.best.root_action_id == root.greedy() {
        &s.best
    } else {
        s.alternatives
            .iter()
            .find(|l| l.root_action_id == root.greedy())
            .ok_or_else(invalid)?
    };
    if find && line.boundary == Stop::Victory {
        return Ok(None);
    }
    replay_display(&root, line, budget)
}

fn replay_display(root: &Root, line: &Line, budget: &Budget) -> Result<Option<Value>> {
    let mut cs = root.fight.clone();
    let mut steps = Vec::new();
    let mut drinks = 0;
    let mut ended = false;
    for label in &line.confirmed {
        budget.check()?;
        if cs.is_over || ended {
            return Err(invalid());
        }
        let mut actions = legal_actions(&cs)
            .into_iter()
            .filter(|a| root.label(&cs, a).as_ref() == Some(label));
        let a = actions.next().ok_or_else(invalid)?;
        if actions.next().is_some() {
            return Err(invalid());
        }
        match advance(&cs, &a)? {
            Ok(after) => cs = after,
            Err(Stop::EndTurn) => {
                ended = true;
                continue;
            }
            Err(_) => return Err(invalid()),
        }
        drinks += usize::from(matches!(a, Action::DrinkPotion { .. }));
        steps.push(hud::suggestion(label, &Value::Null).ok_or_else(invalid)?);
    }
    budget.check()?;
    let won = cs.is_over && cs.player_won;
    if (cs.is_over && !won)
        || won != (line.boundary == Stop::Victory)
        || ended != (line.boundary == Stop::EndTurn)
        || json!(outcome(&cs)) != json!(line.after_prefix)
    {
        return Err(invalid());
    }
    if steps.is_empty() || (!won && steps.len() < 2) {
        return Ok(None);
    }
    let spent = cs
        .combat_log
        .energy_spent_this_turn
        .checked_sub(root.fight.combat_log.energy_spent_this_turn)
        .filter(|n| *n >= 0)
        .ok_or_else(invalid)?;
    Ok(Some(
        json!({"version":1,"steps":steps,"boundary":line.boundary,
        "energy_spent":spent,"energy_left":cs.player.energy,"potions_used":drinks,
        "hp":cs.player.current_hp,"block":cs.player.block,"enemy_hp":outcome(&cs).enemy_hp}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::{Latest, session::Position, tests::native_board};
    use clap::Parser;

    #[test]
    fn disabled_by_default_and_requires_native() {
        let args = ["spire", "live", "--release-info", "file"];
        let cli = crate::Cli::try_parse_from(args).unwrap();
        assert!(matches!(
            cli.command,
            crate::Mode::Live {
                hud_plan: false,
                hud_lethal: false,
                ..
            }
        ));
        assert!(crate::Cli::try_parse_from(args.into_iter().chain(["--hud-plan"])).is_err());
        assert!(crate::Cli::try_parse_from(args.into_iter().chain(["--hud-lethal"])).is_err());
        assert!(
            crate::Cli::try_parse_from(
                args.into_iter().chain(["--native-current", "--hud-lethal"])
            )
            .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from(args.into_iter().chain(["--native-current", "--hud-plan"]))
                .is_ok()
        );
        assert!(preview_input(&json!({"context":"combat","status":"blocked"})).is_none());
    }

    #[test]
    fn cannot_overtake_baseline_and_discard_on_replacement_or_expiry() {
        let p = Position {
            session: 1,
            state_id: 11,
            request_id: 4,
        };
        let now = Instant::now();
        let mut l = Latest::default();
        l.new_position(p, now);
        let slot = l.turn.insert(TurnSlot::default());
        let cancel = slot.cancel.clone();
        slot.enqueue(
            Job {
                observation: native_current::sanitize(&native_board()).unwrap(),
                position: p,
                received: now,
            },
            Input(vec![]),
        );
        assert!(!slot.ready());
        slot.sent = true;
        assert!(slot.ready());
        slot.frame = Some((now, json!({})));
        assert!(slot.take_frame().is_none());
        l.new_position(Position { session: 2, ..p }, now);
        assert!(cancel.load(Ordering::Acquire));
        assert!(l.turn.is_none());
    }

    #[test]
    fn only_replayed_steps_may_claim_victory() {
        let _scope = Scope::enter(BUILD);
        let mut b = native_board();
        b["enemies"][0]["hp"] = json!(5);
        b["enemies"][1]["hp"] = json!(5);
        let obs = native_current::sanitize(&b).unwrap();
        let mut rm = engine::reconstruct(&obs).unwrap();
        let (_, details) = engine::checked_actions(&obs, &rm).unwrap();
        let mut fight = rm.combat.take().unwrap();
        blindfold::belief_root(&mut fight, 0);
        let actions = legal_actions(&fight).into_vec();
        let id = actions
            .iter()
            .position(|a| {
                matches!(
                    a,
                    Action::PlayCard {
                        hand_index: 0,
                        target: Some(0)
                    }
                )
            })
            .unwrap();
        let root = Root {
            fight,
            actions,
            details,
            priors: vec![(id, 1.)],
        };
        let budget = Budget {
            cancelled: &AtomicBool::new(false),
            deadline: None,
        };
        let mut line = search(&root, &budget, Profile::Iteration1.settings())
            .unwrap()
            .best;
        let plan = replay_display(&root, &line, &budget).unwrap().unwrap();
        assert_eq!(plan["boundary"], "victory");
        assert_eq!(plan["energy_spent"], 1);
        assert_eq!(plan["steps"][0]["instance_id"], 100);
        assert_eq!(plan["steps"][1]["instance_id"], 101);
        assert_eq!(plan["steps"][1]["combat_id"], 93);
        assert_eq!(plan["steps"][1]["hand_index"], 1);
        line.confirmed[1]["target"]["combat_id"] = json!(91);
        assert!(replay_display(&root, &line, &budget).is_err());
        line.confirmed.pop();
        assert!(replay_display(&root, &line, &budget).is_err());
        line.boundary = Stop::Unknown;
        line.after_prefix = outcome(&advance(&root.fight, &root.actions[id]).unwrap().unwrap());
        assert!(replay_display(&root, &line, &budget).unwrap().is_none());
    }

    #[test]
    #[ignore = "requires original Ironclad weights"]
    fn preview_model_smoke_does_not_change_advice() {
        let net = model::load(&model::default_weights()).unwrap();
        let mut b = native_board();
        b["enemies"][0]["hp"] = json!(6);
        b["enemies"][1]["hp"] = json!(6);
        let obs = native_current::sanitize(&b).unwrap();
        let mut result = engine::advise(&net, &obs).unwrap();
        result["context"] = json!("combat");
        let p = Position {
            session: 1,
            state_id: 11,
            request_id: 4,
        };
        let before = hud::result(p, &result).unwrap();
        let budget = Budget {
            cancelled: &AtomicBool::new(false),
            deadline: None,
        };
        let plan = preview(
            &obs,
            preview_input(&result).unwrap(),
            &budget,
            true,
            false,
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(plan["boundary"], "victory");
        assert!(plan["steps"][0].get("policy_probability").is_none());
        assert_eq!(before, hud::result(p, &result).unwrap());
        let mut stale = preview_input(&result).unwrap();
        stale.0[0].2["action"]["card"]["instance_id"] = json!(709);
        assert!(preview(&obs, stale, &budget, true, true, &mut None).is_err());
        for normal in [true, false] {
            let mut trace = None;
            let win = preview(
                &obs,
                preview_input(&result).unwrap(),
                &budget,
                normal,
                true,
                &mut trace,
            )
            .unwrap()
            .unwrap();
            assert_eq!(trace.unwrap().plan.as_ref(), Some(&win));
            assert_eq!(win["lethal"], true);
            assert_eq!(win["boundary"], "victory");
            assert_eq!(before, hud::result(p, &result).unwrap());
        }
    }
}
