use serde_json::{Value, json};
use sts2_core::{CharacterId, map::MapPointType, run_manager::RunManager, run_room_gen::AncientId};
use sts2_e2e::{
    build::Scope,
    env::{Driver, Next, new_run_for},
    tokens::TokCache,
};
use sts2_wire::{emit::run_manager as run_wire, graft};

use super::{Context, engine, model, observation};
use crate::live::sim_observation;

fn paperweight(hero: CharacterId, screenshot: bool) -> (RunManager, Value) {
    let mut run = new_run_for(742_090, hero, 1);
    graft::set_neow_offers(&mut run, "WINGED_BOOTS", "LEAD_PAPERWEIGHT", "HEFTY_TABLET").unwrap();
    graft::enter_event(&mut run, "NEOW").unwrap();
    let _ = run.take_action(sts2_core::run_manager::RunAction::EventChoice { idx: 1 });
    assert!(run.card_offer_choose_screen());
    assert!(run.card_offer_can_skip());
    assert_eq!(run.card_reward_options().len(), 2);
    if screenshot {
        // Only the two public offers from the report. The remaining run
        // state is simulator-derived and is not a capture of the player's deck.
        use sts2_core::cards::CardId;
        let cards = [CardId::Restlessness, CardId::JackOfAllTrades]
            .map(|id| sts2_content::cards::spec_index::card_pod_from_id(id, false).unwrap());
        run.debug_open_card_offer(&cards, true, true, None);
    }
    let actions = run_wire::available_actions(&run);
    let mut raw =
        sim_observation::screen(&run, Context::CardReward, actions.as_array().unwrap()).unwrap();
    raw["capabilities"] =
        json!({"spiremind_power_visibility":1,"spiremind_allchar":1,"spiremind_native_current":1});
    raw["surface"] = json!("choose_a_card");
    raw["source"] = json!("FromChooseACardScreen");
    raw["prompt_key"] = json!("TO_OBTAIN");
    raw["source_kind"] = json!("relic");
    raw["source_model"] = json!("LEAD_PAPERWEIGHT");
    raw["combat"] = Value::Null;
    raw["source_upgraded"] = Value::Null;
    raw["source_target_index"] = Value::Null;
    (run, raw)
}

#[test]
fn event_card_choice_is_distinct_from_combat_generation_and_normal_rewards() {
    let _scope = Scope::enter(model::BUILD);
    let (_, raw) = paperweight(CharacterId::Regent, true);
    let project = |b: &Value| observation::sanitize_live(b, Context::CardReward);
    let obs = project(&raw).unwrap();
    assert_eq!(obs.board["surface"], "choose_a_card");
    let mut bare = raw.clone();
    for key in [
        "source",
        "prompt_key",
        "source_kind",
        "source_model",
        "source_upgraded",
        "source_target_index",
    ] {
        bare.as_object_mut().unwrap().remove(key);
    }
    bare["rng"] = json!({"rewards":42});
    assert_eq!(project(&bare).unwrap().board, obs.board);
    bare.as_object_mut().unwrap().remove("surface");
    assert_ne!(project(&bare).unwrap().board, obs.board);
    for (field, bad) in [
        ("combat", json!({})),
        ("current_room", json!("Monster")),
        ("source_kind", json!("potion")),
        ("source_kind", json!("card")),
        ("prompt_key", json!("TO_UPGRADE")),
        ("source_model", json!("UNKNOWN")),
        ("source_target_index", json!(0)),
        ("surface", json!("unknown")),
        ("hand", json!([])),
    ] {
        let mut changed = raw.clone();
        changed[field] = bad;
        assert!(project(&changed).is_err(), "{field}");
    }
    let mut wrong = raw.clone();
    wrong["cards"][1]["index"] = json!(0);
    assert!(project(&wrong).is_err());
    let mut no_skip = raw;
    no_skip["can_skip"] = json!(false);
    let obs = project(&no_skip).unwrap();
    let run = engine::reconstruct(&obs).unwrap();
    assert_eq!(engine::checked_actions(&obs, &run).unwrap().1.len(), 2);
}

#[test]
#[ignore = "requires both pinned original weights"]
fn paperweight_model_smoke_uses_the_native_choose_screen_with_skip() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for &hero in sts2_e2e::env::characters_for(model::BUILD) {
        let net = models.selected(hero).unwrap();
        for screenshot in [false, true] {
            let (mut original, mut raw) = paperweight(hero, screenshot);
            if screenshot {
                raw["map"]["current"] = Value::Null;
                raw["cards"][0]["name"] = json!("Неугомонность");
                raw["cards"][1]["name"] = json!("Мастер на все руки");
            }
            let obs = observation::sanitize_live(&raw, Context::CardReward).unwrap();
            let mut candidate = engine::reconstruct(&obs).unwrap();
            assert!(candidate.card_offer_choose_screen());
            let (rows, mapped) = engine::checked_actions(&obs, &candidate).unwrap();
            assert_eq!(rows, run_wire::available_actions(&original));
            assert_eq!(mapped.len(), 3);
            for c in raw["cards"].as_array().unwrap() {
                assert!(mapped.iter().any(|m| m["action"]["id"] == c["id"]
                    && m["action"]["offer_index"] == c["index"]
                    && m["action"]["name"] == c["name"]));
            }
            assert!(mapped.iter().any(|m| m["action"]["kind"] == "skip"));
            let Next::Decision(expected) = Driver::new(0).peek(&mut original) else {
                panic!("missing choice")
            };
            let actual = engine::checked_decision(&obs, &mut candidate, &rows).unwrap();
            assert_eq!(actual.actions, expected.actions);
            assert_eq!(actual.classes, expected.classes);
            assert_eq!(actual.members, expected.members);
            let a = model::policy_tokens(net, &actual, &candidate, &mut TokCache::new()).unwrap();
            let b = model::policy_tokens(net, &expected, &original, &mut TokCache::new()).unwrap();
            assert!(a == b, "{hero:?} screenshot={screenshot}");
            assert_eq!(
                model::forward(net, &actual, &a.into()).unwrap().0,
                model::forward(net, &expected, &b.into()).unwrap().0
            );
            assert_eq!(engine::advise(net, &obs).unwrap()["status"], "ok");
        }
    }
}

fn fixture(character: CharacterId, kind: &str, source: &str) -> (RunManager, Value) {
    if source == "ancient" || source == "NEOW" {
        return ancient_fixture(
            character,
            if source == "NEOW" {
                AncientId::Neow
            } else {
                AncientId::Pael
            },
            if source == "NEOW" { 1 } else { 2 },
        );
    }
    legacy_fixture(character, kind, source)
}

fn legacy_fixture(character: CharacterId, kind: &str, source: &str) -> (RunManager, Value) {
    let mut run = new_run_for(742_090, character, 0);
    run.debug_park_at_act_entrance(1, 0).unwrap();
    let map = run.run_state.current_act_map.as_ref().unwrap();
    let coord = map
        .grid
        .values()
        .map(|&i| map.point(i))
        .find(|p| {
            p.point_type
                == if kind == "neow" {
                    MapPointType::Ancient
                } else {
                    MapPointType::Monster
                }
        })
        .unwrap()
        .coord;
    let floor = if kind == "neow" { 0 } else { coord.row + 1 };
    if kind != "neow" {
        run.debug_place_on_map(1, coord, vec![coord], floor, floor)
            .unwrap();
    }
    let row = |index: usize, id: Value| {
        json!({"index":index,"id":id,"instance_id":index+21,
        "name":format!("option {index}"),"enabled":true,"lethal":false})
    };
    let rows = match kind {
        "relic" => ["BAG_OF_MARBLES", "ANCHOR", "HAPPY_FLOWER"].into_iter()
            .enumerate().map(|(i,id)| row(i,json!(id))).collect::<Vec<_>>(),
        "neow" => ["ARCANE_SCROLL", "GOLDEN_PEARL", "CURSED_PEARL"].into_iter()
            .enumerate().map(|(i,id)| row(i,json!(id))).collect(),
        "bundle" => [
            json!([{"id":"STRIKE_IRONCLAD","upgrade_level":0},{"id":"DEFEND_IRONCLAD","upgrade_level":0}]),
            json!([{"id":"BASH","upgrade_level":0}]),
        ].into_iter().enumerate().map(|(i,cards)| {
            let mut r = row(i,Value::Null);
            r["cards"] = cards;
            r
        }).collect(),
        "potion_swap" => {
            let all = ["FIRE_POTION", "STRENGTH_POTION", "BLOCK_POTION"];
            let potions = (0..run.run_state.potion_belt_cap())
                .map(|index| all[index % all.len()].to_owned()).collect::<Vec<_>>();
            graft::set_potion_state(&mut run, &potions, &[]).unwrap();
            std::iter::once(Value::Null).chain(potions.iter().map(|id| json!(id))).enumerate()
                .map(|(i,id)| {
                    let mut r = row(i,id);
                    r["slot"] = if i == 0 { Value::Null } else { json!(i-1) };
                    r
                }).collect()
        }
        _ => unreachable!(),
    };
    let mut raw = sim_observation::screen(&run, Context::Map, &[]).unwrap();
    raw.as_object_mut().unwrap().remove("nodes");
    raw["advice_for"] = json!("run_offer");
    raw["capabilities"] = json!({"spiremind_run_offer":1,"spiremind_native_current":1,
        "spiremind_power_visibility":1,"spiremind_allchar":1});
    raw["offer_kind"] = json!(kind);
    raw["offer_source"] = json!(source);
    raw["run_offers"] = json!(rows);
    if kind == "potion_swap" {
        raw["offered_potion"] = json!("DEXTERITY_POTION");
    }
    match kind {
        "relic" => graft::open_boss_relic(
            &mut run,
            &[
                "BAG_OF_MARBLES".into(),
                "ANCHOR".into(),
                "HAPPY_FLOWER".into(),
            ],
        )
        .unwrap(),
        "neow" => {
            graft::set_neow_offers(&mut run, "ARCANE_SCROLL", "GOLDEN_PEARL", "CURSED_PEARL")
                .unwrap();
            graft::enter_event(&mut run, "NEOW").unwrap();
        }
        "bundle" => {
            run.debug_open_card_offer(
                &[],
                true,
                false,
                Some(vec![
                    vec![
                        sts2_core::cards::CardId::StrikeIronclad,
                        sts2_core::cards::CardId::DefendIronclad,
                    ],
                    vec![sts2_core::cards::CardId::Bash],
                ]),
            );
        }
        "potion_swap" => graft::queue_potion_swap(&mut run, "DEXTERITY_POTION").unwrap(),
        _ => unreachable!(),
    }
    (run, raw)
}

fn ancient_fixture(hero: CharacterId, a: AncientId, act: u8) -> (RunManager, Value) {
    let mut run = new_run_for(742_090, hero, 1);
    let neow = a == AncientId::Neow;
    run.debug_park_at_act_entrance(act, i32::from(act - 1) * 17)
        .unwrap();
    let ids: Vec<String> = if neow {
        let o = sts2_core::neow_offers::roll_neow_offers_for(
            model::BUILD,
            &mut sts2_core::DotNetRng::new(73),
        );
        [o.positive_1, o.positive_2, o.cursed]
            .iter()
            .map(|r| r.snake_case_id().to_owned())
            .collect()
    } else {
        let mut state = run.run_state.clone();
        state.act_index = act - 1;
        state.generated_rooms[usize::from(act - 1)].ancient = Some(a);
        state
            .roll_boss_relic_offers()
            .iter()
            .map(|r| r.to_python_name().to_owned())
            .collect()
    };
    assert_eq!(ids.len(), 3);
    let mut raw = sim_observation::screen(&run, Context::Map, &[]).unwrap();
    raw.as_object_mut().unwrap().remove("nodes");
    raw["advice_for"] = json!("run_offer");
    raw["current_room"] = json!("Event");
    raw["ancient_id"] = json!(a.entry());
    raw["capabilities"] = json!({"spiremind_run_offer":1,"spiremind_native_current":1,"spiremind_power_visibility":1,"spiremind_allchar":1});
    raw["offer_source"] = json!(if neow { "NEOW" } else { "ancient" });
    raw["offer_kind"] = json!(if neow { "neow" } else { "relic" });
    raw["run_offers"]=json!(ids.iter().enumerate().map(|(i,id)|json!({"index":i,"instance_id":500+i,"enabled":true,"lethal":false,"id":id,"name":id})).collect::<Vec<_>>());
    if neow {
        graft::set_neow_offers(&mut run, &ids[0], &ids[1], &ids[2]).unwrap();
        graft::enter_event(&mut run, "NEOW").unwrap();
    } else {
        graft::open_boss_relic(&mut run, &ids).unwrap();
    }
    (run, raw)
}

fn grid(hero: CharacterId, upgrade: bool) -> (RunManager, Value) {
    let (_, mut raw) = ancient_fixture(hero, AncientId::Neow, 1);
    // Follow the simulator's real on-obtain hook. No synthetic deck queue
    // on the reference side, and no second payment on the reconstructed side.
    let mut original = new_run_for(742_090, hero, 1);
    graft::set_neow_offers(
        &mut original,
        "POMANDER",
        "PRECISE_SCISSORS",
        "CURSED_PEARL",
    )
    .unwrap();
    graft::enter_event(&mut original, "NEOW").unwrap();
    let _ = original.take_action(sts2_core::run_manager::RunAction::EventChoice {
        idx: usize::from(!upgrade),
    });
    let current = sim_observation::screen(&original, Context::Map, &[]).unwrap();
    for key in ["current_room", "run_state", "floor", "map"] {
        raw[key] = current[key].clone();
    }
    let order = if upgrade {
        assert_eq!(original.run_state.pending_deck_upgrades, 1);
        original
            .run_state
            .master_deck
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.is_upgradable().then_some(i))
            .collect()
    } else {
        assert_eq!(original.run_state.pending_deck_removals, 1);
        original.run_state.removal_offer_order()
    };
    raw["offer_source"] = json!("ancient_grid");
    raw["offer_kind"] = json!(if upgrade {
        "ancient_upgrade"
    } else {
        "ancient_remove"
    });
    raw["run_offers"] = json!(
        order
            .iter()
            .rev()
            .enumerate()
            .map(|(i, &slot)| {
                let mut row = raw["run_state"]["master_deck"][slot].clone();
                row["name"] = row["id"].clone();
                row["instance_id"] = json!(100 + slot);
                row["index"] = json!(i);
                row["deck_index"] = json!(slot);
                row["enabled"] = json!(true);
                row
            })
            .collect::<Vec<_>>()
    );
    (original, raw)
}

#[test]
fn ancient_grid_checks_deck_and_redacts_duplicate_diagnostics() {
    let _scope = Scope::enter(model::BUILD);
    for upgrade in [true, false] {
        let (_, mut raw) = grid(CharacterId::Regent, upgrade);
        let check = |v: &Value| {
            let obs = observation::sanitize_live(v, Context::RunOffer)?;
            let run = engine::reconstruct(&obs)?;
            engine::checked_actions(&obs, &run)
        };
        assert!(check(&raw).is_ok());
        raw["run_offers"][0]["deck_index"] = raw["run_offers"][1]["deck_index"].clone();
        assert!(check(&raw).is_err());
        let mut failures = crate::live::diagnostics::AncientFailures::default();
        let mut e = json!({"error":{"code":"blocked"}});
        raw["run_offers"][0]["name"] = json!("SECRET");
        assert!(failures.annotate(&raw, &mut e));
        assert!(!e.to_string().contains("SECRET"));
        assert!(e["observation_id"].is_string());
        raw["state_id"] = json!(12);
        assert!(!failures.annotate(&raw, &mut e));
        raw["run_offers"][0]["enabled"] = json!(false);
        assert!(failures.annotate(&raw, &mut e));
    }
}

fn ancients() -> [(AncientId, u8); 9] {
    use AncientId::*;
    [
        (Neow, 1),
        (Pael, 2),
        (Tezcatara, 2),
        (Orobas, 2),
        (Darv, 2),
        (Darv, 3),
        (Tanx, 3),
        (Vakuu, 3),
        (Nonupeipe, 3),
    ]
}

#[test]
fn old_anonymous_ancient_offers_are_replay_only() {
    let _scope = Scope::enter(model::BUILD);
    for (kind, source) in [("neow", "NEOW"), ("relic", "ancient")] {
        let (reference, raw) = legacy_fixture(CharacterId::Ironclad, kind, source);
        assert!(observation::sanitize_live(&raw, Context::RunOffer).is_err());
        let obs = observation::sanitize(&raw, Context::RunOffer).unwrap();
        let candidate = engine::reconstruct(&obs).unwrap();
        assert_eq!(
            engine::checked_actions(&obs, &candidate).unwrap().0,
            run_wire::available_actions(&reference)
        );
    }
}

#[test]
fn ancient_witness_matches_native_and_rejects_bad_offers() {
    let _scope = Scope::enter(model::BUILD);
    for (a, act) in ancients() {
        let (_, raw) = ancient_fixture(CharacterId::Ironclad, a, act);
        let check = |v: &Value| {
            observation::sanitize_live(v, Context::RunOffer).and_then(|o| engine::reconstruct(&o))
        };
        check(&raw).unwrap_or_else(|e| panic!("{a:?}: {}", e.message));
        for (key, value) in [
            ("ancient_id", json!("UNKNOWN")),
            (
                "ancient_id",
                json!(if act == 2 { "VAKUU" } else { "OROBAS" }),
            ),
            ("current_room", json!("Shop")),
            ("act", json!(0)),
        ] {
            let mut bad = raw.clone();
            bad[key] = value;
            assert!(check(&bad).is_err());
        }
        for (key, value) in [
            ("id", json!("BAG_OF_MARBLES")),
            ("enabled", json!(false)),
            ("lethal", json!(true)),
            ("instance_id", json!(501)),
        ] {
            let mut bad = raw.clone();
            bad["run_offers"][0][key] = value;
            assert!(check(&bad).is_err());
        }
    }
}

const SCREENS: [(&str, &str, u8); 5] = [
    ("relic", "boss", sts2_e2e::contracts::dt::BOSS_RELIC),
    ("relic", "ancient", sts2_e2e::contracts::dt::BOSS_RELIC),
    ("neow", "NEOW", sts2_e2e::contracts::dt::NEOW),
    ("bundle", "bundle", sts2_e2e::contracts::dt::CARD_BUNDLE),
    (
        "potion_swap",
        "reward",
        sts2_e2e::contracts::dt::POTION_SWAP,
    ),
];

#[test]
fn run_offer_checks_complete_instances_and_belt() {
    let _scope = Scope::enter(model::BUILD);
    for (kind, source, dtype) in SCREENS {
        let (original, raw) = fixture(CharacterId::Ironclad, kind, source);
        let obs = observation::sanitize_live(&raw, Context::RunOffer).unwrap();
        let mut candidate =
            engine::reconstruct(&obs).unwrap_or_else(|e| panic!("{kind}: {}", e.message));
        let (legal, mapped) = engine::checked_actions(&obs, &candidate)
            .unwrap_or_else(|e| panic!("{kind}: {}", e.message));
        assert_eq!(legal, run_wire::available_actions(&original), "{kind}");
        assert_eq!(
            engine::checked_decision(&obs, &mut candidate, &legal)
                .unwrap()
                .dtype,
            dtype
        );
        assert!(!mapped.is_empty());
        let mut disabled = raw.clone();
        disabled["run_offers"][0]["enabled"] = json!(false);
        assert!(observation::sanitize_live(&disabled, Context::RunOffer).is_err());
        let mut hidden = raw.clone();
        hidden["rng"] = json!({"seed":5265});
        hidden["run_offers"][0]["future_contents"] = json!(["SECRET"]);
        assert_eq!(
            observation::sanitize_live(&hidden, Context::RunOffer)
                .unwrap()
                .board,
            obs.board
        );
    }
    let (_, mut raw) = fixture(CharacterId::Ironclad, "potion_swap", "reward");
    raw["run_offers"][1]["id"] = json!("DEXTERITY_POTION");
    assert!(observation::sanitize_live(&raw, Context::RunOffer).is_err());
}

#[test]
#[ignore = "requires both pinned original weights"]
fn run_offer_model_smoke_uses_the_native_decision_for_all_heroes() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for &character in sts2_e2e::env::characters_for(model::BUILD) {
        let net = models.selected(character).unwrap();
        let ordinary = SCREENS
            .into_iter()
            .map(|(kind, source, dtype)| (kind, source, dtype, fixture(character, kind, source)));
        let extra = ancients().into_iter().map(|(a, act)| {
            (
                a.entry(),
                "entrance",
                if act == 1 {
                    sts2_e2e::contracts::dt::NEOW
                } else {
                    sts2_e2e::contracts::dt::BOSS_RELIC
                },
                ancient_fixture(character, a, act),
            )
        });
        for (kind, source, dtype, (mut original, raw)) in ordinary.chain(extra).chain([
            (
                "upgrade",
                "grid",
                sts2_e2e::contracts::dt::CARD_UPGRADE,
                grid(character, true),
            ),
            (
                "remove",
                "grid",
                sts2_e2e::contracts::dt::CARD_REMOVE,
                grid(character, false),
            ),
        ]) {
            eprintln!("{character:?} {kind} {source}");
            let obs = observation::sanitize_live(&raw, Context::RunOffer).unwrap();
            let mut candidate = engine::reconstruct(&obs).unwrap();
            let expected = Driver::new(0).peek(&mut original);
            let actual = Driver::new(0).peek(&mut candidate);
            let (Next::Decision(expected), Next::Decision(actual)) = (expected, actual) else {
                panic!("{character:?}: missing native {kind} decision");
            };
            assert_eq!(actual.dtype, dtype);
            assert_eq!(actual.actions, expected.actions);
            assert_eq!(actual.classes, expected.classes);
            let expected_row =
                model::policy_tokens(net, &expected, &original, &mut TokCache::new()).unwrap();
            let actual_row =
                model::policy_tokens(net, &actual, &candidate, &mut TokCache::new()).unwrap();
            let expected_policy = expected_row.into();
            let actual_policy = actual_row.into();
            let differences = crate::live::compatibility::different_token_fields(
                &expected_policy,
                &actual_policy,
            );
            assert!(
                expected_policy == actual_policy,
                "{character:?} {kind} {source}: {differences:?}"
            );
            assert_eq!(
                model::forward(net, &expected, &expected_policy).unwrap().0,
                model::forward(net, &actual, &actual_policy).unwrap().0
            );
            assert_eq!(engine::advise(net, &obs).unwrap()["status"], "ok");
        }
    }
}

#[test]
#[ignore = "requires original checkpoints"]
fn event_grid_model_smoke() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for &hero in sts2_e2e::env::characters_for(model::BUILD) {
        let net = models.selected(hero).unwrap();
        for kind in ["sharp", "nimble", "swift", "gorge", "partial", "transform"] {
            let (_, mut raw) = legacy_fixture(hero, "bundle", "bundle");
            raw["current_room"] = json!("Event");
            let grant = matches!(kind, "gorge" | "partial");
            let partial = kind == "partial";
            raw["offer_source"] = json!(if kind == "transform" {
                "SYMBIOTE"
            } else if grant {
                "ROOM_FULL_OF_CHEESE"
            } else {
                "SELF_HELP_BOOK"
            });
            raw["offer_kind"] = json!(if grant { "gorge" } else { kind });
            let mut original = engine::reconstruct(
                &observation::sanitize(
                    &{
                        let mut map = raw.clone();
                        map["advice_for"] = json!("map_select");
                        map["nodes"] = json!([]);
                        map
                    },
                    Context::Map,
                )
                .unwrap(),
            )
            .unwrap();
            if grant {
                let ids = [
                    "TURBO",
                    "COLD_SNAP",
                    "BEAM_CELL",
                    "COLD_SNAP",
                    "CHARGE_BATTERY",
                    "SWEEPING_BEAM",
                    "BARRAGE",
                    "HOLOGRAM",
                ];
                raw["run_offers"]=json!(ids.iter().enumerate().map(|(i,id)|json!({"index":i,"instance_id":100+i,"name":id,"id":id,"enabled":true,"upgrade_level":0,"picked":partial && i==1})).collect::<Vec<_>>());
                graft::queue_card_grant(&mut original, &json!(ids), 2, 2).unwrap();
                if partial {
                    sts2_e2e::env::take_run_action(
                        &mut original,
                        &json!({"action":"grant_deck_card","idx":1}),
                    )
                    .unwrap();
                }
            } else {
                let ty = match kind {
                    "sharp" => "Attack",
                    "nimble" => "Skill",
                    _ => "Power",
                };
                {
                    let specs = match kind {
                        "sharp" => json!(["STRIKE_DEFECT", "BEAM_CELL", "COLD_SNAP"]),
                        "nimble" => json!(["DEFEND_DEFECT", "HOLOGRAM", "CHARGE_BATTERY"]),
                        _ => json!(["ECHO_FORM", "SUBROUTINE", "LIGHTNING_ROD"]),
                    };
                    graft::set_master_deck(&mut original, &specs).unwrap();
                    raw["run_state"]["master_deck"] =
                        sim_observation::screen(&original, Context::Map, &[]).unwrap()["run_state"]
                            ["master_deck"]
                            .clone();
                }
                let slots = if kind == "transform" {
                    original.debug_queue_deck_transforms(1, false);
                    original.transform_eligible_deck_indices()
                } else {
                    graft::queue_deck_enchant_of_types(
                        &mut original,
                        &kind.to_uppercase(),
                        2,
                        false,
                        1,
                        Some(ty),
                        None,
                    )
                    .unwrap();
                    original.enchant_eligible_deck_indices()
                };
                assert!(slots.len() > 1);
                raw["run_offers"] = json!(
                    slots
                        .into_iter()
                        .rev()
                        .enumerate()
                        .map(|(i, slot)| {
                            let mut row = raw["run_state"]["master_deck"][slot].clone();
                            row["name"] = row["id"].clone();
                            row["index"] = json!(i);
                            row["instance_id"] = json!(100 + slot);
                            row["enabled"] = json!(true);
                            row["deck_index"] = json!(slot);
                            row
                        })
                        .collect::<Vec<_>>()
                );
            }
            eprintln!("{hero:?} grid {kind}");
            let obs = observation::sanitize_live(&raw, Context::RunOffer).unwrap();
            let mut candidate = engine::reconstruct(&obs).unwrap();
            let (rows, mapped) = engine::checked_actions(&obs, &candidate).unwrap();
            if partial {
                assert_eq!(mapped.len(), 7);
                assert!(mapped.iter().all(|r| r["action"]["instance_id"] != 101));
            }
            let actual = engine::checked_decision(&obs, &mut candidate, &rows).unwrap();
            let mut driver = Driver::new(0);
            driver.set_grant_picked(i64::from(partial));
            let Next::Decision(expected) = driver.peek(&mut original) else {
                panic!()
            };
            assert_eq!(expected.actions, actual.actions);
            assert_eq!(expected.classes, actual.classes);
            let a = model::policy_tokens(net, &actual, &candidate, &mut TokCache::new())
                .unwrap()
                .into();
            let b = model::policy_tokens(net, &expected, &original, &mut TokCache::new())
                .unwrap()
                .into();
            assert!(a == b);
            assert_eq!(
                model::forward(net, &actual, &a).unwrap().0,
                model::forward(net, &expected, &b).unwrap().0
            );
            raw["run_offers"][0]["enabled"] = json!(false);
            assert!(observation::sanitize_live(&raw, Context::RunOffer).is_err());
        }
    }
}

#[test]
fn treasure_requires_one_visible_relic_without_a_skip() {
    let _scope = Scope::enter(model::BUILD);
    let (_, mut raw) = legacy_fixture(CharacterId::Defect, "bundle", "bundle");
    raw["offer_source"] = json!("treasure");
    raw["offer_kind"] = json!("chest");
    raw["current_room"] = json!("Treasure");
    raw["run_offers"] = json!([{"id":"ANCHOR","name":"Anchor","index":0,"instance_id":33,"enabled":true,"can_skip":false}]);
    let obs = observation::sanitize_live(&raw, Context::RunOffer).unwrap();
    assert_eq!(
        crate::live::rewards::chest(&obs.board).unwrap()["instance_id"],
        33
    );
    for (field, v) in [
        ("can_skip", json!(true)),
        ("enabled", json!(false)),
        ("id", json!("NOT_A_RELIC")),
        ("index", json!(3)),
    ] {
        let mut bad = raw.clone();
        bad["run_offers"][0][field] = v;
        assert!(observation::sanitize_live(&bad, Context::RunOffer).is_err());
    }
    raw["run_offers"].as_array_mut().unwrap().push(json!({}));
    assert!(observation::sanitize_live(&raw, Context::RunOffer).is_err());
}

#[test]
fn selector_blockers_are_deduplicated_without_exporting_raw_cards() {
    let mut failures = crate::live::diagnostics::AncientFailures::default();
    let mut raw = json!({"advice_for":"card_select","screen":"NDeckEnchantSelectScreen","cards":[{"id":"BASH","future":"private"}],"act":3,"floor":37});
    let mut event = json!({"error":{"code":"unsupported_state"}});
    assert!(failures.annotate(&raw, &mut event));
    assert_eq!(event["screen_diagnostic"]["options"][0], "BASH");
    assert!(!event.to_string().contains("private"));
    raw["state_id"] = json!(500);
    assert!(!failures.annotate(&raw, &mut event));
    raw["cards"][0]["id"] = json!("BEAM_CELL");
    assert!(failures.annotate(&raw, &mut event));
}
