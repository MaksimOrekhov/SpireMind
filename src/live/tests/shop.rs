use serde_json::{Value, json};
use sts2_core::{
    CharacterId, RelicId,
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

fn native_shop(hero: CharacterId, full_belt: bool) -> RunManager {
    native_shop_at(hero, full_belt, 0)
}

fn native_shop_at(hero: CharacterId, full_belt: bool, level: u8) -> RunManager {
    let mut run = new_run_for(742_090, hero, level);
    run.debug_park_at_act_entrance(1, 0).unwrap();
    let map = run.run_state.current_act_map.as_ref().unwrap();
    let point = map
        .grid
        .values()
        .map(|&i| map.point(i))
        .filter(|p| p.point_type == MapPointType::Shop)
        .min_by_key(|p| (p.coord.row, p.coord.col))
        .unwrap();
    let coord = point.coord;
    run.debug_place_on_map(1, coord, vec![coord], coord.row + 1, coord.row + 1)
        .unwrap();
    let mut deck = run.run_state.master_deck.clone();
    let mut duplicate = deck[0];
    assert!(duplicate.upgrade_for(model::BUILD));
    deck.push(duplicate);
    deck.push(
        graft::build_card(
            &graft::CardSpec {
                id: "LANTERN_KEY".into(),
                upgraded: false,
                enchantment: None,
            },
            model::BUILD,
        )
        .unwrap(),
    );
    run.debug_set_master_deck(deck);
    run.debug_set_player(None, None, Some(250));
    if full_belt {
        run.run_state.potions =
            vec![sts2_core::potions::PotionKind::BlockPotion; run.run_state.potion_belt_cap()];
    }
    let card = deck_offer(hero);
    let inv = json!({
        "cards":[
            {"id":card,"upgraded":true,"price":40,"on_sale":true,"is_colorless":false},
            {"id":"DARK_SHACKLES","price":150,"is_colorless":true},
            {"price":sts2_core::shop::SHOP_ENTRY_SOLD_OUT_PRICE,"is_colorless":true}
        ],
        "relics":[{"id":"VAJRA","price":160},{"id":"ANCHOR","price":300}],
        "potions":[{"id":"FIRE_POTION","price":52}],
        "removal_cost":sts2_core::shop::card_removal_cost(0, level),"removal_used":false
    });
    assert!(graft::open_shop(&mut run, &inv).unwrap().is_empty());
    run
}

fn deck_offer(hero: CharacterId) -> &'static str {
    match hero {
        CharacterId::Ironclad => "BASH",
        CharacterId::Silent => "BACKFLIP",
        CharacterId::Defect => "GLACIER",
        CharacterId::Regent => "GLIMMER",
        CharacterId::Necrobinder => "GRAVE_WARDEN",
        _ => unreachable!("tested characters"),
    }
}

fn frame(run: &RunManager, context: Context) -> Value {
    let actions = run_wire::available_actions(run);
    let mut raw = sim_observation::screen(run, Context::Map, &[]).unwrap();
    raw.as_object_mut().unwrap().remove("nodes");
    raw["advice_for"] = json!(if context == Context::Shop {
        "shop"
    } else {
        "shop_removal"
    });
    raw["shop_gold"] = raw["run_state"]["gold"].clone();
    raw["can_cancel_removal"] = json!(context == Context::ShopRemoval);
    raw["capabilities"] = json!({
        "spiremind_shop":1, "spiremind_native_current":1,
        "spiremind_power_visibility":1,"spiremind_allchar":1
    });
    let mut removals: Vec<_> = run
        .run_state
        .removal_offer_order()
        .into_iter()
        .map(|index| {
            (
                index,
                sim_observation::card_model(&run.run_state.master_deck[index]),
            )
        })
        .collect();
    // UI holder order differs from upstream removal order.
    removals.reverse();
    raw["removal_cards"] = json!(
        removals
            .into_iter()
            .enumerate()
            .map(|(i, (index, mut card))| {
                card["index"] = json!(i);
                card["deck_index"] = json!(index);
                card["instance_id"] = json!(1000 + index);
                card
            })
            .collect::<Vec<_>>()
    );
    let inventory = run_wire::shop_inventory(run);
    if context == Context::ShopRemoval {
        raw["shop_slots"] = json!([]);
        raw["removal_price"] = inventory["removal_cost"].clone();
        return raw;
    }
    let mut slots = Vec::new();
    for (field, kind, engine_kind) in [
        ("cards", "buy_card", "shop_buy_card"),
        ("relics", "buy_relic", "shop_buy_relic"),
        ("potions", "buy_potion", "shop_buy_potion"),
    ] {
        for item in inventory[field].as_array().unwrap() {
            let id = item["id"].as_str().unwrap_or_default();
            let identity = match field {
                "cards" => graft::resolve_card_id(id, model::BUILD).map(|id| id.to_python_name()),
                "relics" => id.strip_prefix("RELIC."),
                _ => graft::resolve_potion(id).map(|id| id.python_name()),
            };
            slots.push(json!({
                "index":slots.len()+1,"instance_id":slots.len()+1,"kind":kind,
                "price":item["price"],"stocked":item["available"],"id":identity,"name":id,
                "enabled":actions.as_array().unwrap().iter().any(|a| a["action"]==engine_kind && a["idx"]==item["idx"]),
                "is_colorless": item["is_colorless"]==true,"on_sale":item["on_sale"]==true,
                "upgrade_level":u8::from(item["upgraded"]==true)
            }));
        }
    }
    let usable = actions
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["action"] == "shop_remove_card");
    slots.push(
        json!({"index":slots.len()+1,"instance_id":slots.len()+1,"kind":"remove_card",
            "price":inventory["removal_cost"],"stocked":inventory["removal_used"]==false,
            "enabled":usable,"is_colorless":false,"on_sale":false
        }),
    );
    if !usable {
        raw["removal_cards"] = json!([]);
    }
    raw["shop_slots"] = json!(slots);
    raw
}

#[test]
fn shop_checks_stock_price_potion_restrictions_and_card_instance() {
    let _scope = Scope::enter(model::BUILD);
    for full in [false, true] {
        let run = native_shop(CharacterId::Ironclad, full);
        let raw = frame(&run, Context::Shop);
        let obs = observation::sanitize_live(&raw, Context::Shop).unwrap();
        let imported = engine::reconstruct(&obs).unwrap();
        let (actions, visible) = engine::checked_actions(&obs, &imported).unwrap();
        assert_eq!(actions, run_wire::available_actions(&run));
        assert_eq!(
            visible
                .iter()
                .any(|a| a["action"]["shop_kind"] == "buy_potion"),
            !full
        );
        assert!(visible.iter().any(|a| a["action"]["kind"] == "shop_leave"));
        assert!(
            visible
                .iter()
                .any(|a| a["action"]["on_sale"] == true && a["action"]["price"] == 40)
        );
        assert!(!visible.iter().any(|a| a["action"]["price"] == 300));
        let mut bad = raw.clone();
        bad["shop_gold"] = json!(251);
        assert!(observation::sanitize_live(&bad, Context::Shop).is_err());
        bad = raw.clone();
        bad["capabilities"]
            .as_object_mut()
            .unwrap()
            .remove("spiremind_shop");
        assert!(observation::sanitize_live(&bad, Context::Shop).is_err());
        bad = raw.clone();
        bad["removal_cards"][0]["id"] = json!("WOUND");
        let bad = observation::sanitize(&bad, Context::Shop).unwrap();
        let imported = engine::reconstruct(&bad).unwrap();
        assert!(engine::checked_actions(&bad, &imported).is_err());
        let mut hidden = raw.clone();
        hidden["rng"] = json!({"future_restock":7});
        hidden["shop_slots"][0]["future_stock"] = json!({"id":"FAKE"});
        hidden["removal_cards"][0]["future"] = json!(9);
        assert_eq!(
            obs.board,
            observation::sanitize(&hidden, Context::Shop).unwrap().board
        );
    }
}

#[test]
fn shop_rejects_a_different_item_at_the_same_price() {
    let _scope = Scope::enter(model::BUILD);
    let run = native_shop(CharacterId::Ironclad, false);
    let obs = observation::sanitize(&frame(&run, Context::Shop), Context::Shop).unwrap();
    let mut imported = run_wire::shop_inventory(&run);
    super::super::shop::check_stock(&obs.board, &imported, model::BUILD).unwrap();
    imported["cards"][0]["id"] = json!("PommelStrike");
    let err = super::super::shop::check_stock(&obs.board, &imported, model::BUILD).unwrap_err();
    assert_eq!(err.code, "shop_observation");
}

#[test]
fn long_store_removal_keeps_the_full_deck_offer() {
    let _scope = Scope::enter(model::BUILD);
    let mut run = native_shop(CharacterId::Defect, false);
    let card = run.run_state.master_deck[0];
    run.run_state
        .master_deck
        .extend(std::iter::repeat_n(card, 32));
    let mut raw = frame(&run, Context::ShopRemoval);
    let expected = run.run_state.removal_offer_order().len();
    assert!(expected > 32);
    let obs = observation::sanitize_live(&raw, Context::ShopRemoval).unwrap();
    let rebuilt = engine::reconstruct(&obs).unwrap();
    let (_, actions) = engine::checked_actions(&obs, &rebuilt).unwrap();
    assert_eq!(actions.len(), expected);
    raw["removal_cards"].as_array_mut().unwrap().truncate(26);
    let obs = observation::sanitize_live(&raw, Context::ShopRemoval).unwrap();
    let rebuilt = engine::reconstruct(&obs).unwrap();
    assert!(engine::checked_actions(&obs, &rebuilt).is_err());
}

#[test]
fn shop_rebuilds_discounted_and_refreshed_inventory_after_a_manual_purchase() {
    let _scope = Scope::enter(model::BUILD);
    let mut run = native_shop(CharacterId::Ironclad, false);
    run.run_state.relics.push(RelicId::MembershipCard);
    run.run_state.relics.push(RelicId::Sozu);
    let before = frame(&run, Context::Shop);
    assert_eq!(before["shop_slots"][0]["price"], 20);
    let before = observation::sanitize(&before, Context::Shop).unwrap();
    let rm = engine::reconstruct(&before).unwrap();
    let (keys, items) = engine::checked_actions(&before, &rm).unwrap();
    assert_eq!(keys, run_wire::available_actions(&run));
    assert!(
        !items
            .iter()
            .any(|a| a["action"]["shop_kind"] == "buy_potion")
    );
    // Apply the purchase only to the fixture's upstream simulator.
    let _ = run.take_action(RunAction::ShopBuyCard { idx: 0 });
    let mut after = frame(&run, Context::Shop);
    after["state_id"] = json!(2);
    assert_eq!(after["shop_gold"], 230);
    assert_eq!(after["shop_slots"][0]["stocked"], false);
    let after = observation::sanitize(&after, Context::Shop).unwrap();
    let rm = engine::reconstruct(&after).unwrap();
    let (keys, items) = engine::checked_actions(&after, &rm).unwrap();
    assert_eq!(keys, run_wire::available_actions(&run));
    assert!(!items.iter().any(|a| a["action"]["offer_index"] == 1));
    assert_ne!(before.board, after.board);
}

#[test]
#[ignore = "requires both pinned original weights"]
fn shop_model_smoke_all_heroes_match_native_decisions() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for (hero, level) in sts2_e2e::env::characters_for(model::BUILD)
        .iter()
        .flat_map(|&hero| [0, 6, 9].map(|level| (hero, level)))
    {
        let net = models.selected(hero).unwrap();
        let mut original = native_shop_at(hero, false, level);
        for context in [Context::Shop, Context::ShopRemoval] {
            let raw = frame(&original, context);
            if context == Context::ShopRemoval {
                original.debug_queue_deck_removals(1);
            }
            let obs = observation::sanitize(&raw, context).unwrap();
            let mut imported = engine::reconstruct(&obs).unwrap();
            let (rows, actions) = engine::checked_actions(&obs, &imported).unwrap();
            assert_eq!(
                run_wire::available_actions(&original),
                rows,
                "{hero:?} {context:?}"
            );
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
            super::check_strategy_impact(&obs, &result);
            result["context"] = json!(context);
            result["receive_to_result_ms"] = json!(12);
            let position = super::super::session::Position {
                session: 1,
                state_id: 2,
                request_id: 3,
            };
            let display = hud::result(position, &result).unwrap();
            assert!(
                display["suggestions"]
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
            );
            println!(
                "{hero:?} A{level} {context:?}: {} actions, {} classes",
                actions.len(),
                want.len()
            );
        }
    }
}
