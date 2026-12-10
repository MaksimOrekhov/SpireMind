use serde_json::{Value, json};
use sts2_core::{CharacterId, map::MapPointType, run_manager::RunManager};
use sts2_e2e::{
    build::Scope,
    env::{Driver, Next, new_run_for},
    tokens::TokCache,
};
use sts2_wire::{emit::run_manager as run_wire, graft};

use super::{Context, engine, model, observation};
use crate::live::sim_observation;

fn fixture(character: CharacterId, kind: &str, source: &str) -> (RunManager, Value) {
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
        for (kind, source, dtype) in SCREENS {
            let (mut original, raw) = fixture(character, kind, source);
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
