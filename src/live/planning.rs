//! Only sanitized positions reach planning. Run evaluation is offline only.
mod display;
pub(crate) mod lethal;
pub(super) use display::{TurnSlot, display_worker, preview_input};
pub(crate) mod hybrid;
mod paired;
mod scenarios;
pub(crate) use scenarios::study;
#[cfg(test)]
mod tests;
pub(crate) use paired::benchmark;

use super::{engine, native_current, observation::Observation, read_capture};
use crate::{
    Failure, Result, contract,
    model::{self, BUILD, Checkpoint, LiveModels},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use sts2_core::{Action, CombatState, StepResult, apply, blindfold, creature_by_id, legal_actions};
use sts2_e2e::{build::Scope, net::E2eNet};
use sts2_mcts::{
    HiddenInfoMode,
    turn_plan::{PlanCap, enumerate_plans},
};

const DEPTH: usize = 8;

/// Frozen presets. Each ablation changes one factor relative to iteration 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Profile {
    #[default]
    Iteration1,
    Roots,
    Nodes,
    Suffixes,
    Prior,
    Conservative,
}

#[derive(Clone, Copy, Serialize)]
struct Settings {
    roots: usize,
    max_nodes: usize,
    max_plans: usize,
    prior: f64,
    margin: Option<f64>,
}

impl Profile {
    fn settings(self) -> Settings {
        Settings {
            roots: if self == Self::Roots { 5 } else { 3 },
            max_nodes: if self == Self::Nodes { 96 } else { 32 },
            max_plans: if self == Self::Suffixes { 32 } else { 16 },
            prior: if self == Self::Prior { 0.5 } else { 0.25 },
            margin: (self == Self::Conservative).then_some(0.06),
        }
    }
}

struct Budget<'a> {
    cancelled: &'a AtomicBool,
    deadline: Option<Instant>,
}

impl Budget<'_> {
    fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err(Failure::new("plan_cancelled", "Position superseded"))
        } else if self.deadline.is_some_and(|d| Instant::now() >= d) {
            Err(Failure::new("plan_timeout", "Search budget exhausted"))
        } else {
            Ok(())
        }
    }
}

fn invalid() -> Failure {
    Failure::new(
        "plan_mapping",
        "Cannot prove the mapping of a combat action",
    )
}

// Rows have the same ordering as sts2_core::legal_actions by checked_actions
// and sts2_wire::emit::legal_actions. Never rely on this across two states.
struct Root {
    fight: CombatState,
    actions: Vec<Action>,
    details: Vec<Value>,
    priors: Vec<(usize, f64)>,
}

fn prepare(net: &E2eNet, obs: &Observation) -> Result<Root> {
    if obs.board["native_current"] != native_current::VERSION {
        return Err(invalid());
    }
    let mut rm = engine::reconstruct(obs)?;
    let (rows, details) = engine::checked_actions(obs, &rm)?;
    let priors = if details.len() == 1 {
        Vec::new()
    } else {
        let d = engine::checked_decision(obs, &mut rm, &rows)?;
        let row = model::observed_combat_row(net, &d, &rm)?;
        let (logits, _) = model::forward(net, &d, &row)?;
        contract::rank(&d.classes, &d.members, &logits)?
            .into_iter()
            .map(|r| (r.representative_action_id, r.policy_probability))
            .collect()
    };
    let mut fight = rm.combat.take().ok_or_else(invalid)?;
    blindfold::belief_root(&mut fight, 0);
    if sts2_wire::emit::legal_actions(&fight) != rows {
        return Err(invalid());
    }
    let actions = legal_actions(&fight).into_vec();
    Ok(Root {
        fight,
        actions,
        details,
        priors,
    })
}

impl Root {
    fn greedy(&self) -> usize {
        self.priors.first().map_or(0, |p| p.0)
    }

    // Only carry forward instances/targets proven at the root. A newly
    // generated card, transformed instance or new target needs a new frame.
    fn label(&self, state: &CombatState, a: &Action) -> Option<Value> {
        if state.enemy_uids != self.fight.enemy_uids {
            return None;
        }
        let initial = match *a {
            Action::PlayCard { hand_index, target } => {
                let uid = *state.player.hand.get(hand_index as usize)?;
                let idx = self.fight.player.hand.iter().position(|&id| id == uid)?;
                let card = sts2_core::card_by_uid(&state.cards, uid)?;
                let original = sts2_core::card_by_uid(&self.fight.cards, uid)?;
                if card.card_id != original.card_id
                    || card.upgrade_level() != original.upgrade_level()
                {
                    return None;
                }
                Action::PlayCard {
                    hand_index: idx.try_into().ok()?,
                    target,
                }
            }
            Action::DrinkPotion {
                potion_slot,
                target,
            } => {
                let belt = &state.player;
                let old = &self.fight.player;
                let slot = belt.potion_slot_indices.get(potion_slot as usize)?;
                let idx = old.potion_slot_indices.iter().position(|s| s == slot)?;
                if old.potions.get(idx)? != belt.potions.get(potion_slot as usize)? {
                    return None;
                }
                Action::DrinkPotion {
                    potion_slot: idx.try_into().ok()?,
                    target,
                }
            }
            Action::EndTurn => Action::EndTurn,
            _ => return None,
        };
        let idx = self.actions.iter().position(|a| *a == initial)?;
        let mut detail = self.details[idx]["action"].clone();
        if let Action::PlayCard { hand_index, .. } = a {
            detail["step_hand_index"] = json!(hand_index);
            // Do not present the original cost as the cost at a later step.
            detail["card"].as_object_mut()?.remove("effective_cost");
        }
        Some(detail)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stop {
    EndTurn,
    Victory,
    Defeat,
    Unknown,
    Choice,
    Unmapped,
    // The safe first step outranked incomplete suffixes or none were emitted.
    Prefix,
    Depth,
}

// EndTurn is a proposed action only. Never run enemy AI, even on a copy.
// The MCTS chance probe is crate-private. Check its two fingerprints plus
// run streams and any change to the draw pile before accepting a child.
fn advance(before: &CombatState, a: &Action) -> Result<std::result::Result<CombatState, Stop>> {
    if !legal_actions(before).contains(a) {
        return Err(invalid());
    }
    if *a == Action::EndTurn {
        return Ok(Err(Stop::EndTurn));
    }
    let mut after = before.clone();
    let result = apply(&mut after, a.clone());
    if matches!(result, StepResult::InvalidTarget | StepResult::IllegalPlay) {
        return Err(invalid());
    }
    if before.run_rng.combat_counter_fingerprint() != after.run_rng.combat_counter_fingerprint()
        || before.run_rng.run_draw_counter_fingerprint()
            != after.run_rng.run_draw_counter_fingerprint()
        || before.rng.counter() != after.rng.counter()
        || before.cards_drawn != after.cards_drawn
        || before.player.draw != after.player.draw
        || before.round != after.round
    {
        return Ok(Err(Stop::Unknown));
    }
    if matches!(result, StepResult::PendingChoice)
        || sts2_wire::emit::pending_choice(&after).is_some()
    {
        return Ok(Err(Stop::Choice));
    }
    Ok(Ok(after))
}

#[derive(Clone, Serialize, Debug)]
struct Outcome {
    hp: i32,
    block: i32,
    energy: i32,
    potions: usize,
    enemy_hp: i64,
    upstream_value: f32,
}
fn outcome(cs: &CombatState) -> Outcome {
    let (terminal, q) = sts2_core::terminal_value(cs);
    Outcome {
        hp: cs.player.current_hp,
        block: cs.player.block,
        energy: cs.player.energy,
        potions: cs.player.potions.len(),
        enemy_hp: cs
            .enemy_uids
            .iter()
            .filter_map(|u| creature_by_id(&cs.creatures, u.0))
            .map(|e| i64::from(e.scored_hp(cs.ascension).0.max(0)))
            .sum(),
        upstream_value: if terminal {
            q
        } else {
            sts2_core::evaluate_in_progress(cs)
        },
    }
}

#[derive(Clone, Serialize, Debug)]
struct Line {
    root_action_id: usize,
    policy_probability: Option<f64>,
    confirmed: Vec<Value>,
    boundary: Stop,
    // Legal at the boundary, but its result was explicitly excluded.
    next_unresolved: Option<Value>,
    after_prefix: Outcome,
}

impl Line {
    fn score(&self, prior: f64) -> f64 {
        f64::from(self.after_prefix.upstream_value)
            + prior * self.policy_probability.unwrap_or_default()
    }
    fn tier(&self) -> u8 {
        match self.boundary {
            Stop::Victory => 3,
            Stop::Defeat => 0,
            Stop::EndTurn => 2,
            _ => 1,
        }
    }
    fn beats(&self, other: &Line, prior: f64) -> bool {
        self.tier() > other.tier()
            || (self.tier() == other.tier() && self.score(prior) > other.score(prior))
    }
}

#[derive(Serialize)]
struct Search {
    vetoed: bool,
    best: Line,
    alternatives: Vec<Line>,
    lines_examined: usize,
    cap_hit: bool,
}

// Compare the winning challenger to the original greedy branch. Preserve
// the belt and HP as constraints, not another potion cost added to Q.
fn admits(greedy: &Line, challenger: &Line, cfg: Settings) -> bool {
    let Some(margin) = cfg.margin else {
        return true;
    };
    if challenger.confirmed.is_empty() {
        return false;
    }
    if greedy.boundary == Stop::Defeat && challenger.tier() >= 2 {
        return true;
    }
    let first_drink = |line: &Line| {
        line.confirmed
            .first()
            .is_some_and(|step| step["kind"] == "potion")
    };
    if challenger.after_prefix.potions < greedy.after_prefix.potions
        || challenger.after_prefix.hp < greedy.after_prefix.hp
        || (first_drink(challenger) && !first_drink(greedy))
    {
        return false;
    }
    if challenger.boundary == Stop::Victory && greedy.boundary != Stop::Victory {
        return true;
    }
    greedy.boundary == Stop::EndTurn
        && challenger.boundary == Stop::EndTurn
        && challenger.score(cfg.prior) - greedy.score(cfg.prior) >= margin
}

fn search(root: &Root, budget: &Budget, cfg: Settings) -> Result<Search> {
    enumerate(root, budget, cfg, |_| {})
}

// Only the offline ablation observes candidate lines before per-root pruning.
fn enumerate(
    root: &Root,
    budget: &Budget,
    cfg: Settings,
    mut visit: impl FnMut(&Line),
) -> Result<Search> {
    budget.check()?;
    let forced = [(0, 0.)];
    let starts = if root.priors.is_empty() {
        &forced[..]
    } else {
        &root.priors[..cfg.roots.min(root.priors.len())]
    };
    let mut candidates = Vec::new();
    let mut lines_examined = 0;
    let mut cap_hit = false;
    for &(idx, p) in starts {
        budget.check()?;
        let first = &root.actions[idx];
        let label = root.label(&root.fight, first).ok_or_else(invalid)?;
        let mut line = Line {
            root_action_id: idx,
            policy_probability: (!root.priors.is_empty()).then_some(p),
            confirmed: Vec::new(),
            boundary: Stop::Prefix,
            next_unresolved: None,
            after_prefix: outcome(&root.fight),
        };
        let child = match advance(&root.fight, first)? {
            Err(stop) => {
                line.boundary = stop;
                if stop == Stop::EndTurn {
                    line.confirmed.push(label)
                } else {
                    line.next_unresolved = Some(label)
                }
                candidates.push(line);
                lines_examined += 1;
                continue;
            }
            Ok(cs) => cs,
        };
        line.confirmed.push(label.clone());
        line.after_prefix = outcome(&child);
        if child.is_over {
            line.boundary = if child.player_won {
                Stop::Victory
            } else {
                Stop::Defeat
            };
            candidates.push(line);
            lines_examined += 1;
            continue;
        }
        budget.check()?;
        let suffixes = enumerate_plans(
            &child,
            HiddenInfoMode::BeliefDraw,
            PlanCap {
                max_nodes: cfg.max_nodes,
                max_plans: cfg.max_plans,
            },
        );
        cap_hit |= suffixes.cap_hit;
        for suffix in suffixes.plans {
            lines_examined += 1;
            let mut state = child.clone();
            let mut steps = vec![label.clone()];
            let mut boundary = Stop::Depth;
            let mut next = None;
            for a in suffix.actions.iter().take(DEPTH - 1) {
                budget.check()?;
                let Some(detail) = root.label(&state, a) else {
                    boundary = Stop::Unmapped;
                    break;
                };
                match advance(&state, a)? {
                    Err(stop) => {
                        boundary = stop;
                        if stop == Stop::EndTurn {
                            steps.push(detail)
                        } else {
                            next = Some(detail)
                        }
                        break;
                    }
                    Ok(cs) => {
                        state = cs;
                        steps.push(detail)
                    }
                }
                if state.is_over {
                    boundary = if state.player_won {
                        Stop::Victory
                    } else {
                        Stop::Defeat
                    };
                    break;
                }
            }
            let candidate = Line {
                confirmed: steps,
                boundary,
                next_unresolved: next,
                after_prefix: outcome(&state),
                ..line
            };
            visit(&candidate);
            if candidate.beats(&line, cfg.prior) {
                line = candidate
            }
        }
        candidates.push(line);
    }
    budget.check()?;
    for line in &candidates {
        visit(line);
    }
    let mut best = candidates.remove(0);
    for other in &mut candidates {
        // Never penalise an unknown outcome as a loss. Keep Instinct's
        // unresolved first choice unless a deterministic win is available.
        if (other.tier() == 3 || best.tier() == 0 || (best.tier() == 2 && other.tier() == 2))
            && other.beats(&best, cfg.prior)
        {
            std::mem::swap(&mut best, other)
        }
    }
    let mut vetoed = false;
    if let Some(greedy) = candidates
        .iter_mut()
        .find(|line| line.root_action_id == root.greedy())
        && !admits(greedy, &best, cfg)
    {
        std::mem::swap(greedy, &mut best);
        vetoed = true;
    }
    Ok(Search {
        vetoed,
        best,
        alternatives: candidates,
        lines_examined,
        cap_hit,
    })
}

pub(crate) fn capture(
    models: &mut LiveModels,
    path: &Path,
    ms: u64,
    profile: Profile,
) -> Result<Value> {
    let _scope = Scope::enter(BUILD);
    let obs = native_current::sanitize(&read_capture(path)?)?;
    let hero = model::observed_character(&obs.board["run_state"])?;
    let net = models.selected(hero)?;
    let start = Instant::now();
    let root = prepare(net, &obs)?;
    let baseline_ms = start.elapsed().as_secs_f64() * 1000.;
    let cancel = AtomicBool::new(false);
    let at = Instant::now();
    let result = search(
        &root,
        &Budget {
            cancelled: &cancel,
            deadline: Some(at + Duration::from_millis(ms)),
        },
        profile.settings(),
    );
    let elapsed = at.elapsed().as_secs_f64() * 1000.;
    let (plan, error) = match result {
        Ok(plan) => (Some(plan), None),
        Err(e) => (None, Some(e)),
    };
    Ok(
        json!({"schema_version":2,"offline":true,"profile":profile,"settings":profile.settings(),"state_id":obs.board["state_id"],
        "model":Checkpoint::for_character(hero).pin(),"before":outcome(&root.fight),
        "baseline":root.details[root.greedy()],"forced":root.priors.is_empty(),
        "baseline_ms":baseline_ms,"search_ms":elapsed,"plan":plan,"plan_error":error}),
    )
}
