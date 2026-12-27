//! The simulator seed and original run stay on this side of the observation boundary.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use sts2_core::{CharacterId, run_manager::Phase};
use sts2_e2e::{
    contracts::dt,
    env::{self, ApplyKind, Decision, Driver, Next},
    net::argmax,
    tokens::TokCache,
};

#[derive(Default, Serialize)]
struct Stats {
    decisions: usize,
    blocked: BTreeMap<&'static str, usize>,
    reasons: BTreeMap<&'static str, usize>,
    calls: usize,
    uncertain: usize,
    drinks: usize,
    lost: i64,
    gains: i64,
    battles: usize,
    turns: usize,
    changes: Vec<Value>,
    latency_us: Vec<u64>,
    #[serde(skip)]
    spent: bool,
}
fn sim(e: impl ToString) -> Failure {
    Failure::new("evaluator", e.to_string())
}
struct Experiment<'a> {
    net: &'a E2eNet,
    args: &'a Args,
    arm: Arm,
}
impl Experiment<'_> {
    // Attribution only: this branch runs after the pick has been frozen.
    // Play the two first actions from identical states, then follow A to
    // combat termination. Never feed either result back into the selector.
    fn finish(&self, rm: &RunManager, driver: &Driver, first: (Value, ApplyKind)) -> Result<Value> {
        let baseline = Experiment {
            net: self.net,
            args: self.args,
            arm: Arm::A,
        };
        let action = Next::Forced(env::Forced {
            action: first.0,
            kind: first.1,
        });
        let r = baseline.play(rm.clone(), driver.clone(), Some(action), &mut vec![])?;
        if !matches!(r["outcome"].as_str(), Some("won" | "lost")) || !r["round"].is_number() {
            return Err(sim("missing fight result"));
        }
        Ok(
            json!({"outcome":r["outcome"],"hp":r["hp"],"drinks":r["stats"]["drinks"],"round":r["round"],
            "end_turns":r["stats"]["turns"],"blocked":r["stats"]["blocked"]}),
        )
    }
    fn choose(
        &self,
        rm: &RunManager,
        d: &Decision,
        s: &mut Stats,
        audit: Option<&Driver>,
    ) -> Result<(Value, ApplyKind)> {
        let at = Instant::now();
        s.decisions += 1;
        let (root, map, obs) = match paired::mapped_position(self.net, rm, d) {
            Ok(m) => m,
            Err(e) => {
                *s.blocked.entry(e.code).or_default() += 1;
                // Same masked continuation as SM-05 in every arm. Never send
                // the source simulator to the search, even on reconstruction failure.
                let row = model::observed_combat_row(self.net, d, rm)?;
                let (logits, _) = model::forward(self.net, d, &row)?;
                return d.class_action(argmax(&logits)).map_err(sim);
            }
        };
        let greedy = root.greedy();
        let budget = Budget {
            cancelled: &AtomicBool::new(false),
            deadline: None,
        };
        let prev = s.spent;
        let p = guarded(
            self.net,
            &obs,
            &root,
            self.arm,
            self.args,
            &mut s.spent,
            &budget,
        )
        .unwrap_or_else(|e| pick(greedy, e.code, Value::Null));
        s.calls += usize::from(!prev && s.spent);
        s.latency_us.push(at.elapsed().as_micros() as u64);
        *s.reasons.entry(p.reason).or_default() += 1;
        let prob = root.priors.first().map_or(1., |p| p.1);
        s.uncertain += usize::from(prob < 0.7);
        if p.id != greedy {
            let paired = audit.map(|driver| {
                let finish = |i: usize| {
                    d.member_action(map[i])
                        .map_err(sim)
                        .and_then(|a| self.finish(rm, driver, a))
                        .unwrap_or_else(|e| json!({"error":e}))
                };
                json!({"a":finish(greedy),"alt":finish(p.id)})
            });
            s.changes.push(
                json!({"floor":rm.run_state.game_floor(),"turn":root.fight.round,
            "paired":paired,"step":s.decisions,"policy":prob,"reason":p.reason,"first":root.details[greedy],
            "instead":root.details[p.id],"evidence":p.evidence}),
            );
        }
        d.member_action(map[p.id]).map_err(sim)
    }

    fn play(
        &self,
        mut rm: RunManager,
        mut driver: Driver,
        mut first: Option<Next>,
        samples: &mut Vec<Value>,
    ) -> Result<Value> {
        let single = first.is_some();
        let mut counters = Stats::default();
        let mut cache = TokCache::new();
        let mut tiers = BTreeSet::new();
        let mut fighting = false;
        let mut round = 0;
        for _ in 0..5000 {
            let next = first.take().unwrap_or_else(|| driver.peek(&mut rm));
            if self.args.only.is_none()
                && !single
                && self.arm == Arm::A
                && matches!(&next,Next::Decision(d) if d.dtype==dt::COMBAT_TURN)
            {
                let tier = rm
                    .run_state
                    .current_room
                    .map_or_else(|| "unknown".into(), |r| format!("{:?}", r.room_type));
                if tiers.insert(tier.clone()) {
                    let mut results = vec![];
                    for arm in ARMS {
                        let mut cfg = self.args.clone();
                        if arm == Arm::C {
                            cfg.horizon = 1
                        }
                        let paired = Experiment {
                            arm,
                            net: self.net,
                            args: &cfg,
                        };
                        results.push(
                            paired
                                .play(rm.clone(), driver.clone(), Some(next.clone()), &mut vec![])
                                .unwrap_or_else(|e| json!({"arm":arm,"error":e})),
                        );
                    }
                    samples.push(json!({"floor":rm.run_state.game_floor(),"tier":tier,"start_hp":env::hp_now(&rm),"results":results}));
                }
            }
            let (action, kind) = match next {
                Next::Terminal(t) => {
                    return Ok(
                        json!({"arm":self.arm,"outcome":t.outcome,"error":t.error,"floor":t.floor,"hp":env::hp_now(&rm),"stats":counters}),
                    );
                }
                Next::Forced(f) => (f.action, f.kind),
                Next::Decision(d) if d.dtype == dt::COMBAT_TURN => self.choose(
                    &rm,
                    &d,
                    &mut counters,
                    (!single && self.args.only.is_none()).then_some(&driver),
                )?,
                Next::Decision(d) => {
                    let (logits, _) = model::infer(self.net, &d, &rm, &mut cache)?;
                    d.class_action(argmax(&logits)).map_err(sim)?
                }
            };
            let before = env::hp_now(&rm);
            if kind == ApplyKind::Combat {
                if !fighting {
                    counters.battles += 1;
                    fighting = true;
                }
                counters.drinks += usize::from(action["action"] == "drink_potion");
                counters.turns += usize::from(action["action"] == "end_turn");
                if let Some(cs) = &rm.combat {
                    round = cs.round
                }
            }
            driver.apply(&mut rm, &action, kind).map_err(sim)?;
            if kind == ApplyKind::Combat {
                let diff = env::hp_now(&rm) - before;
                counters.lost += (-diff).max(0);
                counters.gains += diff.max(0);
                if rm.is_over() || rm.phase() != Phase::Combat {
                    if single {
                        let won = !rm.is_over() || rm.run_state.player_won;
                        return Ok(
                            json!({"arm":self.arm,"outcome":if won{"won"}else{"lost"},"round":round,"hp":env::hp_now(&rm),"stats":counters}),
                        );
                    }
                    fighting = false;
                    counters.spent = false;
                }
            }
        }
        Err(sim("5000-step guard"))
    }
}
pub(super) fn compare(net: &E2eNet, hero: CharacterId, args: &Args) -> Result<(Value, bool)> {
    let mut samples = vec![];
    let mut runs = vec![];
    for arm in ARMS {
        if args.only.is_some_and(|x| x != arm) {
            continue;
        }
        let mut cfg = args.clone();
        if arm == Arm::C {
            cfg.horizon = 1
        }
        let exp = Experiment {
            net,
            arm,
            args: &cfg,
        };
        let at = Instant::now();
        let mut row = exp
            .play(
                env::new_run_for(args.seed, hero, args.ascension),
                Driver::new(args.seed),
                None,
                &mut samples,
            )
            .unwrap_or_else(|e| json!({"arm":arm,"error":e}));
        row["elapsed_s"] = json!(at.elapsed().as_secs_f64());
        runs.push(row);
    }
    let complete = runs
        .iter()
        .chain(
            samples
                .iter()
                .flat_map(|x| x["results"].as_array().unwrap()),
        )
        .all(|r| matches!(r["outcome"].as_str(), Some("won" | "lost")));
    Ok((
        json!({"offline":true,"model":Checkpoint::for_character(hero).pin(),"probe":net.has_probe(),"config":args,"complete":complete,"fights":samples,"runs":runs}),
        complete,
    ))
}
