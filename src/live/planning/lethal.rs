//! Bounded proof search. Ordering and pruning can lose solutions, never certify one.
use super::super::hud;
use super::*;
use std::collections::HashMap;
use sts2_core::card_by_uid;

pub(super) const LIVE_MS: u64 = 50;
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
enum Method {
    Tree,
    Beam,
    Memo,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Cost {
    uses_potion: bool,
    loss: i32,
    drinks: usize,
    energy: i32,
    stars: i32,
    length: usize,
}
impl Cost {
    fn next(mut self, b: &CombatState, a: &Action, c: &CombatState) -> Self {
        self.drinks += usize::from(matches!(a, Action::DrinkPotion { .. }));
        self.uses_potion = self.drinks != 0;
        self.loss += (b.player.current_hp - c.player.current_hp).max(0);
        self.energy +=
            (c.combat_log.energy_spent_this_turn - b.combat_log.energy_spent_this_turn).max(0);
        self.stars += (i32::from(b.player.stars) - i32::from(c.player.stars)).max(0);
        self.length += 1;
        self
    }
}

fn won(c: &CombatState) -> bool {
    c.is_over
        && c.player_won
        && c.player.current_hp > 0
        && !c.enemy_uids.is_empty()
        && c.enemy_uids.iter().all(|u| {
            creature_by_id(&c.creatures, u.0)
                .is_some_and(|e| e.current_hp <= 0 && e.scored_hp(c.ascension).0 <= 0)
        })
        && sts2_wire::emit::pending_choice(c).is_none()
}

// Dynamic indices are resolved to the original hand even for a card that
// becomes affordable only after an energy gain.
fn step(root: &Root, obs: &Observation, c: &CombatState, a: &Action) -> Option<Value> {
    if let Some(label) = root.label(c, a) {
        return hud::suggestion(&label, &Value::Null);
    }
    let Action::PlayCard { hand_index, target } = *a else {
        return None;
    };
    if c.enemy_uids != root.fight.enemy_uids {
        return None;
    }
    let uid = *c.player.hand.get(hand_index as usize)?;
    let i = root.fight.player.hand.iter().position(|u| *u == uid)?;
    let old = card_by_uid(&root.fight.cards, uid)?;
    let new = card_by_uid(&c.cards, uid)?;
    if old.card_id != new.card_id || old.upgrade_level() != new.upgrade_level() {
        return None;
    }
    let card = &obs.board["hand"][i];
    let mut v = json!({"display_kind":"card","hand_index":i,"instance_id":card["instance_id"].as_u64()?,"card_id":card["id"].as_str()?});
    if let Some(t) = target {
        v["enemy_index"] = json!(t);
        v["combat_id"] = json!(obs.board["enemies"][t as usize]["combat_id"].as_u64()?);
    }
    Some(v)
}

pub(super) fn transition(c: &CombatState, a: &Action) -> Option<CombatState> {
    if c.is_over
        || c.player.current_hp <= 0
        || !matches!(a, Action::PlayCard { .. } | Action::DrinkPotion { .. })
    {
        return None;
    }
    let after = advance(c, a).ok()?.ok()?;
    (after.player.current_hp > 0
        && after.run_rng == c.run_rng
        && after.cards.len() == c.cards.len())
    .then_some(after)
}

fn replay(
    root: &Root,
    obs: &Observation,
    path: &[Action],
    cost: Cost,
    end: &CombatState,
) -> Option<Value> {
    let mut c = root.fight.clone();
    blindfold::blindfold_root(&mut c, 713);
    let mut steps = Vec::new();
    let mut check = Cost::default();
    for a in path {
        let label = step(root, obs, &c, a)?;
        if legal_actions(&c)
            .iter()
            .filter(|x| step(root, obs, &c, x).as_ref() == Some(&label))
            .count()
            != 1
        {
            return None;
        }
        steps.push(label);
        let after = transition(&c, a)?;
        check = check.next(&c, a, &after);
        c = after;
    }
    if check != cost || !won(&c) || json!(outcome(&c)) != json!(outcome(end)) {
        return None;
    }
    Some(
        json!({"version":1,"lethal":true,"steps":steps,"boundary":"victory","hp_loss":cost.loss,
 "energy_spent":cost.energy,"energy_left":c.player.energy,"potions_used":cost.drinks,
 "hp":c.player.current_hp,"block":c.player.block,"enemy_hp":0}),
    )
}

struct Node {
    c: CombatState,
    path: Vec<Action>,
    cost: Cost,
}
#[derive(Default, Serialize)]
pub(super) struct Report {
    pub(super) plan: Option<Value>,
    roots: usize,
    nodes: usize,
    pruned: usize,
    timeout: bool,
    elapsed_ms: f64,
}

fn solve(root: &Root, obs: &Observation, method: Method, budget: &Budget) -> Report {
    let start = Instant::now();
    let mut report = Report::default();
    let mut seen = HashMap::new();
    let mut best = None;
    let mut stack = vec![Node {
        c: root.fight.clone(),
        path: vec![],
        cost: Cost::default(),
    }];
    let mut beam = Vec::new();
    'search: while let Some(node) = stack.pop() {
        let first = node.path.is_empty();
        let mut actions = legal_actions(&node.c).into_vec();
        if first {
            actions.sort_by_key(|a| {
                root.priors
                    .iter()
                    .position(|(id, _)| root.actions.get(*id) == Some(a))
                    .unwrap_or(usize::MAX)
            });
        }
        let mut children = Vec::new();
        for a in actions {
            // Even if preempted by the OS, finish the root scan. Cancellation
            // always wins. The time limit only cuts off deeper branches.
            if budget.cancelled.load(Ordering::Acquire) || (!first && budget.check().is_err()) {
                report.timeout = !budget.cancelled.load(Ordering::Acquire);
                break 'search;
            }
            report.roots += usize::from(first);
            report.nodes += 1;
            let Some(c) = transition(&node.c, &a) else {
                continue;
            };
            let cost = node.cost.next(&node.c, &a, &c);
            if method != Method::Tree && best.is_some_and(|b| cost >= b) {
                continue;
            }
            let mut path = node.path.clone();
            path.push(a);
            if c.is_over {
                if won(&c)
                    && best.is_none_or(|b| cost < b)
                    && let Some(plan) = replay(root, obs, &path, cost, &c)
                {
                    report.plan = Some(plan);
                    best = Some(cost);
                }
                continue;
            }
            if path.len() == DEPTH {
                continue;
            }
            if method == Method::Memo {
                let key = (sts2_core::tt_hash_v2(&c), path.len());
                if seen.get(&key).is_some_and(|old| *old <= cost) {
                    report.pruned += 1;
                    continue;
                }
                seen.insert(key, cost);
            }
            let child = Node { c, path, cost };
            if method == Method::Beam {
                beam.push((sts2_core::evaluate_in_progress(&child.c), child));
                if beam.len() > 16 {
                    beam.sort_by(|a, b| b.0.total_cmp(&a.0));
                    beam.truncate(16);
                }
            } else {
                children.push(child)
            }
        }
        stack.extend(children.into_iter().rev());
        if stack.is_empty() && method == Method::Beam {
            beam.sort_by(|a, b| a.0.total_cmp(&b.0));
            stack.extend(beam.drain(..).map(|(_, n)| n));
        }
    }
    report.elapsed_ms = start.elapsed().as_secs_f64() * 1000.;
    report
}

pub(super) fn live(root: &Root, obs: &Observation, budget: &Budget) -> Report {
    solve(
        root,
        obs,
        Method::Memo,
        &Budget {
            cancelled: budget.cancelled,
            deadline: Some(Instant::now() + Duration::from_millis(LIVE_MS)),
        },
    )
}

#[derive(clap::Args)]
pub(crate) struct Args {
    #[arg(long, value_enum, value_delimiter = ',', default_value = "memo")]
    method: Vec<Method>,
    #[arg(long,default_value_t=LIVE_MS,value_parser=clap::value_parser!(u64).range(1..=5000))]
    budget_ms: u64,
    #[arg(long)]
    sweep: bool,
    #[arg(long, default_value_t = 0)]
    panel: usize,
    #[arg(long, default_value_t = 8613500)]
    seed: i64,
    captures: Vec<std::path::PathBuf>,
}

fn baseline(net: &E2eNet, root: &Root, obs: &Observation) -> Option<bool> {
    let mut rm = engine::reconstruct(obs).ok()?;
    rm.combat = Some(root.fight.clone());
    for i in 0..DEPTH {
        let c = rm.combat.as_ref()?;
        let a = if i == 0 {
            root.actions.get(root.greedy())?.clone()
        } else {
            scenarios::policy(net, &rm).ok()?
        };
        if a == Action::EndTurn {
            return Some(false);
        }
        let next = transition(c, &a)?;
        if next.is_over {
            return Some(won(&next));
        }
        rm.combat = Some(next);
    }
    None
}

// Independent, offline-only wire audit. Decode physical positions, never the
// search path. For generated panels use the simulator before live projection.
fn audit(source: &CombatState, obs: &Observation, plan: &Value) -> Option<bool> {
    use sts2_advisor::board_targets::BoardTargets;
    let targets = BoardTargets::of(source);
    let mut c = source.clone();
    blindfold::blindfold_root(&mut c, 382);
    for item in plan["steps"].as_array()? {
        let target = match item["enemy_index"].as_i64() {
            Some(i) => {
                if obs.board["enemies"][usize::try_from(i).ok()?]["combat_id"] != item["combat_id"]
                {
                    return None;
                }
                Some(u8::try_from(targets.to_engine(i)?).ok()?)
            }
            None => None,
        };
        let a = match item["display_kind"].as_str()? {
            "card" => {
                let i = usize::try_from(item["hand_index"].as_u64()?).ok()?;
                let card = &obs.board["hand"][i];
                if card["instance_id"] != item["instance_id"] || card["id"] != item["card_id"] {
                    return None;
                }
                let uid = source.player.hand.get(i)?;
                let hand_index = c
                    .player
                    .hand
                    .iter()
                    .position(|u| u == uid)?
                    .try_into()
                    .ok()?;
                Action::PlayCard { hand_index, target }
            }
            "potion" => {
                let slot = item["slot"].as_u64()?;
                let potion_slot = c
                    .player
                    .potion_slot_indices
                    .iter()
                    .position(|s| *s as u64 == slot)?
                    .try_into()
                    .ok()?;
                Action::DrinkPotion {
                    potion_slot,
                    target,
                }
            }
            _ => return None,
        };
        if c.is_over || !legal_actions(&c).contains(&a) {
            return None;
        }
        let before = c.clone();
        if !matches!(
            apply(&mut c, a),
            StepResult::Advanced | StepResult::CombatWon
        ) || c.round != before.round
            || c.player.draw != before.player.draw
            || c.cards_drawn != before.cards_drawn
            || c.run_rng != before.run_rng
            || c.rng.counter() != before.rng.counter()
            || c.player.current_hp <= 0
        {
            return None;
        }
    }
    Some(
        c.is_over
            && c.player_won
            && plan["hp"] == c.player.current_hp
            && sts2_wire::emit::pending_choice(&c).is_none(),
    )
}

fn evaluate(
    net: &E2eNet,
    root: &Root,
    obs: &Observation,
    args: &Args,
    source: &CombatState,
) -> Value {
    let mut reports = vec![];
    let budgets = if args.sweep {
        vec![25, 50, 100, 250, 500]
    } else {
        vec![args.budget_ms]
    };
    for method in &args.method {
        for ms in &budgets {
            let r = solve(
                root,
                obs,
                *method,
                &Budget {
                    cancelled: &AtomicBool::new(false),
                    deadline: Some(Instant::now() + Duration::from_millis(*ms)),
                },
            );
            let verified = r
                .plan
                .as_ref()
                .map(|plan| audit(source, obs, plan) == Some(true));
            reports.push(json!({"method":method,"budget":ms,"report":r,"verified":verified}));
        }
    }
    let greedy = if reports.iter().any(|r| !r["report"]["plan"].is_null()) {
        baseline(net, root, obs)
    } else {
        None
    };
    json!({"actions":root.actions.len(),"greedy_win":greedy,"results":reports})
}

fn sample(models: &mut LiveModels, args: &Args, path: &Path) -> Result<Value> {
    let obs = native_current::sanitize(&read_capture(path)?)?;
    let net = models.selected(model::observed_character(&obs.board["run_state"])?)?;
    let start = Instant::now();
    let root = prepare(net, &obs)?;
    let elapsed = start.elapsed().as_secs_f64() * 1000.;
    let mut v = evaluate(net, &root, &obs, args, &root.fight);
    v["prepare_ms"] = json!(elapsed);
    Ok(v)
}

pub(crate) fn study(models: &mut LiveModels, args: Args) -> Result<(Value, bool)> {
    use sts2_core::CharacterId::*;
    use sts2_e2e::{
        contracts::dt,
        env::{self, Driver, Next},
        net::argmax,
        tokens::TokCache,
    };
    let _scope = Scope::enter(BUILD);
    let mut rows = vec![];
    for path in &args.captures {
        rows.push(sample(models, &args, path).unwrap_or_else(|e| json!({"blocked":e.code})));
    }
    if args.panel > 0 {
        for (index, hero) in [Ironclad, Silent, Defect, Regent, Necrobinder]
            .into_iter()
            .enumerate()
        {
            let net = models.selected(hero)?;
            let seed = args.seed + index as i64;
            let mut rm = env::new_run_for(seed, hero, 10);
            let mut driver = Driver::new(seed);
            let mut cache = TokCache::new();
            let mut n = 0;
            for _ in 0..5000 {
                if n >= args.panel {
                    break;
                }
                let (action, kind) = match driver.peek(&mut rm) {
                    Next::Terminal(_) => break,
                    Next::Forced(f) => (f.action, f.kind),
                    Next::Decision(d) => {
                        let logits = if d.dtype == dt::COMBAT_TURN {
                            let mut v = match paired::mapped_position(net, &rm, &d) {
                                Ok((root, _, obs)) => evaluate(
                                    net,
                                    &root,
                                    &obs,
                                    &args,
                                    rm.combat.as_ref().ok_or_else(invalid)?,
                                ),
                                Err(e) => json!({"blocked":e.code}),
                            };
                            v["hero"] = json!(format!("{hero:?}"));
                            v["seed"] = json!(seed);
                            rows.push(v);
                            n += 1;
                            let row = model::observed_combat_row(net, &d, &rm)?;
                            model::forward(net, &d, &row)?.0
                        } else {
                            model::infer(net, &d, &rm, &mut cache)?.0
                        };
                        d.class_action(argmax(&logits)).map_err(|_| invalid())?
                    }
                };
                driver
                    .apply(&mut rm, &action, kind)
                    .map_err(|_| invalid())?;
            }
        }
    }
    if rows.is_empty() {
        return Err(invalid());
    }
    let ok = rows.iter().all(|v| {
        v["results"]
            .as_array()
            .is_none_or(|a| a.iter().all(|r| r["verified"] != false))
    });
    Ok((json!({"offline":true,"rows":rows}), ok))
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixture;
    use super::*;
    use crate::live::tests::native_board;
    fn run(raw: &Value, method: Method) -> Report {
        let mut root = fixture(raw);
        let end = root
            .actions
            .iter()
            .position(|a| *a == Action::EndTurn)
            .unwrap();
        root.priors = vec![(end, 1.0)];
        let obs = native_current::sanitize(raw).unwrap();
        let r = solve(
            &root,
            &obs,
            method,
            &Budget {
                cancelled: &AtomicBool::new(false),
                deadline: None,
            },
        );
        assert_eq!(r.roots, root.actions.len());
        if let Some(p) = &r.plan {
            assert_eq!(audit(&root.fight, &obs, p), Some(true));
            let mut stale = p.clone();
            stale["steps"][0]["combat_id"] = json!(999);
            assert_ne!(audit(&root.fight, &obs, &stale), Some(true));
        }
        r
    }
    #[test]
    fn duplicate_instances_and_targets_survive_low_prior_and_replay() {
        let _scope = Scope::enter(BUILD);
        let mut raw = native_board();
        for e in [0, 1] {
            raw["enemies"][e]["hp"] = json!(5);
        }
        for method in [Method::Tree, Method::Beam, Method::Memo] {
            let p = run(&raw, method).plan.unwrap();
            let s = &p["steps"];
            assert_eq!(s.as_array().unwrap().len(), 2);
            assert_ne!(s[0]["instance_id"], s[1]["instance_id"]);
            assert_ne!(s[0]["combat_id"], s[1]["combat_id"]);
            assert_eq!(p["hp_loss"], 0);
            assert_eq!(p["energy_spent"], 1);
        }
    }
    #[test]
    fn expired_budget_keeps_verified_root_victory() {
        let _scope = Scope::enter(BUILD);
        let mut raw = native_board();
        raw["enemies"].as_array_mut().unwrap().pop();
        raw["enemies"][0]["hp"] = json!(5);
        for card in raw["hand"].as_array_mut().unwrap() {
            card["valid_target_indices"] = json!([0]);
        }
        let obs = native_current::sanitize(&raw).unwrap();
        let root = fixture(&raw);
        let r = solve(
            &root,
            &obs,
            Method::Memo,
            &Budget {
                cancelled: &AtomicBool::new(false),
                deadline: Some(Instant::now()),
            },
        );
        assert_eq!(r.roots, root.actions.len());
        assert_eq!(r.plan.unwrap()["steps"].as_array().unwrap().len(), 1);
    }
    #[test]
    fn drink_only_when_needed() {
        let _scope = Scope::enter(BUILD);
        let mut raw = native_board();
        raw["potions"][1] = json!({"slot":1,"empty":false,"id":"FIRE_POTION","name":"Fire Potion",
 "usage":"CombatOnly","target_type":"AnyEnemy","requires_target":true,"can_use":true,"valid_target_indices":[0,1]});
        raw["run_state"]["potions"] = raw["potions"].clone();
        raw["available_actions"] = json!(["PLAY", "END_TURN", "POTION"]);
        raw["enemies"][0]["hp"] = json!(5);
        raw["enemies"][1]["hp"] = json!(5);
        assert_eq!(run(&raw, Method::Memo).plan.unwrap()["potions_used"], 0);
        raw["enemies"][1]["hp"] = json!(14);
        let p = run(&raw, Method::Memo).plan.unwrap();
        assert_eq!(p["potions_used"], 1);
        assert!(
            p["steps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["slot"] == 1 && s["combat_id"] == 93)
        );
    }
    #[test]
    fn cancellation_and_nonterminal_or_dead_player_fail_closed() {
        let _scope = Scope::enter(BUILD);
        let raw = native_board();
        let obs = native_current::sanitize(&raw).unwrap();
        let mut root = fixture(&raw);
        let r = solve(
            &root,
            &obs,
            Method::Memo,
            &Budget {
                cancelled: &AtomicBool::new(true),
                deadline: None,
            },
        );
        assert!(r.plan.is_none() && r.nodes == 0);
        for e in &mut root.fight.creatures {
            e.current_hp = 0;
        }
        root.fight.player_won = true;
        assert!(!won(&root.fight));
        root.fight.is_over = true;
        root.fight.player.current_hp = 0;
        assert!(!won(&root.fight));
    }
    #[test]
    fn energy_gain_unlocks_original_instance_but_suicide_is_not_a_solution() {
        use sts2_core::{CardUid, cards::CardId};
        let _scope = Scope::enter(BUILD);
        let raw = native_board();
        let obs = native_current::sanitize(&raw).unwrap();
        let mut root = fixture(&raw);
        let mut card =
            sts2_core::build_card_for_version(CardId::Bloodletting, false, BUILD).unwrap();
        card.uid = CardUid::new(root.fight.cards.len() as u32 + 1).unwrap();
        root.fight.player.hand.push(card.uid);
        root.fight.cards.push(card);
        root.fight.player.energy = 0;
        root.actions = legal_actions(&root.fight).into_vec();
        let gain = Action::PlayCard {
            hand_index: 2,
            target: None,
        };
        let strike = Action::PlayCard {
            hand_index: 0,
            target: Some(0),
        };
        assert!(!root.actions.contains(&strike));
        let next = transition(&root.fight, &gain).unwrap();
        assert!(legal_actions(&next).contains(&strike));
        assert_eq!(
            step(&root, &obs, &next, &strike).unwrap()["instance_id"],
            100
        );
        root.fight.player.current_hp = 1;
        assert!(transition(&root.fight, &gain).is_none());
    }
    #[test]
    fn no_win_between_subject_phases() {
        let _scope = Scope::enter(BUILD);
        let mut fight = sts2_wire::scenario::build_scenario_state_for_version(
            BUILD,
            7,
            "Ironclad",
            &["StrikeIronclad".to_owned()],
            80,
            80,
            &[],
            &[],
            "TEST_SUBJECT_BOSS",
            0,
            None,
            None,
        )
        .unwrap();
        let id = fight.enemy_uids[0].0;
        fight
            .creatures
            .iter_mut()
            .find(|c| c.id == id)
            .unwrap()
            .current_hp = 1;
        let _ = apply(
            &mut fight,
            Action::PlayCard {
                hand_index: 0,
                target: Some(0),
            },
        );
        assert_eq!(creature_by_id(&fight.creatures, id).unwrap().current_hp, 0);
        assert!(!won(&fight));
    }
}
