use super::*;
use crate::live::tests::native_board;
use sts2_core::{CardUid, cards::CardId};
static ACTIVE: AtomicBool = AtomicBool::new(false);
fn unlimited() -> Budget<'static> {
    Budget {
        cancelled: &ACTIVE,
        deadline: None,
    }
}

pub(super) fn fixture(raw: &Value) -> Root {
    let obs = native_current::sanitize(raw).unwrap();
    let mut rm = engine::reconstruct(&obs).unwrap();
    let (_, details) = engine::checked_actions(&obs, &rm).unwrap();
    let mut fight = rm.combat.take().unwrap();
    blindfold::belief_root(&mut fight, 0);
    let actions = legal_actions(&fight).into_vec();
    Root {
        fight,
        actions,
        details,
        priors: Vec::new(),
    }
}

#[test]
fn plans_are_private_replayable_and_bound_to_instances() {
    let _scope = Scope::enter(BUILD);
    let mut root = fixture(&native_board());
    let first = Action::PlayCard {
        hand_index: 0,
        target: Some(0),
    };
    let idx = root.actions.iter().position(|a| *a == first).unwrap();
    root.priors = vec![(idx, 1.)];
    let initial = root.fight.clone();
    let s = search(&root, &unlimited(), Profile::Iteration1.settings()).unwrap();
    assert!(s.lines_examined >= 2);
    assert_eq!(initial, root.fight);
    let mut replay = initial;
    for detail in &s.best.confirmed {
        let options: Vec<_> = legal_actions(&replay)
            .into_iter()
            .filter(|a| root.label(&replay, a).as_ref() == Some(detail))
            .collect();
        assert_eq!(options.len(), 1);
        match advance(&replay, &options[0]).unwrap() {
            Ok(after) => replay = after,
            Err(stop) => assert_eq!(stop, Stop::EndTurn),
        }
    }
    assert_eq!(json!(outcome(&replay)), json!(s.best.after_prefix));
    let after = advance(&root.fight, &first).unwrap().unwrap();
    let detail = root
        .label(
            &after,
            &Action::PlayCard {
                hand_index: 0,
                target: Some(1),
            },
        )
        .unwrap();
    assert_eq!(detail["card"]["instance_id"], 101);
    assert_eq!(detail["step_hand_index"], 0);
    assert_eq!(detail["target"]["combat_id"], 93);
    assert!(
        advance(
            &after,
            &Action::PlayCard {
                hand_index: 1,
                target: Some(1)
            }
        )
        .is_err()
    );
    assert_eq!(
        advance(&after, &Action::EndTurn).unwrap().unwrap_err(),
        Stop::EndTurn
    );
}

#[test]
fn targeted_potion_keeps_physical_slot_and_target() {
    let _scope = Scope::enter(BUILD);
    let mut raw = native_board();
    raw["potions"][1] = json!({"slot":1,"empty":false,"id":"WEAK_POTION","name":"Weak Potion",
        "usage":"CombatOnly","target_type":"AnyEnemy","requires_target":true,"can_use":true,
        "valid_target_indices":[0,1]});
    raw["run_state"]["potions"] = raw["potions"].clone();
    raw["available_actions"] = json!(["PLAY", "END_TURN", "POTION"]);
    let root = fixture(&raw);
    let a = Action::DrinkPotion {
        potion_slot: 0,
        target: Some(1),
    };
    let label = root.label(&root.fight, &a).unwrap();
    assert_eq!(label["slot"], 1);
    assert_eq!(label["target"]["combat_id"], 93);
    let after = advance(&root.fight, &a).unwrap().unwrap();
    assert!(after.player.potions.is_empty());
    assert!(root.label(&after, &a).is_none());
    assert_eq!(root.fight.player.potions.len(), 1);
}

#[test]
fn no_credit_for_draw_random_target_or_unresolved_choice() {
    let _scope = Scope::enter(BUILD);
    for (card, stop) in [
        (CardId::ShrugItOff, Stop::Unknown),
        (CardId::SwordBoomerang, Stop::Unknown),
        (CardId::TrueGrit, Stop::Choice),
    ] {
        let mut root = fixture(&native_board());
        let mut c =
            sts2_core::build_card_for_version(card, card == CardId::TrueGrit, BUILD).unwrap();
        c.uid = CardUid::new(root.fight.cards.len() as u32 + 1).unwrap();
        root.fight.player.hand.push(c.uid);
        root.fight.cards.push(c);
        let a = Action::PlayCard {
            hand_index: 2,
            target: None,
        };
        let before = root.fight.clone();
        assert!(lethal::transition(&root.fight, &a).is_none());
        let boundary = advance(&root.fight, &a).unwrap().unwrap_err();
        assert_eq!(stop, boundary, "{card:?}");
        assert_eq!(before, root.fight);
    }
}

#[test]
fn cancellation_and_deadline_never_publish_partial_search() {
    let _scope = Scope::enter(BUILD);
    let root = fixture(&native_board());
    for (cancel, code) in [(true, "plan_cancelled"), (false, "plan_timeout")] {
        let result = search(
            &root,
            &Budget {
                cancelled: &AtomicBool::new(cancel),
                deadline: Some(Instant::now()),
            },
            Profile::Iteration1.settings(),
        );
        assert_eq!(result.err().unwrap().code, code);
    }
}

#[test]
#[ignore = "uses the pinned Ironclad checkpoint"]
fn plan_model_smoke_matches_live_baseline_and_excludes_future_fields() {
    let _scope = Scope::enter(BUILD);
    let net = model::load(&model::default_weights()).unwrap();
    let mut raw = native_board();
    let check = |raw: &Value| {
        let obs = native_current::sanitize(raw).unwrap();
        let baseline = engine::advise(&net, &obs).unwrap();
        let root = prepare(&net, &obs).unwrap();
        assert_eq!(
            baseline["recommendations"][0]["representative_action_id"],
            root.greedy()
        );
        let s = search(&root, &unlimited(), Profile::Iteration1.settings()).unwrap();
        assert!(!s.alternatives.is_empty());
        assert!(s.lines_examined > 1);
        json!(s)
    };
    let expected = check(&raw);
    raw["rng"] = json!({"seed":993,"counter":14});
    assert_eq!(check(&raw), expected);
    raw["draw_pile"]["cards"].as_array_mut().unwrap().reverse();
    assert_eq!(check(&raw), expected);
    raw["enemies"][0]["future_intents"] = json!(["CANARY"]);
    raw["enemies"][0]["ai"] = json!({"forced_next":"ESCAPE"});
    assert_eq!(check(&raw), expected);
    raw["hand"][0]["valid_target_indices"] = json!([0]);
    assert!(prepare(&net, &native_current::sanitize(&raw).unwrap()).is_err());
}

#[test]
fn beaten_sentinel_does_not_count_as_a_billion_hp_heal() {
    let _scope = Scope::enter(BUILD);
    let mut fight = fixture(&native_board()).fight;
    let before = outcome(&fight).enemy_hp;
    let enemy = sts2_core::creature_by_id_mut(&mut fight.creatures, fight.enemy_uids[0].0).unwrap();
    let removed = i64::from(enemy.current_hp);
    enemy.current_hp = 999_999_999;
    enemy.max_hp = enemy.current_hp;
    assert_eq!(outcome(&fight).enemy_hp, before - removed);
    assert!(!fight.is_over);
}

#[test]
fn conservative_gate_preserves_resources_and_uncertain_choices() {
    let line = |boundary, value| Line {
        boundary,
        policy_probability: Some(0.4),
        root_action_id: 0,
        confirmed: vec![json!({"kind":"card"})],
        next_unresolved: None,
        after_prefix: Outcome {
            hp: 40,
            energy: 0,
            block: 3,
            potions: 2,
            enemy_hp: 11,
            upstream_value: value,
        },
    };
    let cfg = Profile::Conservative.settings();
    let base = line(Stop::EndTurn, 0.);
    assert!(!admits(&base, &line(Stop::EndTurn, 0.059), cfg));
    assert!(admits(&base, &line(Stop::EndTurn, 0.061), cfg));
    assert!(!admits(
        &line(Stop::Unknown, 0.),
        &line(Stop::EndTurn, 0.9),
        cfg
    ));
    let mut win = line(Stop::Victory, 0.01);
    assert!(admits(&base, &win, cfg));
    assert!(!admits(&win, &win, cfg));
    win.after_prefix.hp -= 1;
    assert!(!admits(&base, &win, cfg));
    win.after_prefix.hp += 1;
    win.after_prefix.potions -= 1;
    assert!(!admits(&base, &win, cfg));
    win.after_prefix.potions += 1;
    win.confirmed[0]["kind"] = json!("potion");
    assert!(!admits(&base, &win, cfg));
    assert!(admits(&line(Stop::Defeat, -1.), &win, cfg));
    assert!(admits(&base, &win, Profile::Iteration1.settings()));
    win.confirmed.clear();
    assert!(!admits(&base, &win, cfg));
}
