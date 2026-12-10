use serde_json::json;
use sts2_core::run_manager::{RunAction, RunManager};
use sts2_core::{
    CardUid,
    cards::{Card, CardId},
};
use sts2_e2e::{
    build::Scope,
    contracts::dt,
    env::{Driver, Next, combat_to_rm, take_run_action},
};
use sts2_wire::{emit::pending_choice, emit::run_manager as run_wire};

use super::{engine, model, native_board, native_current};

fn armaments() -> (RunManager, Vec<CardUid>) {
    let obs = native_current::sanitize(&native_board()).unwrap();
    let mut run = engine::reconstruct(&obs).unwrap();
    let state = run.combat.as_mut().unwrap();
    state.player.energy = 3;
    state.player.hand.clear();
    let first = state
        .cards
        .iter()
        .map(|card| card.uid.0.get())
        .max()
        .unwrap()
        + 1;
    let tracked = [
        CardId::Armaments,
        CardId::StrikeIronclad,
        CardId::StrikeIronclad,
        CardId::DefendIronclad,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, id)| {
        let uid = CardUid::new(first + index as u32).unwrap();
        let mut card: Card = sts2_core::build_card_for_version(id, false, model::BUILD).unwrap();
        card.uid = uid;
        state.cards.push(card);
        state.player.hand.push(uid);
        uid
    })
    .collect();
    let _ = run.take_action(RunAction::PlayCard {
        hand_idx: 0,
        target: None,
    });
    (run, tracked)
}

#[test]
#[ignore = "requires the original Ironclad checkpoint"]
fn combat_choice_model_smoke_uses_actual_pending_armaments_and_distinct_card_instances() {
    let _scope = Scope::enter(model::BUILD);
    let net = model::load(&model::default_weights()).unwrap();
    let (mut run, tracked) = armaments();
    let fight = run.combat.as_ref().unwrap();
    let pending = fight.pending_choice.as_ref().unwrap();
    assert_eq!(
        pending
            .options
            .iter()
            .map(|card| card.card_uid.unwrap())
            .collect::<Vec<_>>(),
        tracked[1..]
    );
    let wire = pending_choice(fight).unwrap();
    assert_eq!(wire["kind"], "upgrade_in_hand");
    assert_eq!(wire["min_select"], 1);
    assert_eq!(wire["max_select"], 1);
    assert_eq!(wire["can_skip"], false);
    let legal = run_wire::available_actions(&run);
    let Next::Decision(decision) = Driver::new(0).peek(&mut run) else {
        panic!("native did not expose a combat choice");
    };
    assert_eq!(decision.dtype, dt::COMBAT_CHOICE);
    let mapped = decision
        .actions
        .iter()
        .map(combat_to_rm)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(json!(mapped), legal);
    assert_eq!(decision.actions.len(), 3);
    let mut members = decision
        .members
        .iter()
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    members.sort_unstable();
    assert_eq!(members, [0, 1, 2]);
    let row = model::observed_combat_row(&net, &decision, &run).unwrap();
    let (logits, _) = model::forward(&net, &decision, &row).unwrap();
    assert_eq!(logits.len(), decision.members.len());
    assert!(logits.iter().all(|logit| logit.is_finite()));
    take_run_action(&mut run, &mapped[1]).unwrap();
    let combat = run.combat.as_ref().unwrap();
    assert!(combat.pending_choice.is_none());
    assert!(
        !sts2_core::card_by_uid(&combat.cards, tracked[1])
            .unwrap()
            .upgraded
    );
    assert!(
        sts2_core::card_by_uid(&combat.cards, tracked[2])
            .unwrap()
            .upgraded
    );
}
