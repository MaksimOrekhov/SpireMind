use serde_json::{Value, json};
use sts2_core::{
    CharacterId,
    map::MapPointType,
    run_manager::{RunAction, RunManager},
};
use sts2_e2e::{
    build::Scope,
    env::{Driver, Next, new_run_for},
    tokens::TokCache,
};
use sts2_wire::{emit::run_manager as run_wire, graft};

use super::{Context, engine, hud, model, observation};
use crate::live::sim_observation;

const NEST: &str = "BYRDONIS_NEST";
const BEACON: &str = "DROWNING_BEACON";
const LANTERN: &str = "THE_LANTERN_KEY";
const KEEP: &str = "THE_LANTERN_KEY.pages.INITIAL.options.KEEP_THE_KEY.title";

fn native_event(hero: CharacterId, id: &str) -> RunManager {
    let mut run = new_run_for(742_090, hero, 0);
    run.debug_park_at_act_entrance(1, 0).unwrap();
    let map = run.run_state.current_act_map.as_ref().unwrap();
    let coord = map
        .grid
        .values()
        .map(|&i| map.point(i))
        .find(|p| p.point_type == MapPointType::Unknown)
        .unwrap()
        .coord;
    run.debug_place_on_map(1, coord, vec![coord], coord.row + 1, coord.row + 1)
        .unwrap();
    graft::enter_event(&mut run, id).unwrap();
    run
}

fn frame(run: &RunManager, id: &str, later: bool) -> Value {
    let mut raw = sim_observation::screen(run, Context::Map, &[]).unwrap();
    raw.as_object_mut().unwrap().remove("nodes");
    raw["advice_for"] = json!("event");
    raw["capabilities"] = json!({"spiremind_event":1,"spiremind_native_current":1,
        "spiremind_power_visibility":1,"spiremind_allchar":1});
    raw["event_id"] = json!(id);
    let (page, options) = match (id, later) {
        (NEST, false) => (
            "INITIAL",
            vec![
                ("EAT", json!({"MaxHp":7})),
                ("TAKE", json!({"Card":"BYRDONIS_EGG"})),
            ],
        ),
        (BEACON, false) => (
            "INITIAL",
            vec![
                ("BOTTLE", json!({"Potion":"GLOWWATER_POTION"})),
                ("CLIMB", json!({"HpLoss":13,"Relic":"FRESNEL_LENS"})),
            ],
        ),
        (LANTERN, false) => (
            "INITIAL",
            vec![
                ("RETURN_THE_KEY", json!({"Gold":100})),
                ("KEEP_THE_KEY", json!({})),
            ],
        ),
        (LANTERN, true) => ("KEEP_THE_KEY", vec![("FIGHT", json!({}))]),
        _ => unreachable!(),
    };
    raw["event_page"] = json!(format!("{id}.pages.{page}.description"));
    raw["event_trail"] = if later { json!([KEEP]) } else { json!([]) };
    raw["event_options"] = json!(
        options
            .into_iter()
            .enumerate()
            .rev()
            .enumerate()
            .map(
                |(index, (slot, (option, terms)))| json!({"index":index,"slot":slot,
            "key":format!("{id}.pages.{page}.options.{option}"),"name": option,
            "instance_id": 100+slot,"enabled": true,"lethal":false,"terms":terms})
            )
            .collect::<Vec<_>>()
    );
    raw
}

#[test]
fn event_requires_exact_page_history_and_visible_options() {
    let _scope = Scope::enter(model::BUILD);
    let mut run = native_event(CharacterId::Ironclad, LANTERN);
    let initial = run_wire::event_option_infos(&run);
    let slot = initial
        .as_array()
        .unwrap()
        .iter()
        .position(|o| o["option_id"] == "keep_key")
        .unwrap();
    let _ = run.take_action(RunAction::EventChoice { idx: slot });
    let raw = frame(&run, LANTERN, true);
    let obs = observation::sanitize_live(&raw, Context::Event).unwrap();
    let rebuilt = engine::reconstruct(&obs).unwrap();
    let (rows, actions) = engine::checked_actions(&obs, &rebuilt).unwrap();
    assert_eq!(rows, run_wire::available_actions(&run));
    assert_eq!(actions.len(), 1);
    assert!(
        actions[0]["action"]["id"]
            .as_str()
            .unwrap()
            .ends_with(".FIGHT")
    );
    for (field, value) in [
        ("event_trail", json!([])),
        (
            "event_page",
            json!("THE_LANTERN_KEY.pages.UNSEEN.description"),
        ),
    ] {
        let mut bad = raw.clone();
        bad[field] = value;
        assert!(observation::sanitize_live(&bad, Context::Event).is_err());
    }
}

#[test]
fn event_rejects_mismatched_offer_terms_and_cannot_relabel_an_equal_cost() {
    let _scope = Scope::enter(model::BUILD);
    let run = native_event(CharacterId::Ironclad, BEACON);
    let raw = frame(&run, BEACON, false);
    for (field, value) in [
        ("terms", json!({"HpLoss":12,"Relic":"FRESNEL_LENS"})),
        ("key", json!("DROWNING_BEACON.pages.INITIAL.options.BOTTLE")),
        ("slot", json!(3)),
        ("enabled", json!(false)),
        ("lethal", json!(true)),
    ] {
        let mut changed = raw.clone();
        changed["event_options"][0][field] = value;
        let obs = observation::sanitize_live(&changed, Context::Event).unwrap();
        let rebuilt = engine::reconstruct(&obs).unwrap();
        assert!(engine::checked_actions(&obs, &rebuilt).is_err(), "{field}");
    }
    let mut hidden = raw.clone();
    hidden["event_options"][0]["terms"]["future_gold"] = json!(999);
    assert!(observation::sanitize_live(&hidden, Context::Event).is_err());
}

#[test]
#[ignore = "requires both pinned original weights"]
fn event_model_smoke_all_heroes_match_exact_native_pages() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for &hero in sts2_e2e::env::characters_for(model::BUILD) {
        let net = models.selected(hero).unwrap();
        for id in [NEST, BEACON, LANTERN] {
            let mut original = native_event(hero, id);
            let raw = frame(&original, id, false);
            let obs = observation::sanitize_live(&raw, Context::Event).unwrap();
            let mut rebuilt = engine::reconstruct(&obs).unwrap();
            let (rows, actions) = engine::checked_actions(&obs, &rebuilt)
                .unwrap_or_else(|e| panic!("{hero:?} {id}: {}", e.message));
            let found = engine::checked_decision(&obs, &mut rebuilt, &rows).unwrap();
            let Next::Decision(expected) = Driver::new(0).peek(&mut original) else {
                panic!("{id}");
            };
            assert_eq!(found.classes, expected.classes);
            assert_eq!(found.members, expected.members);
            let live_row =
                model::policy_tokens(net, &found, &rebuilt, &mut TokCache::new()).unwrap();
            let expected_row =
                model::policy_tokens(net, &expected, &original, &mut TokCache::new()).unwrap();
            assert!(live_row == expected_row, "{hero:?} {id} token parity");
            let (want, _) = model::forward(net, &expected, &expected_row.into()).unwrap();
            let (got, _) = model::forward(net, &found, &live_row.into()).unwrap();
            assert_eq!(got, want);
            let mut future = raw.clone();
            future["seed"] = json!("NOT_THE_SAME");
            future["rng"] = json!({"event":99});
            future["event_options"][0]["future_reward"] = json!("DONT_USE");
            let masked = observation::sanitize_live(&future, Context::Event).unwrap();
            assert_eq!(obs.board, masked.board);
            let mut result = engine::advise(net, &masked).unwrap();
            assert_eq!(result["legal_actions"], json!(actions));
            result["context"] = json!(Context::Event);
            assert!(
                hud::result(
                    super::super::session::Position {
                        session: 1,
                        state_id: 2,
                        request_id: 3
                    },
                    &result
                )
                .is_some()
            );
            println!(
                "{hero:?} {id}: {} actions, {} classes",
                actions.len(),
                want.len()
            );
        }
    }
}
