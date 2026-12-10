use serde_json::{Value, json};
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
use crate::live::{
    advisor_experiment, combat_choice, hud,
    session::{Event, Session},
};

fn before_play(source: CardId, upgraded: bool) -> (RunManager, Vec<CardUid>) {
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
        source,
        CardId::StrikeIronclad,
        CardId::StrikeIronclad,
        CardId::DefendIronclad,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, id)| {
        let uid = CardUid::new(first + index as u32).unwrap();
        let mut card: Card =
            sts2_core::build_card_for_version(id, index == 0 && upgraded, model::BUILD).unwrap();
        card.uid = uid;
        state.cards.push(card);
        state.player.hand.push(uid);
        uid
    })
    .collect();
    (run, tracked)
}

fn play(run: &mut RunManager) {
    let _ = run.take_action(RunAction::PlayCard {
        hand_idx: 0,
        target: None,
    });
}

fn observed(source: CardId, upgraded: bool, kind: &str) -> (Value, RunManager) {
    let (mut original, _) = before_play(source, upgraded);
    let mut before =
        advisor_experiment::allchar_frame(&original, original.combat.as_ref().unwrap()).unwrap();
    before["state_id"] = json!(101);
    let hand = before["hand"].as_array().unwrap().clone();
    play(&mut original);
    let fight = original.combat.as_ref().unwrap();
    let pc = fight.pending_choice.as_ref().unwrap();
    let player =
        sts2_core::creature_by_id(&fight.creatures, fight.player.creature_uid.unwrap().0).unwrap();
    let cards = pc
        .options
        .iter()
        .rev()
        .enumerate()
        .map(|(index, option)| {
            let found = hand
                .iter()
                .find(|row| row["instance_id"] == u64::from(option.card_uid.unwrap().get()) + 1)
                .unwrap();
            json!({"index":index, "id":found["id"], "name":found["name"],
            "instance_id":found["instance_id"], "upgrade_level":found["upgrade_level"]})
        })
        .collect::<Vec<_>>();
    let enemies = before["enemies"]
        .as_array()
        .unwrap()
        .iter()
        .zip(&fight.enemy_uids)
        .map(|(row, uid)| {
            let enemy = sts2_core::creature_by_id(&fight.creatures, uid.0).unwrap();
            json!({"combat_id":row["combat_id"], "hp":enemy.current_hp, "block":enemy.block})
        })
        .collect::<Vec<_>>();
    let raw = json!({
        "type":"advice_request", "advice_for":"combat_choice", "choice_version":1,
        "state_id":102, "request_id":"a2", "game_version":before["game_version"], "mod_version":before["mod_version"],
        "act":before["act"], "floor":before["floor"], "player_count":1, "run_state":before["run_state"],
        "capabilities":{"spiremind_combat_choice":1,"spiremind_native_current":1,"spiremind_power_visibility":1},
        "source":{"id":hand[0]["id"],"instance_id":hand[0]["instance_id"],"upgrade_level":hand[0]["upgrade_level"]},
        "choice_kind":kind, "min_select":1,"max_select":1,"selected_count":0,"can_cancel":false,
        "cards":cards, "current":{"hand":fight.player.hand.iter().map(|uid| u64::from(uid.get()) + 1).collect::<Vec<_>>(),
            "draw_count":fight.player.draw.len(),"discard_count":fight.player.discard.len(),"exhaust_count":fight.player.exhaust.len(),
            "enemies":enemies,"hp":player.current_hp,"block":player.block,"energy":fight.player.energy,"stars":fight.player.stars},
        "before":before
    });
    (raw, original)
}

#[test]
fn combat_choice_preserves_all_instances_and_fails_closed_on_drift() {
    let _scope = Scope::enter(model::BUILD);
    for (card, upgraded, kind) in [
        (CardId::Armaments, false, "upgrade"),
        (CardId::BurningPact, false, "exhaust"),
        (CardId::BurningPact, true, "exhaust"),
        (CardId::TrueGrit, true, "exhaust"),
    ] {
        let (raw, original) = observed(card, upgraded, kind);
        let mut session = Session::new(1);
        let Event::Observation(position) = session.accept(&raw).unwrap() else {
            panic!("missing choice position")
        };
        let obs = session.observe_native(&raw, position).unwrap();
        let (run, actions, mapped) = combat_choice::prepare(&obs).unwrap();
        let expected = sts2_wire::emit::legal_actions(original.combat.as_ref().unwrap());
        assert_eq!(json!(actions), expected);
        assert_eq!(mapped.len(), 3);
        assert_eq!(
            mapped[0]["action"]["instance_id"],
            raw["cards"][2]["instance_id"]
        );
        assert_ne!(
            mapped[0]["action"]["instance_id"],
            mapped[1]["action"]["instance_id"]
        );
        assert_eq!(
            run.combat
                .as_ref()
                .unwrap()
                .pending_choice
                .as_ref()
                .unwrap()
                .post_effect,
            original
                .combat
                .as_ref()
                .unwrap()
                .pending_choice
                .as_ref()
                .unwrap()
                .post_effect
        );
        let packet = hud::result(
            position,
            &json!({"status":"forced","context":"combat_choice",
            "legal_actions":mapped, "forced_action_id":1}),
        )
        .unwrap();
        assert_eq!(packet["suggestions"][0]["offer_index"], 1);
        assert_eq!(
            packet["suggestions"][0]["instance_id"],
            raw["cards"][1]["instance_id"]
        );
        for (field, value) in [
            ("selected_count", json!(1)),
            ("max_select", json!(2)),
            ("can_cancel", json!(true)),
        ] {
            let mut altered = raw.clone();
            altered[field] = value;
            assert!(combat_choice::sanitize(&altered).is_err());
        }
        let mut drift = raw.clone();
        drift["current"]["block"] = json!(999);
        assert!(combat_choice::prepare(&combat_choice::sanitize(&drift).unwrap()).is_err());
        let mut partial = raw.clone();
        partial["cards"].as_array_mut().unwrap().pop();
        assert!(combat_choice::prepare(&combat_choice::sanitize(&partial).unwrap()).is_err());
        let mut forged = raw.clone();
        forged["cards"][0]["instance_id"] = json!(99_999);
        assert!(combat_choice::sanitize(&forged).is_err());
        let mut hidden = raw.clone();
        for axis in 0..3 {
            super::change_native_future(&mut hidden["before"], axis);
        }
        hidden["current"]["future_intent"] = json!("PRIVATE");
        hidden["cached_combat"] = json!({"rng":31337});
        let hidden = combat_choice::sanitize(&hidden).unwrap();
        let clean_json = hidden.board.to_string();
        for forbidden in [
            "hidden seed",
            "PRIVATE",
            "SECRET",
            "31337",
            "known_order",
            "pinned_top",
            "some_future_result",
        ] {
            assert!(
                !clean_json.contains(forbidden),
                "{forbidden} crossed the input boundary"
            );
        }
        assert_eq!(combat_choice::prepare(&hidden).unwrap().2, mapped);
        assert_eq!(
            combat_choice::sanitize(&obs.board).unwrap().board,
            obs.board
        );
    }
}

#[test]
#[ignore = "requires the original Ironclad checkpoint"]
fn combat_choice_model_smoke_uses_actual_pending_armaments_and_distinct_card_instances() {
    let _scope = Scope::enter(model::BUILD);
    let net = model::load(&model::default_weights()).unwrap();
    let (mut run, tracked) = before_play(CardId::Armaments, false);
    play(&mut run);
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

#[test]
#[ignore = "requires the original Ironclad checkpoint"]
fn combat_choice_model_smoke_wire_matches_native_pending_choices() {
    let _scope = Scope::enter(model::BUILD);
    let net = model::load(&model::default_weights()).unwrap();
    for (card, upgraded, kind) in [
        (CardId::Armaments, false, "upgrade"),
        (CardId::BurningPact, false, "exhaust"),
        (CardId::BurningPact, true, "exhaust"),
        (CardId::TrueGrit, true, "exhaust"),
    ] {
        let (raw, mut oracle) = observed(card, upgraded, kind);
        let obs = combat_choice::sanitize(&raw).unwrap();
        let result = combat_choice::advise(&net, &obs).unwrap();
        let (mut candidate, _, _) = combat_choice::prepare(&obs).unwrap();
        let Next::Decision(expected) = Driver::new(0).peek(&mut oracle) else {
            panic!("missing oracle decision")
        };
        let Next::Decision(actual) = Driver::new(0).peek(&mut candidate) else {
            panic!("missing reconstructed decision")
        };
        assert_eq!(expected.actions, actual.actions);
        assert_eq!(expected.classes, actual.classes);
        assert_eq!(expected.members, actual.members);
        let expected_row = model::observed_combat_row(&net, &expected, &oracle).unwrap();
        let actual_row = model::observed_combat_row(&net, &actual, &candidate).unwrap();
        let differences =
            crate::live::compatibility::different_token_fields(&expected_row, &actual_row);
        assert!(expected_row == actual_row, "{card:?}: {differences:?}");
        let (expected_logits, _) = model::forward(&net, &expected, &expected_row).unwrap();
        let (actual_logits, _) = model::forward(&net, &actual, &actual_row).unwrap();
        assert_eq!(expected_logits, actual_logits);
        let mut hidden = raw.clone();
        for axis in 0..3 {
            super::change_native_future(&mut hidden["before"], axis);
        }
        let (mut alternative, _, _) =
            combat_choice::prepare(&combat_choice::sanitize(&hidden).unwrap()).unwrap();
        let Next::Decision(alt) = Driver::new(0).peek(&mut alternative) else {
            panic!("a hidden field affected the choice");
        };
        assert_eq!(alt.classes, actual.classes);
        assert_eq!(alt.members, actual.members);
        let alt_row = model::observed_combat_row(&net, &alt, &alternative).unwrap();
        assert!(alt_row == actual_row);
        assert_eq!(
            model::forward(&net, &alt, &alt_row).unwrap().0,
            actual_logits
        );
        assert_eq!(result["status"], "ok");
        assert_eq!(
            result["recommendations"],
            json!(
                crate::contract::rank(&expected.classes, &expected.members, &expected_logits)
                    .unwrap()
            )
        );
    }
}
