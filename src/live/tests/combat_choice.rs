use serde_json::{Value, json};
use sts2_core::run_manager::{RunAction, RunManager};
use sts2_core::{
    CardUid, CharacterId,
    cards::{Card, CardId},
};
use sts2_e2e::{
    build::Scope,
    contracts::dt,
    env::{ApplyKind, Driver, Next, combat_to_rm, new_run_for, take_run_action},
};
use sts2_wire::{emit::pending_choice, emit::run_manager as run_wire};

use super::{engine, model, native_board, native_current};
use crate::live::{
    advisor_experiment, combat_choice, hud,
    session::{Event, Session},
};

fn before_play(source: CardId, upgraded: bool) -> (RunManager, Vec<CardUid>) {
    let obs = native_current::sanitize(&native_board()).unwrap();
    before_play_from(engine::reconstruct(&obs).unwrap(), source, upgraded, false)
}

fn before_play_from(
    mut run: RunManager,
    source: CardId,
    upgraded: bool,
    discard: bool,
) -> (RunManager, Vec<CardUid>) {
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
        if source == CardId::HandTrick {
            CardId::ShrugItOff
        } else {
            CardId::StrikeIronclad
        },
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
        if discard && index > 0 {
            state.player.discard.push(uid);
        } else {
            state.player.hand.push(uid);
        }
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
    observed_play(&mut original, kind, false, false, 1)
}

fn observed_play(
    original: &mut RunManager,
    kind: &str,
    discard: bool,
    targeted: bool,
    version: u8,
) -> (Value, RunManager) {
    let mut before =
        advisor_experiment::allchar_frame(original, original.combat.as_ref().unwrap()).unwrap();
    before["state_id"] = json!(101);
    let hand = before["hand"].as_array().unwrap().clone();
    let fight = original.combat.as_ref().unwrap();
    let target = targeted.then(|| fight.active_enemy_uids()[0]);
    if discard {
        for (row, uid) in before["discard_pile"]["cards"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(&fight.player.discard)
        {
            row["instance_id"] = json!(u64::from(uid.get()) + 1);
        }
    }
    let mut candidates = hand.clone();
    if discard {
        candidates.extend(
            before["discard_pile"]["cards"]
                .as_array()
                .unwrap()
                .iter()
                .cloned(),
        );
    }
    if hand[0]["id"] == "PREPARED" || matches!(kind, "draw" | "draw_type" | "dive" | "soul") {
        let mut pool = fight.player.draw.clone();
        for row in before["draw_pile"]["cards"].as_array_mut().unwrap() {
            let i = pool
                .iter()
                .position(|u| {
                    sts2_core::card_by_uid(&fight.cards, *u)
                        .unwrap()
                        .card_id
                        .to_python_name()
                        == row["id"]
                })
                .unwrap();
            row["instance_id"] = json!(u64::from(pool.remove(i).get()) + 1);
            row["name"] = row["id"].clone();
            candidates.push(row.clone());
        }
    }
    let target_index = target.map(|uid| {
        fight
            .enemy_uids
            .iter()
            .position(|&enemy| enemy == uid)
            .unwrap() as u32
    });
    let _ = original.take_action(RunAction::PlayCard {
        hand_idx: 0,
        target: target_index,
    });
    let source = json!({"id":hand[0]["id"],"instance_id":hand[0]["instance_id"],"upgrade_level":hand[0]["upgrade_level"],
            "target_id":target.map(|uid| uid.get())});
    observed_pending(original, before, source, &candidates, kind, version)
}

fn observed_pending(
    original: &RunManager,
    before: Value,
    source: Value,
    candidates: &[Value],
    kind: &str,
    version: u8,
) -> (Value, RunManager) {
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
            if option.card_uid.is_none(){
                return json!({"index":index,"id":option.card_id.to_python_name(),"name":"Generated","instance_id":9000+index,"upgrade_level":u8::from(option.upgraded)});
            }
            let found = candidates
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
        "type":"advice_request", "advice_for":"combat_choice", "choice_version":version,
        "state_id":102, "request_id":"a2", "game_version":before["game_version"], "mod_version":before["mod_version"],
        "act":before["act"], "floor":before["floor"], "player_count":1, "run_state":before["run_state"],
        "capabilities":{"spiremind_combat_choice":version,"spiremind_native_current":1,"spiremind_power_visibility":1,
            "spiremind_allchar":1},
        "source":source,
        "choice_kind":kind, "min_select":pc.min_select,"max_select":pc.max_select,"selected_count":0,"can_cancel":false,
        "selected":[],"can_confirm":pc.can_skip,
        "cards":cards, "current":{"hand":fight.player.hand.iter().map(|uid| u64::from(uid.get()) + 1).collect::<Vec<_>>(),
            "draw_count":fight.player.draw.len(),"discard_count":fight.player.discard.len(),"exhaust_count":fight.player.exhaust.len(),
            "enemies":enemies,"hp":player.current_hp,"block":player.block,"energy":fight.player.energy,"stars":fight.player.stars,
            "stable_features":true},
        "before":before
    });
    (raw, original.clone())
}

fn mittens(hero: CharacterId) -> (Value, RunManager) {
    start_relic(hero, false)
}

fn start_relic(hero: CharacterId, chip: bool) -> (Value, RunManager) {
    let mut run = new_run_for(641120, hero, 1);
    run.run_state.relics.push(if chip {
        sts2_core::RelicId::GamblingChip
    } else {
        sts2_core::RelicId::ToastyMittens
    });
    let mut driver = Driver::new(641120);
    for _ in 0..40 {
        let next = driver.peek(&mut run);
        if let Some(fight) = run.combat.as_ref()
            && let Some(pending) = &fight.pending_choice
        {
            assert_eq!(
                pending.kind,
                if chip {
                    sts2_core::ChoiceKind::DiscardFromHandAndDraw
                } else {
                    sts2_core::ChoiceKind::ExhaustFromHand
                }
            );
            // BuildCombatState describes the board independently of the prompt.
            let mut board = fight.clone();
            board.pending_choice = None;
            let mut before = advisor_experiment::allchar_frame(&run, &board).unwrap();
            before["state_id"] = json!(101);
            let hand = before["hand"].as_array().unwrap().clone();
            return observed_pending(
                &run,
                before,
                if chip {
                    json!({"kind":"relic","id":"GAMBLING_CHIP","method":"FromHand","prompt":"GAMBLING_CHIP.selectionScreenPrompt"})
                } else {
                    json!({"kind":"relic","id":"TOASTY_MITTENS","method":"FromHand","prompt":"TO_EXHAUST"})
                },
                &hand,
                if chip { "cycle" } else { "exhaust" },
                2,
            );
        }
        let (action, kind) = match next {
            Next::Decision(d) => d.member_action(0).unwrap(),
            Next::Forced(f) => (f.action, f.kind),
            Next::Terminal(t) => panic!("Unexpected ending: {:?}", t.error),
        };
        assert_ne!(kind, ApplyKind::Combat);
        driver.apply(&mut run, &action, kind).unwrap();
    }
    panic!("No native Mittens selection");
}

#[test]
fn mittens_rejects_wrong_source_partial_or_stale_hand() {
    let _scope = Scope::enter(model::BUILD);
    let (raw, _) = mittens(CharacterId::Regent);
    let mut session = Session::new(1);
    let Event::Observation(position) = session.accept(&raw).unwrap() else {
        panic!("no position")
    };
    let obs = session.observe_native(&raw, position).unwrap();
    let (mut run, _, actions) = combat_choice::prepare(&obs).unwrap();
    let fight = run.combat.as_ref().unwrap();
    assert!(fight.pending_cluster_resume.is_some());
    let strength = fight.player_power_amount(sts2_core::PowerKind::Strength);
    let first = fight.player.hand[0];
    assert_eq!(
        actions[0]["action"]["instance_id"],
        raw["before"]["hand"][0]["instance_id"]
    );
    assert_eq!(actions[0]["action"]["offer_index"], actions.len() - 1);
    let _ = run.take_action(RunAction::CombatResolveChoice { option: Some(0) });
    let resolved = run.combat.as_ref().unwrap();
    assert!(resolved.player.exhaust.contains(&first));
    assert_eq!(
        resolved.player_power_amount(sts2_core::PowerKind::Strength),
        strength + 1
    );
    for (field, bad) in [
        ("/source/id", json!("GAMBLING_CHIP")),
        ("/source/kind", json!("power")),
        ("/source/method", json!("FromCombatPile")),
        ("/source/prompt", json!("TO_DISCARD")),
        ("/current/hand/0", json!(0)),
        ("/can_cancel", json!(true)),
        ("/min_select", json!(0)),
        ("/current/energy", json!(999)),
        (
            "/cards/0/instance_id",
            raw["cards"][1]["instance_id"].clone(),
        ),
        ("/before/run_state/relics", json!([])),
        ("/run_state/relics", json!([])),
        ("/cards", json!([raw["cards"][0]])),
        ("/choice_version", json!(1)),
    ] {
        let mut changed = raw.clone();
        *changed.pointer_mut(field).unwrap() = bad;
        assert!(
            combat_choice::sanitize(&changed)
                .and_then(|obs| combat_choice::prepare(&obs))
                .is_err(),
            "{field}"
        );
    }
}

#[test]
#[ignore = "requires original Ironclad and AllChar checkpoints"]
fn mittens_model_smoke_matches_native_turn_start() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for hero in [
        CharacterId::Regent,
        CharacterId::Ironclad,
        CharacterId::Silent,
        CharacterId::Defect,
        CharacterId::Necrobinder,
    ] {
        let (raw, mut oracle) = mittens(hero);
        let obs = combat_choice::sanitize(&raw).unwrap();
        let (mut restored, _, mapped) = combat_choice::prepare(&obs).unwrap();
        assert_eq!(
            oracle
                .combat
                .as_ref()
                .unwrap()
                .pending_choice
                .as_ref()
                .unwrap()
                .post_effect,
            restored
                .combat
                .as_ref()
                .unwrap()
                .pending_choice
                .as_ref()
                .unwrap()
                .post_effect
        );
        let net = models.selected(hero).unwrap();
        let Next::Decision(expected) = Driver::new(0).peek(&mut oracle) else {
            panic!("no oracle")
        };
        let Next::Decision(actual) = Driver::new(0).peek(&mut restored) else {
            panic!("no decision")
        };
        assert_eq!(expected.dtype, dt::COMBAT_CHOICE);
        assert_eq!(expected.actions, actual.actions);
        assert_eq!(expected.classes, actual.classes);
        assert_eq!(expected.members, actual.members);
        let a = model::observed_combat_row(net, &expected, &oracle).unwrap();
        let b = model::observed_combat_row(net, &actual, &restored).unwrap();
        assert!(
            a == b,
            "{hero:?} {:?}",
            crate::live::compatibility::different_token_fields(&a, &b)
        );
        assert_eq!(
            model::forward(net, &expected, &a).unwrap().0,
            model::forward(net, &actual, &b).unwrap().0
        );
        assert_eq!(combat_choice::advise(net, &obs).unwrap()["status"], "ok");
        eprintln!("{hero:?} Mittens matched {} choices", mapped.len());
    }
}

#[test]
#[ignore = "requires original AllChar weights"]
fn combat_choice_multi_model_smoke_tracks_partial_selection_and_empty_confirmation() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    let net = models.selected(CharacterId::Silent).unwrap();
    for (card, kind, optional) in [
        (CardId::HiddenDaggers, "discard", false),
        (CardId::Purity, "exhaust", true),
    ] {
        let (mut original, _) =
            before_play_from(real_opening(CharacterId::Silent), card, false, false);
        let (mut raw, mut oracle) = observed_play(&mut original, kind, false, false, 2);
        for selected_count in [0, 1] {
            if selected_count == 1 {
                let selected =
                    raw["cards"].as_array_mut().unwrap().pop().unwrap()["instance_id"].clone();
                raw["selected"] = json!([selected]);
                raw["selected_count"] = json!(1);
                let _ = oracle.take_action(RunAction::CombatResolveChoice { option: Some(0) });
            }
            let obs = combat_choice::sanitize(&raw).unwrap();
            let (mut candidate, _, legal) =
                combat_choice::prepare(&obs).unwrap_or_else(|e| panic!("{card:?}: {}", e.message));
            assert_eq!(
                legal
                    .iter()
                    .any(|a| a["action"]["kind"] == "combat_choice_confirm"),
                optional
            );
            assert_eq!(legal.len(), 3 - selected_count + usize::from(optional));
            let Next::Decision(expected) = Driver::new(0).peek(&mut oracle) else {
                panic!("no native multi choice")
            };
            let Next::Decision(actual) = Driver::new(0).peek(&mut candidate) else {
                panic!("no restored multi choice")
            };
            let reference = model::observed_combat_row(net, &expected, &oracle).unwrap();
            let actual_row = model::observed_combat_row(net, &actual, &candidate).unwrap();
            assert_eq!(expected.actions, actual.actions);
            assert_eq!(expected.classes, actual.classes);
            assert_eq!(reference, actual_row);
            assert_eq!(
                model::forward(net, &expected, &reference).unwrap().0,
                model::forward(net, &actual, &actual_row).unwrap().0
            );
        }
        raw["can_confirm"] = json!(!optional);
        let obs = combat_choice::sanitize(&raw).unwrap();
        assert!(combat_choice::prepare(&obs).is_err());
    }
}

#[test]
fn seeking_edge_restores_blade_target_without_replaying_forge() {
    use sts2_core::cards::TargetType;
    let _scope = Scope::enter(model::BUILD);
    let (mut original, _) = before_play_from(
        real_opening(CharacterId::Regent),
        CardId::SeekingEdge,
        false,
        false,
    );
    play(&mut original);
    let fight = original.combat.as_ref().unwrap();
    let mut raw = advisor_experiment::allchar_frame(&original, fight).unwrap();
    let index = raw["hand"]
        .as_array()
        .unwrap()
        .iter()
        .position(|row| row["id"] == "SOVEREIGN_BLADE")
        .unwrap();
    assert_eq!(raw["hand"][index]["target_type"], "AllEnemies");
    assert_eq!(raw["hand"][index]["playable"], true);
    let obs = native_current::sanitize(&raw).unwrap();
    let mut restored = engine::reconstruct(&obs).unwrap();
    assert_eq!(
        engine::checked_actions(&obs, &restored).unwrap().0,
        sts2_wire::emit::legal_actions(fight)
    );
    let cs = restored.combat.as_mut().unwrap();
    let uid = cs.player.hand[index];
    cs.cards
        .iter_mut()
        .find(|c| c.uid == uid)
        .unwrap()
        .target_type = TargetType::Enemy;
    assert_eq!(
        engine::checked_actions(&obs, &restored).unwrap_err().code,
        "action_coverage"
    );
    raw["hand"][index]["target_type"] = json!("AnyEnemy");
    assert!(engine::reconstruct(&native_current::sanitize(&raw).unwrap()).is_err());
}

fn real_opening(character: CharacterId) -> RunManager {
    let mut run = new_run_for(641120, character, 0);
    let mut driver = Driver::new(641120);
    for _ in 0..40 {
        let (action, kind) = match driver.peek(&mut run) {
            Next::Decision(d) => d.member_action(0).unwrap(),
            Next::Forced(f) => (f.action, f.kind),
            Next::Terminal(t) => panic!("Unexpected ending: {:?}", t.error),
        };
        if kind == ApplyKind::Combat {
            return run;
        }
        driver.apply(&mut run, &action, kind).unwrap();
    }
    panic!("No native combat");
}

#[test]
#[ignore = "requires original Ironclad and AllChar checkpoints"]
fn combat_choice_expanded_model_smoke_uses_hand_and_visible_pile_sources() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for (hero, source, kind, discard, targeted) in [
        (
            CharacterId::Ironclad,
            CardId::SeekerStrike,
            "draw_type",
            false,
            true,
        ),
        (CharacterId::Regent, CardId::Charge, "dive", false, false),
        (CharacterId::Ironclad, CardId::Wish, "draw", false, false),
        (
            CharacterId::Necrobinder,
            CardId::Seance,
            "soul",
            false,
            false,
        ),
        (
            CharacterId::Ironclad,
            CardId::NeowsFury,
            "return",
            true,
            true,
        ),
        (CharacterId::Defect, CardId::Hologram, "return", true, false),
        (CharacterId::Defect, CardId::Dredge, "return", true, false),
        (
            CharacterId::Silent,
            CardId::Nightmare,
            "clone",
            false,
            false,
        ),
        (CharacterId::Silent, CardId::HandTrick, "sly", false, false),
        (
            CharacterId::Necrobinder,
            CardId::SculptingStrike,
            "ethereal",
            false,
            true,
        ),
        (
            CharacterId::Necrobinder,
            CardId::Transfigure,
            "transfigure",
            false,
            false,
        ),
        (
            CharacterId::Defect,
            CardId::Scavenge,
            "exhaust",
            false,
            false,
        ),
        (CharacterId::Regent, CardId::Begone, "strike", false, false),
        (
            CharacterId::Regent,
            CardId::Guards,
            "sacrifice",
            false,
            false,
        ),
        (
            CharacterId::Ironclad,
            CardId::Brand,
            "exhaust",
            false,
            false,
        ),
        (
            CharacterId::Ironclad,
            CardId::Headbutt,
            "put_back",
            true,
            true,
        ),
        (
            CharacterId::Silent,
            CardId::Survivor,
            "discard",
            false,
            false,
        ),
        (CharacterId::Defect, CardId::Hologram, "return", true, false),
        (
            CharacterId::Regent,
            CardId::CosmicIndifference,
            "put_back",
            true,
            false,
        ),
        (
            CharacterId::Necrobinder,
            CardId::Graveblast,
            "return",
            true,
            true,
        ),
        (
            CharacterId::Necrobinder,
            CardId::Snap,
            "retain",
            false,
            true,
        ),
    ] {
        let (mut run, _) = before_play_from(real_opening(hero), source, false, discard);
        eprintln!("{hero:?} {source:?}");
        if source == CardId::Dredge {
            let f = run.combat.as_mut().unwrap();
            let uid = f.player.draw.pop().unwrap();
            f.player.discard.push(uid);
        }
        let (mut raw, mut oracle) = observed_play(&mut run, kind, discard, targeted, 2);
        if source == CardId::SeekerStrike {
            raw["cards"].as_array_mut().unwrap().reverse();
            for (i, c) in raw["cards"].as_array_mut().unwrap().iter_mut().enumerate() {
                c["index"] = json!(i);
            }
        }
        let obs = combat_choice::sanitize(&raw).unwrap();
        let net = models.selected(hero).unwrap();
        let (mut candidate, _, _) = combat_choice::prepare(&obs)
            .unwrap_or_else(|e| panic!("{hero:?} {source:?}: {}", e.message));
        let Next::Decision(expected) = Driver::new(0).peek(&mut oracle) else {
            panic!("missing oracle decision")
        };
        let Next::Decision(actual) = Driver::new(0).peek(&mut candidate) else {
            panic!("missing reconstructed decision")
        };
        assert_eq!(expected.actions, actual.actions);
        assert_eq!(expected.classes, actual.classes);
        let expected_row = model::observed_combat_row(net, &expected, &oracle).unwrap();
        let actual_row = model::observed_combat_row(net, &actual, &candidate).unwrap();
        let differences =
            crate::live::compatibility::different_token_fields(&expected_row, &actual_row);
        assert!(
            expected_row == actual_row,
            "{hero:?} {source:?}: {differences:?}"
        );
        assert_eq!(
            model::forward(net, &expected, &expected_row).unwrap().0,
            model::forward(net, &actual, &actual_row).unwrap().0
        );
        let mut changed = raw;
        changed["current"]["stable_features"] = json!(false);
        assert!(combat_choice::sanitize(&changed).is_err());
    }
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

#[test]
#[ignore = "requires original checkpoints"]
fn combat_choice_generated_model_smoke() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for hero in [
        CharacterId::Ironclad,
        CharacterId::Silent,
        CharacterId::Regent,
        CharacterId::Necrobinder,
        CharacterId::Defect,
    ] {
        let net = models.selected(hero).unwrap();
        for (card, kind, upgraded) in [
            (CardId::Discovery, "generated_free", false),
            (CardId::Quasar, "generated", false),
            (CardId::Quasar, "generated", true),
            (CardId::Splash, "generated_free", false),
            (CardId::Splash, "generated_free", true),
        ] {
            let (mut original, _) = before_play_from(real_opening(hero), card, upgraded, false);
            if card == CardId::Quasar {
                if hero != CharacterId::Regent {
                    continue;
                }
                original.combat.as_mut().unwrap().player.stars = 5;
            }
            let (mut raw, mut oracle) = observed_play(&mut original, kind, false, false, 2);
            raw["cards"].as_array_mut().unwrap().reverse();
            for (i, c) in raw["cards"].as_array_mut().unwrap().iter_mut().enumerate() {
                c["index"] = json!(i);
            }
            check_choice_parity(net, &raw, &mut oracle);
        }
    }
}

fn check_choice_parity(net: &sts2_e2e::net::E2eNet, raw: &Value, oracle: &mut RunManager) {
    let obs = combat_choice::sanitize(raw).unwrap();
    let (mut candidate, _, legal) = combat_choice::prepare(&obs).unwrap();
    if raw["choice_kind"] == "generated_free" || raw["choice_kind"] == "generated" {
        assert_eq!(legal.len(), 4);
    }
    let Next::Decision(expected) = Driver::new(0).peek(oracle) else {
        panic!()
    };
    let Next::Decision(actual) = Driver::new(0).peek(&mut candidate) else {
        panic!()
    };
    assert_eq!(actual.actions, expected.actions);
    assert_eq!(actual.classes, expected.classes);
    let a = model::observed_combat_row(net, &actual, &candidate).unwrap();
    let b = model::observed_combat_row(net, &expected, oracle).unwrap();
    let diff = crate::live::compatibility::different_token_fields(&a, &b);
    assert!(a == b, "source={} fields={diff:?}", raw["source"]["id"]);
    assert_eq!(
        model::forward(net, &actual, &a).unwrap().0,
        model::forward(net, &expected, &b).unwrap().0
    );
    if !matches!(
        raw["choice_kind"].as_str(),
        Some("generated" | "generated_free")
    ) {
        return;
    }
    for key in ["can_confirm", "cards"] {
        let mut bad = raw.clone();
        bad[key] = if key == "cards" {
            json!([])
        } else {
            json!(false)
        };
        assert!(combat_choice::sanitize(&bad).is_err());
    }
}

#[test]
fn potion_choice_preserves_slot_and_visible_options() {
    let _scope = Scope::enter(model::BUILD);
    for id in [
        "POWER_POTION",
        "ATTACK_POTION",
        "SKILL_POTION",
        "COLORLESS_POTION",
    ] {
        let mut before = native_board();
        before["state_id"] = json!(101);
        before["potions"] = json!([{"slot":0,"empty":true},{"slot":1,"id":id,"name":"Potion","empty":false,"usage":"CombatOnly","target_type":"AnyPlayer","requires_target":false,"can_use":true}]);
        before["run_state"]["potions"] = before["potions"].clone();
        before["run_state"]["potion_slot_count"] = json!(2);
        before["available_actions"] = json!(["PLAY", "END_TURN", "POTION"]);
        let obs = native_current::sanitize(&before).unwrap();
        let mut original = engine::reconstruct(&obs).unwrap();
        let _ = original.take_action(RunAction::DrinkPotion {
            potion_slot: 0,
            target: None,
        });
        let (mut raw, _) = observed_pending(
            &original,
            before,
            json!({"kind":"potion","id":id,"slot":1}),
            &[],
            "generated_free",
            2,
        );
        raw["current"]["hand"] = json!(
            raw["before"]["hand"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| &r["instance_id"])
                .collect::<Vec<_>>()
        );
        let obs = combat_choice::sanitize(&raw).unwrap();
        let (run, _, legal) = combat_choice::prepare(&obs).unwrap();
        assert_eq!(legal.len(), 4);
        assert!(run.combat.unwrap().player.potions.is_empty());
        raw["source"]["slot"] = json!(0);
        assert!(combat_choice::sanitize(&raw).is_err());
    }
}

#[test]
fn choice_diagnostic_filters_and_deduplicates_without_reusing_advice() {
    let mut failures = crate::live::diagnostics::AncientFailures::default();
    let mut raw = json!({"advice_for":"combat_choice","choice_screen":"NPlayerHand","source":{"id":"PURITY"},
        "cards":[{"index":0,"id":"BASH","instance_id":88,"future":"secret"}],"selected":[],
        "run_state":{"character":"IRONCLAD","rng":"secret"},"min_select":0,"max_select":3,"state_id":1});
    let mut e = json!({"error":{"code":"combat_choice_observation"}});
    assert!(failures.annotate(&raw, &mut e));
    assert_eq!(e["combat_choice_diagnostic"]["source"], "PURITY");
    assert!(e["observation_id"].is_string());
    assert!(!e.to_string().contains("secret"));
    raw["state_id"] = json!(2);
    assert!(!failures.annotate(&raw, &mut e));
    raw["selected"] = json!([88]);
    assert!(failures.annotate(&raw, &mut e));
}

#[test]
#[ignore = "requires original checkpoints"]
fn combat_choice_duplicate_model_smoke_uses_driver_representative() {
    let _scope = Scope::enter(model::BUILD);
    let mut run = before_play_from(
        real_opening(CharacterId::Silent),
        CardId::Survivor,
        false,
        false,
    )
    .0;
    run.combat.as_mut().unwrap().player.hand.pop();
    let (raw, mut oracle) = observed_play(&mut run, "discard", false, false, 2);
    let Next::Forced(step) = Driver::new(0).peek(&mut oracle) else {
        panic!()
    };
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    let obs = combat_choice::sanitize(&raw).unwrap();
    let result =
        combat_choice::advise(models.selected(CharacterId::Silent).unwrap(), &obs).unwrap();
    assert_eq!(result["status"], "forced");
    let i = result["forced_action_id"].as_u64().unwrap() as usize;
    let (_, rows, legal) = combat_choice::prepare(&obs).unwrap();
    assert_eq!(combat_to_rm(&rows[i]).unwrap(), step.action);
    assert_ne!(
        legal[0]["action"]["instance_id"],
        legal[1]["action"]["instance_id"]
    );
}

#[test]
fn full_manual_choice_stops_before_resolution() {
    let _scope = Scope::enter(model::BUILD);
    let mut run = before_play_from(
        real_opening(CharacterId::Silent),
        CardId::HiddenDaggers,
        false,
        false,
    )
    .0;
    let (mut raw, _) = observed_play(&mut run, "discard", false, false, 2);
    for _ in 0..2 {
        let card = raw["cards"].as_array_mut().unwrap().pop().unwrap();
        raw["selected"]
            .as_array_mut()
            .unwrap()
            .push(card["instance_id"].clone());
    }
    raw["selected_count"] = json!(2);
    assert!(combat_choice::sanitize(&raw).is_err());
    raw["can_confirm"] = json!(true);
    let obs = combat_choice::sanitize(&raw).unwrap();
    let (candidate, _, legal) = combat_choice::prepare(&obs).unwrap();
    assert_eq!(legal.len(), 1);
    assert_eq!(legal[0]["action"]["kind"], "combat_choice_confirm");
    assert!(candidate.combat.unwrap().pending_choice.is_some());
    raw["can_cancel"] = json!(true);
    assert!(combat_choice::sanitize(&raw).is_err());
}

#[test]
#[ignore = "requires original checkpoints"]
fn combat_choice_potion_model_smoke() {
    let _scope = Scope::enter(model::BUILD);
    let net = model::load(&model::default_weights()).unwrap();
    for (id, kind) in [
        ("POWER_POTION", "generated_free"),
        ("ATTACK_POTION", "generated_free"),
        ("SKILL_POTION", "generated_free"),
        ("COLORLESS_POTION", "generated_free"),
        ("GAMBLERS_BREW", "cycle"),
        ("TOUCH_OF_INSANITY", "free"),
        ("DROPLET_OF_PRECOGNITION", "draw_type"),
        ("LIQUID_MEMORIES", "return_free"),
    ] {
        eprintln!("checking {id}");
        let mut template = real_opening(CharacterId::Ironclad);
        if kind == "return_free" {
            let f = template.combat.as_mut().unwrap();
            for _ in 0..3 {
                f.player.discard.push(f.player.hand.pop().unwrap());
            }
        }
        let mut before =
            advisor_experiment::allchar_frame(&template, template.combat.as_ref().unwrap())
                .unwrap();
        before["state_id"] = json!(101);
        before["potions"] = json!([{"slot":0,"empty":true},{"slot":1,"id":id,"name":"Potion","empty":false,"usage":"CombatOnly","target_type":"AnyPlayer","requires_target":false,"can_use":true}]);
        before["run_state"]["potions"] = before["potions"].clone();
        before["run_state"]["potion_slot_count"] = json!(2);
        before["available_actions"] = json!(["PLAY", "END_TURN", "POTION"]);
        let obs = native_current::sanitize(&before).unwrap();
        let mut original = engine::reconstruct(&obs).unwrap();
        let f = original.combat.as_ref().unwrap();
        let mut candidates = Vec::new();
        for (pile, ids) in [
            ("hand", f.player.hand.as_slice()),
            ("draw_pile", f.player.draw.as_slice()),
            ("discard_pile", f.player.discard.as_slice()),
        ] {
            let cards = if pile == "hand" {
                &mut before[pile]
            } else {
                &mut before[pile]["cards"]
            };
            for (r, uid) in cards.as_array_mut().unwrap().iter_mut().zip(ids) {
                r["instance_id"] = json!(u64::from(uid.get()) + 1);
                r["name"] = r["id"].clone();
                candidates.push(r.clone());
            }
        }
        let _ = original.take_action(RunAction::DrinkPotion {
            potion_slot: 0,
            target: None,
        });
        let (mut raw, mut oracle) = observed_pending(
            &original,
            before,
            json!({"kind":"potion","id":id,"slot":1}),
            &candidates,
            kind,
            2,
        );
        if kind == "generated_free" {
            raw["cards"].as_array_mut().unwrap().reverse();
            for (i, c) in raw["cards"].as_array_mut().unwrap().iter_mut().enumerate() {
                c["index"] = json!(i);
            }
        }
        check_choice_parity(&net, &raw, &mut oracle);
    }
}

#[test]
#[ignore = "requires original checkpoints"]
fn combat_choice_trigger_model_smoke() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    let (raw, mut chip) = start_relic(CharacterId::Ironclad, true);
    check_choice_parity(
        models.selected(CharacterId::Ironclad).unwrap(),
        &raw,
        &mut chip,
    );
}
#[test]
#[ignore = "requires original checkpoints"]
fn combat_choice_power_model_smoke() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for (hero, power, id, prompt, kind) in [
        (
            CharacterId::Silent,
            sts2_core::PowerKind::ToolsOfTheTrade,
            "TOOLS_OF_THE_TRADE",
            "TO_DISCARD",
            "discard",
        ),
        (
            CharacterId::Ironclad,
            sts2_core::PowerKind::Tyranny,
            "TYRANNY",
            "TO_EXHAUST",
            "exhaust",
        ),
    ] {
        let mut run = real_opening(hero);
        let f = run.combat.as_mut().unwrap();
        let player = f.player.creature_uid.unwrap();
        sts2_core::card_effects::apply_power_to_creature(f, player, power, 2);
        let _ = run.take_action(RunAction::EndTurn);
        let mut board = run.combat.as_ref().unwrap().clone();
        assert_eq!(board.pending_choice.take().unwrap().min_select, 2);
        // Same visibility profile as compatibility::compare. After enemy
        // damage RunManager retains pre-combat HP until combat exit, whereas
        // the game envelope always reads the current player creature.
        run.run_state.current_hp = board.player.current_hp;
        run.run_state.max_hp = board.player.max_hp;
        let mut before = advisor_experiment::allchar_frame(&run, &board).unwrap();
        before["state_id"] = json!(101);
        let hand = before["hand"].as_array().unwrap().clone();
        let (mut raw, mut oracle) = observed_pending(
            &run,
            before,
            json!({"kind":"power","id":id,"method":"FromHand","prompt":prompt}),
            &hand,
            kind,
            2,
        );
        check_choice_parity(models.selected(hero).unwrap(), &raw, &mut oracle);
        raw["max_select"] = json!(1);
        assert!(combat_choice::sanitize(&raw).is_err());
    }
}

#[test]
#[ignore = "local Defect A6 session and AllChar weights"]
fn a6_pending_reconstruction() {
    let _scope = Scope::enter(model::BUILD);
    let pin = model::Checkpoint::AllChar;
    let net = model::load_checkpoint(pin, &pin.default_weights()).unwrap();
    let events =
        std::fs::read_to_string(super::regression_411::session().join("events.jsonl")).unwrap();
    for (i, prompt) in [(257, 260), (958, 961), (1023, 1024)] {
        let mut before = super::regression_411::capture(i);
        let potion = i == 1023;
        let mut original =
            engine::reconstruct(&native_current::sanitize(&before).unwrap()).unwrap();
        let f = original.combat.as_ref().unwrap();
        let mut ids = std::collections::BTreeMap::new();
        for (uid, row) in f.player.hand.iter().zip(before["hand"].as_array().unwrap()) {
            ids.insert(uid.get(), row["instance_id"].clone());
        }
        let (source, kind, candidates, play) = if potion {
            (
                json!({"kind":"potion","slot":1,"id":"TOUCH_OF_INSANITY"}),
                "free",
                before["hand"].as_array().unwrap().clone(),
                RunAction::DrinkPotion {
                    potion_slot: 1,
                    target: None,
                },
            )
        } else {
            let diag = events
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .find(|e| e["position"]["state_id"] == prompt && e["status"] == "blocked")
                .unwrap();
            let choices = diag["combat_choice_diagnostic"]["options"]
                .as_array()
                .unwrap();
            assert_eq!(choices.len(), f.player.discard.len());
            for (uid, row) in f
                .player
                .discard
                .iter()
                .zip(before["discard_pile"]["cards"].as_array_mut().unwrap())
            {
                let card = sts2_core::card_by_uid(&f.cards, *uid).unwrap();
                let option = &choices[ids.len() - f.player.hand.len()];
                assert_eq!(option["id"], card.card_id.to_python_name());
                assert_eq!(option["upgrade_level"], card.upgrade_level());
                row["instance_id"] = option["instance_id"].clone();
                ids.insert(uid.get(), row["instance_id"].clone());
            }
            let idx = before["hand"]
                .as_array()
                .unwrap()
                .iter()
                .position(|v| v["id"] == "HOLOGRAM")
                .unwrap();
            (
                json!({"id":"HOLOGRAM","instance_id":before["hand"][idx]["instance_id"],"upgrade_level":0,"target_id":null}),
                "return",
                choices
                    .iter()
                    .zip(before["discard_pile"]["cards"].as_array().unwrap())
                    .map(|(choice, card)| {
                        let mut o = choice.clone();
                        o["name"] = card["name"].clone();
                        o
                    })
                    .collect::<Vec<_>>(),
                RunAction::PlayCard {
                    hand_idx: idx,
                    target: None,
                },
            )
        };
        let _ = original.take_action(play);
        let f = original.combat.as_ref().unwrap();
        let mut sim_rows = vec![];
        for opt in &f.pending_choice.as_ref().unwrap().options {
            let uid = opt.card_uid.unwrap().get();
            let mut row = candidates
                .iter()
                .find(|r| r["instance_id"] == ids[&uid])
                .unwrap()
                .clone();
            row["instance_id"] = json!(uid + 1);
            sim_rows.push(row);
        }
        let (mut raw, mut oracle) = observed_pending(&original, before, source, &sim_rows, kind, 2);
        raw["state_id"] = json!(prompt);
        for x in raw["current"]["hand"].as_array_mut().unwrap() {
            *x = ids[&(x.as_u64().unwrap() as u32 - 1)].clone();
        }
        for row in raw["cards"].as_array_mut().unwrap() {
            row["instance_id"] = ids[&(row["instance_id"].as_u64().unwrap() as u32 - 1)].clone();
        }
        if !potion {
            raw["cards"] = json!(candidates);
        }
        eprintln!("checking pending {i}");
        check_choice_parity(&net, &raw, &mut oracle);
    }
}

#[test]
#[ignore = "requires original checkpoints"]
fn hologram_model_smoke() {
    let _scope = Scope::enter(model::BUILD);
    let pin = model::Checkpoint::AllChar;
    let net = model::load_checkpoint(pin, &pin.default_weights()).unwrap();
    for upgraded in [true, false] {
        for extra in 0..=2 {
            let (mut run, _) = before_play_from(
                real_opening(CharacterId::Defect),
                CardId::Hologram,
                upgraded,
                true,
            );
            let f = run.combat.as_mut().unwrap();
            for _ in 0..extra {
                f.player.hand.push(f.player.draw.pop().unwrap());
            }
            let (mut raw, mut oracle) = observed_play(&mut run, "return", true, false, 2);
            check_choice_parity(&net, &raw, &mut oracle);
            raw["cards"][0]["instance_id"] = raw["cards"][1]["instance_id"].clone();
            assert!(
                combat_choice::sanitize(&raw)
                    .and_then(|obs| combat_choice::prepare(&obs))
                    .is_err()
            );
        }
    }
}

#[test]
#[ignore = "requires original checkpoints"]
fn prepared_model_smoke_observed_draw_only() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for upgraded in [false, true] {
        let mut run = before_play_from(
            real_opening(CharacterId::Silent),
            CardId::Prepared,
            upgraded,
            false,
        )
        .0;
        let (raw, mut oracle) = observed_play(&mut run, "discard", false, false, 2);
        check_choice_parity(
            models.selected(CharacterId::Silent).unwrap(),
            &raw,
            &mut oracle,
        );
        for bad in ["missing", "duplicate", "shuffle", "count"] {
            let mut r = raw.clone();
            match bad {
                "missing" => {
                    *r["current"]["hand"]
                        .as_array_mut()
                        .unwrap()
                        .last_mut()
                        .unwrap() = json!(9876543)
                }
                "duplicate" => {
                    r["before"]["draw_pile"]["cards"][0]["instance_id"] =
                        r["before"]["hand"][0]["instance_id"].clone()
                }
                "shuffle" => r["before"]["draw_pile"]["cards"] = json!([]),
                _ => r["current"]["draw_count"] = json!(999),
            }
            assert!(
                combat_choice::sanitize(&r)
                    .and_then(|obs| combat_choice::prepare(&obs))
                    .is_err(),
                "{bad}"
            );
        }
    }
}

#[test]
#[ignore = "local Silent SM-08 captures and checkpoint"]
fn silent_sm08_regressions() {
    let _scope = Scope::enter(model::BUILD);
    let path = std::path::PathBuf::from(std::env::var_os("SPIREMIND_SILENT_SESSION").unwrap());
    let capture = |i: u32| -> Value {
        let f = std::fs::read_dir(path.join("captures"))
            .unwrap()
            .flatten()
            .find(|f| {
                f.file_name()
                    .to_string_lossy()
                    .ends_with(&format!("-{i}.json"))
            })
            .unwrap();
        serde_json::from_slice(&std::fs::read(f.path()).unwrap()).unwrap()
    };
    let pin = model::Checkpoint::AllChar;
    let net = model::load_checkpoint(pin, &pin.default_weights()).unwrap();
    for i in 661..=668 {
        let raw = capture(i);
        let obs = native_current::sanitize(&raw).unwrap();
        engine::advise(&net, &obs).unwrap();
    }
    let mut bad = capture(661);
    let hit = &mut bad["enemies"][0]["intents"][0];
    assert_eq!(hit["damage"], 7);
    hit["damage"] = json!(9);
    hit["total_damage"] = json!(9);
    assert!(
        native_current::sanitize(&bad)
            .and_then(|o| engine::reconstruct(&o))
            .is_err()
    );
    for i in [472, 500, 529, 575, 604] {
        let mut raw = capture(i);
        let obs = combat_choice::sanitize(&raw).unwrap();
        assert_eq!(combat_choice::advise(&net, &obs).unwrap()["status"], "ok");
        raw["current"]["block"] = json!(raw["current"]["block"].as_u64().unwrap() + 1);
        assert!(
            combat_choice::sanitize(&raw)
                .and_then(|o| combat_choice::prepare(&o))
                .is_err()
        );
    }
    let mut grid = capture(428);
    let events = std::fs::read_to_string(path.join("events.jsonl")).unwrap();
    let diag = events
        .lines()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|e| e["position"]["state_id"] == 430 && e["screen_diagnostic"].is_object())
        .unwrap();
    let mut options = vec![];
    for (idx, c) in grid["run_state"]["master_deck"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        if c["id"] == "SPOILS_MAP" {
            continue;
        }
        let mut row = c.clone();
        row["instance_id"] = json!(100 + idx);
        row["index"] = json!(options.len());
        row["deck_index"] = json!(idx);
        row["enabled"] = json!(true);
        options.push(row);
    }
    let counts = |mut v: Vec<String>| {
        v.sort();
        v
    };
    assert_eq!(
        counts(options.iter().map(|r| r["id"].to_string()).collect()),
        counts(
            diag["screen_diagnostic"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .map(Value::to_string)
                .collect()
        )
    );
    grid["run_offers"] = json!(options);
    grid["advice_for"] = json!("run_offer");
    grid["offer_kind"] = json!("transform");
    grid["offer_source"] = json!("SYMBIOTE");
    let obs = crate::live::sanitize_capture(&grid).unwrap();
    assert_eq!(engine::advise(&net, &obs).unwrap()["status"], "ok");
    // Diagnostic-only prompt. Bind the already revealed Strike+ to the
    // matching entry of the pre-action bag. This is not a full live capture.
    let mut before = capture(676);
    let event = events
        .lines()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|e| e["position"]["state_id"] == 677 && e["combat_choice_diagnostic"].is_object())
        .unwrap();
    let mut options = event["combat_choice_diagnostic"]["options"].clone();
    for row in options.as_array_mut().unwrap() {
        row["name"] = row["id"].clone();
    }
    let drawn = options.as_array().unwrap().last().unwrap();
    for (i, row) in before["draw_pile"]["cards"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        row["instance_id"] =
            if row["id"] == drawn["id"] && row["upgrade_level"] == drawn["upgrade_level"] {
                drawn["instance_id"].clone()
            } else {
                json!(1000 + i)
            };
    }
    let mut raw = capture(604);
    for k in ["act", "floor", "run_state", "map"] {
        raw[k] = before[k].clone();
    }
    raw["state_id"] = json!(677);
    raw["source"] = json!({"id":"PREPARED","upgrade_level":0,"instance_id":415,"target_id":null});
    let current = &mut raw["current"];
    for k in ["hp", "energy", "block"] {
        current[k] = before["player"][k].clone();
    }
    for pile in ["draw", "discard", "exhaust"] {
        current[format!("{pile}_count")] = json!(
            before[format!("{pile}_pile")]["cards"]
                .as_array()
                .unwrap()
                .len()
                - usize::from(pile == "draw")
        );
    }
    current["enemies"] = json!(
        before["enemies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| json!({"combat_id":e["combat_id"],"hp":e["hp"],"block":e["block"]}))
            .collect::<Vec<_>>()
    );
    current["hand"] = json!(
        options
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["instance_id"])
            .collect::<Vec<_>>()
    );
    raw["before"] = before;
    raw["cards"] = options;
    let obs = combat_choice::sanitize(&raw).unwrap();
    assert_eq!(combat_choice::advise(&net, &obs).unwrap()["status"], "ok");
}
