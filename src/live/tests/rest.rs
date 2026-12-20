use serde_json::{Value, json};
use sts2_core::{
    CharacterId, RelicId,
    map::MapPointType,
    run_manager::{RunAction, RunManager},
};
use sts2_e2e::{
    build::Scope,
    env::{Driver, Next, mask_rejectable, new_run_for},
    tokens::TokCache,
};
use sts2_wire::{emit::run_manager as run_wire, graft};

use super::{Context, engine, hud, model, observation};
use crate::live::sim_observation;

fn native_rest(hero: CharacterId, ascension: u8, tent: bool) -> RunManager {
    let mut run = new_run_for(742_090, hero, ascension);
    run.debug_park_at_act_entrance(1, 0).unwrap();
    let map = run.run_state.current_act_map.as_ref().unwrap();
    let coord = map
        .grid
        .values()
        .map(|&i| map.point(i))
        .find(|p| p.point_type == MapPointType::RestSite)
        .unwrap()
        .coord;
    run.debug_place_on_map(1, coord, vec![coord], coord.row + 1, coord.row + 1)
        .unwrap();
    let mut deck = run.run_state.master_deck.clone();
    let mut upgraded = deck[0];
    assert!(upgraded.upgrade_for(model::BUILD));
    deck.push(upgraded);
    run.debug_set_master_deck(deck);
    run.debug_set_player(Some(run.run_state.max_hp - 25), None, Some(99));
    if tent {
        run.run_state.relics.push(RelicId::MiniatureTent);
    }
    graft::enter_rest_site(&mut run, &[]).unwrap();
    run
}

fn frame(run: &RunManager, context: Context, leave: bool) -> Value {
    let mut raw = sim_observation::screen(run, Context::Map, &[]).unwrap();
    raw.as_object_mut().unwrap().remove("nodes");
    raw["advice_for"] = json!(if context == Context::RestSite {
        "rest_site"
    } else {
        "rest_upgrade"
    });
    raw["rest_can_leave"] = json!(leave);
    raw["rest_can_cancel"] = json!(context == Context::RestUpgrade);
    raw["rest_taken"] = json!(
        run.run_state
            .rest_site_taken
            .iter()
            .map(|option| option.option_id())
            .collect::<Vec<_>>()
    );
    raw["capabilities"] = json!({"spiremind_rest":1,"spiremind_native_current":1,
        "spiremind_power_visibility":1,"spiremind_allchar":1});
    raw["rest_options"] = json!([]);
    raw["rest_cards"] = json!([]);
    if context == Context::RestSite {
        raw["rest_options"] =
            json!(run.run_state.rest_site_options().iter().enumerate()
            .filter(|(_, opt)| opt.enabled()).enumerate()
            .map(|(i, (slot, opt))| json!({"index":i+1,"option_index":slot,"id":opt.option_id(),
                "name":opt.option_id(),"instance_id":100+slot})).collect::<Vec<_>>());
    } else {
        raw["rest_cards"] = json!(
            run.run_state
                .master_deck
                .iter()
                .enumerate()
                .filter(|(_, card)| card.is_upgradable())
                .rev()
                .enumerate()
                .map(|(i, (slot, card))| {
                    let mut row = sim_observation::card_model(card);
                    row["index"] = json!(i);
                    row["deck_index"] = json!(slot);
                    row["instance_id"] = json!(1000 + slot);
                    row
                })
                .collect::<Vec<_>>()
        );
    }
    raw
}

fn smith(run: &mut RunManager) {
    let idx = run
        .run_state
        .rest_site_options()
        .iter()
        .position(|o| o.option_id() == "SMITH")
        .unwrap();
    run.run_state.deck_select_screens = true;
    let _ = run.take_action(RunAction::RestOption { idx });
}

#[test]
fn rest_rebuilds_after_heal_with_miniature_tent_and_after_cancel() {
    let _scope = Scope::enter(model::BUILD);
    let mut run = native_rest(CharacterId::Ironclad, 0, true);
    let before = frame(&run, Context::RestSite, false);
    let _ = run.take_action(RunAction::RestOption { idx: 0 });
    let after = frame(&run, Context::RestSite, true);
    assert_ne!(before["run_state"]["hp"], after["run_state"]["hp"]);
    assert_eq!(after["rest_taken"], json!(["HEAL"]));
    let obs = observation::sanitize_live(&after, Context::RestSite).unwrap();
    let imported = engine::reconstruct(&obs).unwrap();
    let (rows, actions) = engine::checked_actions(&obs, &imported).unwrap();
    assert_eq!(rows, run_wire::available_actions(&run));
    assert_eq!(actions[0]["action"]["id"], "SMITH");
    assert_eq!(actions[1]["action"]["kind"], "rest_leave");
    smith(&mut run);
    let _ = run.take_action(RunAction::ConfirmDeckSelection);
    assert_eq!(frame(&run, Context::RestSite, true), after);
}

#[test]
fn rest_proves_the_single_card_pick_and_checks_live_provenance() {
    let _scope = Scope::enter(model::BUILD);
    let mut run = native_rest(CharacterId::Defect, 0, false);
    run.debug_set_master_deck(vec![run.run_state.master_deck[0]]);
    let mut raw = frame(&run, Context::RestUpgrade, false);
    raw["rest_cards"][0]["future_reward"] = json!("redacted");
    let obs = observation::sanitize_live(&raw, Context::RestUpgrade).unwrap();
    assert!(obs.board["rest_cards"][0]["future_reward"].is_null());
    let rebuilt = engine::reconstruct(&obs).unwrap();
    let (_, actions) = engine::checked_actions(&obs, &rebuilt).unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["action"]["deck_index"], 0);
    raw["capabilities"]["spiremind_rest"] = json!(0);
    assert!(
        matches!(observation::sanitize_live(&raw, Context::RestUpgrade),
        Err(err) if err.code == "rest_producer_required")
    );
    raw["capabilities"]["spiremind_rest"] = json!(1);
    raw["rest_cards"][0]["id"] = json!("WOUND");
    let obs = observation::sanitize_live(&raw, Context::RestUpgrade).unwrap();
    let rebuilt = engine::reconstruct(&obs).unwrap();
    assert!(engine::checked_actions(&obs, &rebuilt).is_err());
}

#[test]
fn rest_only_proceeds_when_a_completed_choice_closed_options() {
    let _scope = Scope::enter(model::BUILD);
    let run = native_rest(CharacterId::Ironclad, 0, false);
    let mut raw = frame(&run, Context::RestSite, true);
    raw["rest_options"] = json!([]);
    let fresh = observation::sanitize_live(&raw, Context::RestSite).unwrap();
    let mut fresh_run = engine::reconstruct(&fresh).unwrap();
    assert!(!crate::live::rest::forced_proceed(
        &fresh.board,
        &mut fresh_run
    ));
    raw["rest_taken"] = json!(["HEAL"]);
    let done = observation::sanitize_live(&raw, Context::RestSite).unwrap();
    let mut done_run = engine::reconstruct(&done).unwrap();
    assert!(crate::live::rest::forced_proceed(
        &done.board,
        &mut done_run
    ));
}

#[test]
#[ignore = "requires both pinned original weights"]
fn rest_model_smoke_all_heroes_match_native_decisions() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for (ascension, &hero) in [0, 3, 10, 0, 3]
        .into_iter()
        .zip(sts2_e2e::env::characters_for(model::BUILD))
    {
        let net = models.selected(hero).unwrap();
        let mut original = native_rest(hero, ascension, false);
        for context in [Context::RestSite, Context::RestUpgrade] {
            let raw = frame(&original, context, false);
            if context == Context::RestUpgrade {
                smith(&mut original);
            }
            let obs = observation::sanitize_live(&raw, context).unwrap();
            let mut imported = engine::reconstruct(&obs).unwrap();
            let (rows, actions) = engine::checked_actions(&obs, &imported).unwrap();
            let native = mask_rejectable(
                &original,
                "rest_site",
                run_wire::available_actions(&original)
                    .as_array()
                    .unwrap()
                    .clone(),
            );
            assert_eq!(native, rows.as_array().unwrap().as_slice());
            let found = engine::checked_decision(&obs, &mut imported, &rows).unwrap();
            let Next::Decision(expected) = Driver::new(0).peek(&mut original) else {
                panic!("native {hero:?} {context:?}");
            };
            assert_eq!(found.classes, expected.classes);
            assert_eq!(found.members, expected.members);
            let live_row =
                model::policy_tokens(net, &found, &imported, &mut TokCache::new()).unwrap();
            let expected_row =
                model::policy_tokens(net, &expected, &original, &mut TokCache::new()).unwrap();
            assert!(
                live_row == expected_row,
                "{hero:?} {context:?} token parity"
            );
            let (want, _) = model::forward(net, &expected, &expected_row.into()).unwrap();
            let (got, _) = model::forward(net, &found, &live_row.into()).unwrap();
            assert_eq!(got, want);
            let mut result = engine::advise(net, &obs).unwrap();
            assert_eq!(result["legal_actions"], json!(actions));
            if context == Context::RestUpgrade {
                super::check_strategy_impact(&obs, &result);
            }
            result["context"] = json!(context);
            let display = hud::result(
                super::super::session::Position {
                    session: 1,
                    state_id: 2,
                    request_id: 3,
                },
                &result,
            )
            .unwrap();
            assert!(
                display["suggestions"]
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
            );
            println!(
                "{hero:?} A{ascension} {context:?}: {} actions, {} classes",
                actions.len(),
                want.len()
            );
        }
    }
}
