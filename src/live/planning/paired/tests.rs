use super::*;
use sts2_core::{MonsterKind, RelicKind};

/// Keep following the old trajectories, including the old source-policy
/// continuation. Evaluate the corrected adapter in shadow on those exact roots.
#[test]
#[ignore = "two full A10 runs with the original AllChar weights"]
fn original_legion_trajectory() {
    let _scope = Scope::enter(BUILD);
    let pin = Checkpoint::AllChar;
    let net = model::load_checkpoint(pin, &pin.default_weights()).unwrap();
    let seed = 672240;
    let cooldown = |cs: &CombatState| {
        cs.relics
            .iter()
            .find(|r| r.kind == RelicKind::PaelsLegion)
            .map(|r| r.counter)
    };
    for (planned, expected) in [(false, (400, 165, 25)), (true, (489, 255, 31))] {
        let arm = Arm {
            planned,
            settings: Profile::Iteration1.settings(),
            diagnose: false,
        };
        let mut rm = env::new_run_for(seed, CharacterId::Silent, 10);
        let mut driver = Driver::new(seed);
        let mut cache = TokCache::new();
        let mut stats = Stats::default();
        let mut restored = 0;
        let mut checked = 0;
        loop {
            let (action, kind) = match driver.peek(&mut rm) {
                Next::Terminal(t) => {
                    eprintln!(
                        "planned={planned} decisions={checked} restored={restored} floor={}",
                        t.floor
                    );
                    assert_eq!((checked, restored, t.floor), expected);
                    assert_eq!(json!(t.outcome), "lost");
                    assert!(stats.blocked.is_empty());
                    break;
                }
                Next::Forced(f) => (f.action, f.kind),
                Next::Decision(d) if d.dtype == dt::COMBAT_TURN => {
                    checked += 1;
                    let cs = rm.combat.as_ref().unwrap();
                    if let Some(counter) = cooldown(cs) {
                        let (root, map) = mapped_root(&net, &rm, &d).unwrap();
                        assert_eq!(map.len(), d.actions.len());
                        assert_eq!(cooldown(&root.fight), Some(counter));
                        let pet = |cs: &CombatState| {
                            cs.creatures
                                .iter()
                                .filter(|p| p.species == Some(MonsterKind::PaelsLegion))
                                .map(|p| (p.current_hp, p.max_hp, p.block))
                                .collect::<Vec<_>>()
                        };
                        assert_eq!(pet(cs).len(), 1);
                        assert_eq!(pet(&root.fight), pet(cs));
                        let mut missing = advisor_experiment::allchar_frame(&rm, cs).unwrap();
                        missing["pets"] = json!([]);
                        let obs = native_current::sanitize(&missing).unwrap();
                        assert_eq!(
                            engine::reconstruct(&obs).err().unwrap().code,
                            "native_current_pet"
                        );
                        restored += 1;
                        let row = model::observed_combat_row(&net, &d, &rm).unwrap();
                        let (logits, _) = model::forward(&net, &d, &row).unwrap();
                        d.class_action(argmax(&logits)).unwrap()
                    } else {
                        choose(&net, &rm, &d, arm, &mut stats).unwrap()
                    }
                }
                Next::Decision(d) => {
                    let (logits, _) = model::infer(&net, &d, &rm, &mut cache).unwrap();
                    d.class_action(argmax(&logits)).unwrap()
                }
            };
            driver.apply(&mut rm, &action, kind).unwrap();
        }
    }
}

#[test]
#[ignore = "original Ironclad and AllChar checkpoints"]
fn all_heroes_plan_model_smoke_on_public_openings() {
    use CharacterId::*;
    let _scope = Scope::enter(BUILD);
    for hero in [Ironclad, Silent, Defect, Regent, Necrobinder] {
        let pin = Checkpoint::for_character(hero);
        let net = model::load_checkpoint(pin, &pin.default_weights()).unwrap();
        let seed = 641120;
        let mut rm = env::new_run_for(seed, hero, 0);
        let mut driver = Driver::new(seed);
        loop {
            let (action, kind) = match driver.peek(&mut rm) {
                Next::Terminal(_) => panic!("missing combat {hero:?}"),
                Next::Decision(d) if d.dtype == dt::COMBAT_TURN => {
                    let (root, map) = mapped_root(&net, &rm, &d).unwrap();
                    let mut indices = map.clone();
                    indices.sort_unstable();
                    assert_eq!(indices, (0..d.actions.len()).collect::<Vec<_>>());
                    let plan = |root: &Root| {
                        json!(
                            search(
                                root,
                                &Budget {
                                    cancelled: &AtomicBool::new(false),
                                    deadline: None
                                },
                                Profile::Conservative.settings()
                            )
                            .unwrap()
                        )
                    };
                    let expected = plan(&root);
                    let mut frame =
                        advisor_experiment::allchar_frame(&rm, rm.combat.as_ref().unwrap())
                            .unwrap();
                    for i in 0..3 {
                        match i {
                            0 => frame["rng"] = json!({"seed":417,"counter":66}),
                            1 => frame["draw_pile"]["cards"]
                                .as_array_mut()
                                .unwrap()
                                .reverse(),
                            _ => frame["enemies"][0]["future_intents"] = json!(["CANARY"]),
                        }
                        let obs = native_current::sanitize(&frame).unwrap();
                        let checked = prepare(&net, &obs).unwrap();
                        assert_eq!(root.priors, checked.priors);
                        assert_eq!(expected, plan(&checked));
                    }
                    break;
                }
                Next::Decision(d) => d.member_action(0).unwrap(),
                Next::Forced(f) => (f.action, f.kind),
            };
            driver.apply(&mut rm, &action, kind).unwrap();
        }
    }
}

#[test]
fn generation_draw_and_choices_stop_on_every_hero() {
    use CharacterId::*;
    use sts2_core::{CardUid, cards::CardId::*};
    let _scope = Scope::enter(BUILD);
    for (hero, special) in [
        (Ironclad, SwordBoomerang),
        (Silent, Backflip),
        (Defect, Coolheaded),
        (Regent, PhotonCut),
        (Necrobinder, GraveWarden),
    ] {
        let seed = 641120;
        let mut rm = env::new_run_for(seed, hero, 0);
        let mut driver = Driver::new(seed);
        loop {
            let (action, kind) = match driver.peek(&mut rm) {
                Next::Terminal(_) => panic!("missing combat {hero:?}"),
                Next::Decision(d) => d.member_action(0).unwrap(),
                Next::Forced(f) => (f.action, f.kind),
            };
            if kind == ApplyKind::Combat {
                break;
            }
            driver.apply(&mut rm, &action, kind).unwrap();
        }
        for (id, stop) in [
            (Discovery, Stop::Unknown),
            (special, Stop::Unknown),
            (TrueGrit, Stop::Choice),
        ] {
            let mut cs = rm.combat.clone().unwrap();
            blindfold::belief_root(&mut cs, 0);
            let mut card = sts2_core::build_card_for_version(id, id == TrueGrit, BUILD).unwrap();
            card.uid = CardUid::new(cs.cards.len() as u32 + 1).unwrap();
            let index = cs.player.hand.len();
            cs.player.hand.push(card.uid);
            cs.cards.push(card);
            let a = legal_actions(&cs)
                .into_iter()
                .find(
                    |a| matches!(a,Action::PlayCard{hand_index,..} if *hand_index as usize==index),
                )
                .unwrap();
            let before = cs.clone();
            assert_eq!(
                advance(&cs, &a).unwrap().unwrap_err(),
                stop,
                "{hero:?} {id:?}"
            );
            assert_eq!(before, cs);
        }
    }
}
