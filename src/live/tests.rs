use serde_json::{Value, json};
use std::{
    io::{Cursor, Read, Write},
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

use super::{
    Latest, Live, Terminal, engine, hud, native_current,
    observation::{self, sanitize},
    session::{Ack, Event, Position, Session},
    transport::{Frames, MAX_FRAME, Receive},
};
use crate::{contract::Context, model};
use clap::Parser;

mod cold_start;
mod combat_choice;
mod event;
mod rest;
mod rewards;
mod shop;

// Called only after real engine::advise on a checked observation. Keep a
// reproducible audit of which action actually won, including absent impact.
fn check_strategy_impact(obs: &observation::Observation, advice: &Value) {
    let mut result = advice.clone();
    assert_eq!(result["status"], "ok");
    result["context"] = json!(obs.context);
    let pos = Position {
        session: 1,
        state_id: 2,
        request_id: 3,
    };
    let base = hud::result(pos, &result).unwrap();
    let selected = &result["recommendations"][0]["representative_action_id"];
    let action = result["legal_actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action_id"] == *selected)
        .unwrap()["action"]
        .clone();
    let run = &obs.board["run_state"];
    let mut cache = super::strategy::Cache::default();
    if let Some(view) = cache.view(obs, &result) {
        result["strategy"] = view;
    }
    let mut display = hud::result(pos, &result).unwrap();
    let panel = display
        .as_object_mut()
        .unwrap()
        .remove("strategy")
        .unwrap_or(Value::Null);
    assert_eq!(base, display);
    let impact = &panel["impact"];
    println!(
        "strategy_impact {}",
        json!({"hero":run["character"],"ascension":run["ascension"],
        "context":obs.context,"action":action,"impact":impact})
    );
    let en = impact["en"].as_str().expect("missing strategy impact");
    assert!(!en.is_empty() && impact["ru"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(display["suggestions"][0]["display_kind"], action["kind"]);
    match action["kind"].as_str().unwrap() {
        "reward_card" => {
            assert_eq!(display["suggestions"][0]["card_id"], action["id"]);
            assert_eq!(
                obs.board["cards"][action["offer_index"].as_u64().unwrap() as usize]["id"],
                action["id"]
            );
            match action["id"].as_str().unwrap() {
                "ANGER" => assert_eq!(en, "Attacks · 2 → 3"),
                "SHRUG_IT_OFF" => assert_eq!(en, "Draw · 0 → 1"),
                _ => panic!("unknown reward fixture"),
            }
        }
        "skip" => assert_eq!(
            en,
            format!(
                "Skip · stays at {} cards",
                run["master_deck"].as_array().unwrap().len()
            )
        ),
        "shop_offer" | "shop_remove_pick" => {
            let left = run["gold"].as_u64().unwrap() - action["price"].as_u64().unwrap();
            assert!(en.contains(&format!(" {left} gold")));
            assert_eq!(display["suggestions"][0]["price"], action["price"]);
            assert_eq!(
                display["suggestions"][0]["instance_id"],
                action["instance_id"]
            );
            if action["kind"] == "shop_remove_pick" {
                let idx = action["deck_index"].as_u64().unwrap() as usize;
                assert_eq!(run["master_deck"][idx]["id"], action["id"]);
                assert_eq!(display["suggestions"][0]["card_id"], action["id"]);
            } else if action["shop_kind"] != "remove_card" {
                assert_eq!(display["suggestions"][0]["item_id"], action["id"]);
            }
            match action["id"].as_str() {
                Some("BACKFLIP") => assert!(en.starts_with("Draw · 0 → 1 · ")),
                Some("GRAVE_WARDEN" | "GLACIER") => assert!(en.starts_with("Block · 4 → 5 · ")),
                Some("DEFEND_IRONCLAD") => assert!(en.starts_with("Block · 4 → 3 · ")),
                Some("DUALCAST") => {
                    let n = run["master_deck"].as_array().unwrap().len();
                    assert!(en.starts_with(&format!("Size · {n} → {} · ", n - 1)));
                }
                Some("STRIKE_SILENT") => assert!(en.starts_with("Attacks · 7 → 6 · ")),
                Some("STRIKE_REGENT" | "STRIKE_NECROBINDER") => {
                    assert!(en.starts_with("Attacks · 6 → 5 · "))
                }
                _ => {}
            }
        }
        "shop_leave" => assert_eq!(en, format!("Leave · {} gold", run["gold"])),
        "rest_upgrade_pick" => {
            assert_eq!(
                display["suggestions"][0]["instance_id"],
                action["instance_id"]
            );
            let idx = action["deck_index"].as_u64().unwrap() as usize;
            assert_eq!(run["master_deck"][idx]["id"], action["id"]);
            match action["id"].as_str().unwrap() {
                "BASH" => assert_eq!(en, "Base damage · 8 → 10"),
                "ZAP" => assert_eq!(en, "Cost · 1 → 0"),
                "NEUTRALIZE" => assert_eq!(en, "Base damage · 3 → 4"),
                "FALLING_STAR" => assert_eq!(en, "Base damage · 8 → 12"),
                "BODYGUARD" => assert_eq!(en, "Upgrade keeps deck size"),
                _ => assert!(en.contains("→") || en == "Upgrade keeps deck size"),
            }
        }
        _ => panic!("unexpected strategy replay context"),
    }
}

// Hand-authored, artificial Advisor wire, not a capture from Slay the Spire 2.
fn card(id: &str, name: &str, kind: &str, cost: u8, target: &str) -> Value {
    json!({"id":id,"name":name,"type":kind,"cost":cost,"base_cost":cost,"effective_cost":cost,"upgrade_level":0,"target_type":target,"stats":null})
}

fn attack(cost: u8, targets: &[u8]) -> Value {
    let mut c = card("STRIKE_IRONCLAD", "Strike", "Attack", cost, "AnyEnemy");
    c["playable"] = json!(true);
    c["valid_target_indices"] = json!(targets);
    c["stats"] = json!({"damage":6});
    c
}

fn base(context: Context) -> Value {
    let screen = match context {
        Context::Map => "map_select",
        Context::CardReward => "card_reward",
        Context::Combat => "combat_action",
        Context::Shop => "shop",
        Context::ShopRemoval => "shop_removal",
        Context::RestSite => "rest_site",
        Context::RestUpgrade => "rest_upgrade",
        Context::Event => "event",
        Context::CombatChoice => "combat_choice",
        Context::RunOffer => "run_offer",
    };
    let on_map = context == Context::Map;
    let mut b = json!({
        "type":"advice_request","request_id":"a4","state_id":11,"advice_for":screen,
        "game_version":"v0.111.1","mod_version":"0.11.10",
        "player_count":1,"act":1,"act_name":"Overgrowth","floor":if on_map {0}else{1},
        "capabilities":{"spiremind_lease":1,"spiremind_power_visibility":1},
        "current_room":if on_map {"Map"}else{"Monster"},
        "seed":"ignored","rng":{"run_seed": 512, "counters":{"shuffle":999}}, "brain":"instinct",
        "run_state":{"character":"IRONCLAD","game_mode":"standard","ascension":0,"hp":70,"max_hp":80,"gold":99,"potion_slot_count":2,
            "potions":[{"slot":0,"empty":true},{"slot":1,"empty":true}],"relics":[{"id":"BURNING_BLOOD","name":"Burning Blood"}],
            "master_deck":[card("STRIKE_IRONCLAD","Strike","Attack",1,"AnyEnemy"),card("DEFEND_IRONCLAD","Defend","Skill",1,"Self"),card("BASH","Bash","Attack",2,"AnyEnemy")]},
        "map":{"row_count":4,"col_count":7,"current":if on_map {json!({"col":3,"row":0})}else{json!({"col":2,"row":1})},
            "boss":{"col":3,"row":3,"id":"CEREMONIAL_BEAST_BOSS"},"visited":if on_map {json!([])}else{json!([{"col":2,"row":1}])},
            "nodes":[{"col":3,"row":0,"type":"Ancient","children":[{"col":2,"row":1},{"col":4,"row":1}]},
              {"col":2,"row":1,"type":"Monster","children":[{"col":3,"row":2}]},
              {"col":4,"row":1,"type":"Monster","children":[{"col":3,"row":2}]},
              {"col":3,"row":2,"type":"RestSite","children":[{"col":3,"row":3}]}]}
    });
    match context {
        Context::Map => {
            b["nodes"] = json!([{"index":0,"col":2,"row":1,"type":"Monster"},{"index":1,"col":4,"row":1,"type":"Monster"}])
        }
        Context::CardReward => {
            b["can_skip"] = json!(true);
            let mut cards = [
                card("ANGER", "Anger", "Attack", 0, "AnyEnemy"),
                card("SHRUG_IT_OFF", "Shrug It Off", "Skill", 1, "Self"),
            ];
            for (i, c) in cards.iter_mut().enumerate() {
                c["index"] = json!(i);
            }
            b["cards"] = json!(cards);
        }
        Context::Shop
        | Context::ShopRemoval
        | Context::RestSite
        | Context::RestUpgrade
        | Context::Event
        | Context::CombatChoice
        | Context::RunOffer => {}
        Context::Combat => {
            b["room_type"] = json!("Monster");
            b["round"] = json!(1);
            b["encounter_id"] = json!("NIBBITS_WEAK");
            b["allies"] = json!([]);
            b["pets"] = json!([]);
            b["orbs"] = json!([]);
            b["orb_capacity"] = json!(0);
            b["player"] = json!({"hp":70,"max_hp":80,"block":0,"energy":3,"max_energy":3,"powers":[],"cards_played_this_turn":[0,0,0,0,0]});
            b["hand"] = json!([attack(1, &[0, 2]), attack(0, &[0, 2])]);
            b["draw_pile"] = json!({"type":"Draw","count":2,"cards":[card("DEFEND_IRONCLAD","Defend","Skill",1,"Self"),card("BASH","Bash","Attack",2,"AnyEnemy")]});
            b["draw_pile_count"] = json!(2);
            for key in ["discard_pile", "exhaust_pile", "play_pile"] {
                b[key] = json!({"count":0,"cards":[]});
            }
            for key in ["discard_pile_count", "exhaust_pile_count"] {
                b[key] = json!(0);
            }
            b["potions"] = b["run_state"]["potions"].clone();
            b["available_actions"] = json!(["PLAY", "END_TURN"]);
            let enemy = |id, hp, alive| {
                json!({"id":"NIBBIT","name":"Nibbit","combat_id":id,"hp":hp,"max_hp":16,"block":0,
                "is_alive":alive,"is_hittable":alive,"powers":[],"intents":if alive {json!([{"kind":"AttackIntent","intent_type":"Attack","damage":5,"hits":1}])}else{json!([])},"next_move_id":"ignored"})
            };
            b["enemies"] = json!([
                enemy(91, 16, true),
                enemy(92, 0, false),
                enemy(93, 16, true)
            ]);
        }
    }
    b
}

#[test]
fn synthetic_projection_is_invariant_to_hidden_order_rng_and_forecasts() {
    let input = base(Context::Combat);
    let mut changed = input.clone();
    changed["seed"] = json!("another seed");
    changed["rng"] = json!({"run_seed":333});
    changed["draw_pile"]["cards"]
        .as_array_mut()
        .unwrap()
        .reverse();
    changed["draw_pile"]["cards"][0]["position"] = json!(42);
    changed["enemies"][0]["next_move_id"] = json!("secret");
    changed["enemies"][0]["forecast"] = json!(["secret"]);
    changed["map"]["encounter_queue"] = json!(["secret"]);
    let clean = sanitize(&input, Context::Combat).unwrap().board;
    assert_eq!(clean, sanitize(&changed, Context::Combat).unwrap().board);
    assert!(!clean.to_string().contains("secret"));
    assert!(clean.get("rng").is_none() && clean.get("seed").is_none());
    assert_eq!(clean, sanitize(&clean, Context::Combat).unwrap().board);
}

pub(super) fn native_board() -> Value {
    let mut b = base(Context::Combat);
    b["native_current"] = json!(1);
    b["capabilities"]["spiremind_native_current"] = json!(1);
    // The live producer removes ordinary corpses from CombatState.Enemies.
    b["enemies"].as_array_mut().unwrap().remove(1);
    for (i, card) in b["hand"].as_array_mut().unwrap().iter_mut().enumerate() {
        card["valid_target_indices"] = json!([0, 1]);
        card["instance_id"] = json!(100 + i);
    }
    b
}

#[test]
fn native_current_keeps_test_subjects_observed_respawn_decision() {
    use sts2_core::{card_by_uid, cards::CardId, run_manager::RunAction, runstate::RoomType};
    use sts2_wire::{emit, graft, scenario};

    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let initial = native_current::sanitize(&native_board()).unwrap();
    let mut run = engine::reconstruct(&initial).unwrap();
    let mut fight = scenario::build_scenario_state_for_version(
        model::BUILD,
        7,
        "Ironclad",
        &["StrikeIronclad".to_owned(), "DefendIronclad".to_owned()],
        80,
        80,
        &[],
        &[],
        "TEST_SUBJECT_BOSS",
        0,
        None,
        None,
    )
    .unwrap();
    let enemy = fight.enemy_uids[0];
    fight
        .creatures
        .iter_mut()
        .find(|c| c.id == enemy.0)
        .unwrap()
        .current_hp = 1;
    let strike = fight
        .player
        .hand
        .iter()
        .position(|&uid| {
            card_by_uid(&fight.cards, uid)
                .is_some_and(|card| card.card_id == CardId::StrikeIronclad)
        })
        .unwrap();
    run.debug_set_room_type(RoomType::Boss);
    graft::set_combat_encounter(&mut run, "TEST_SUBJECT_BOSS").unwrap();
    run.debug_enter_combat(fight, RoomType::Boss);
    let _ = run.take_action(RunAction::PlayCard {
        hand_idx: strike,
        target: Some(0),
    });
    let fight = run.combat.as_mut().unwrap();
    let boss = fight
        .creatures
        .iter_mut()
        .find(|creature| creature.id == enemy.0)
        .unwrap();
    assert_eq!(boss.current_hp, 0);
    // The pinned C# game advertises the complete Heal + Buff move
    // immediately. The simulator may still hold only its leading icon.
    let ai = boss.ai.as_mut().unwrap();
    assert!(ai.force_current_state_by_name_unlogged("RESPAWN"));
    boss.intent = ai
        .current_move_opt()
        .and_then(|current| current.intents.first().copied());
    let fight = run.combat.as_ref().unwrap();
    let expected = emit::legal_actions(fight);
    let mut raw = super::advisor_experiment::allchar_frame(&run, fight).unwrap();
    raw["enemies"][0]["current_move"] = json!("RESPAWN_MOVE");
    let obs = native_current::sanitize(&raw).expect("a telegraphed respawn is still combat");
    let restored = engine::reconstruct(&obs).unwrap_or_else(|e| panic!("{}", e.message));
    assert_eq!(
        engine::checked_actions(&obs, &restored).unwrap().0,
        expected
    );
    raw["enemies"][0]["current_move"] = json!("BITE_MOVE");
    assert_eq!(
        native_current::sanitize(&raw).err().unwrap().code,
        "native_current_unsettled"
    );
}

fn change_native_future(b: &mut Value, axis: usize) {
    match axis {
        0 => {
            b["seed"] = json!("hidden seed");
            b["rng"] = json!({"run_seed":-8668, "counters":{"shuffle":55,"monster_ai":3}});
            b["coop_rng"] = json!("coop rng");
            b["player"]["rng"] = json!(95);
            b["map"]["encounter_queue"] = json!(["hidden"]);
            b["run_state"]["future_rewards"] = json!(["hidden"]);
        }
        1 => {
            b["draw_pile"]["cards"].as_array_mut().unwrap().reverse();
            b["draw_pile"]["cards"][0]["uid"] = json!(99);
            b["draw_pile"]["cards"][1]["stable_idx"] = json!(99);
            b["draw_pile"]["pinned_top"] = json!([42]);
            b["draw_pile"]["known_order"] = json!([1, 0]);
        }
        2 => {
            b["enemies"][0]["ai"] = json!({"forced_next":"SECRET","log":["SECRET"],"future":[1]});
            b["enemies"][0]["completed_move_flags"]["forced_next"] = json!("SECRET");
            b["enemies"][0]["forecast"] = json!(["SECRET"]);
            b["enemies"][0]["intents"][0]["forecast"] = json!("SECRET");
            b["cached_combat"] = json!({"rng":3,"future_intent":"SECRET"});
            b["hand"][0]["combat_vars"]["some_future_result"] = json!(4);
        }
        _ => unreachable!(),
    }
}

#[test]
fn native_current_schema_and_session_require_the_current_contract() {
    let mut raw = native_board();
    raw["enemies"][0]["completed_move_flags"] = json!({"performed":true});
    raw["hand"][0]["combat_vars"] = json!({"return_if_played_round":2});
    let accepted = native_current::sanitize(&raw).unwrap().board;
    for axis in 0..3 {
        let mut dirty = raw.clone();
        change_native_future(&mut dirty, axis);
        assert_eq!(accepted, native_current::sanitize(&dirty).unwrap().board);
    }
    assert_eq!(native_current::sanitize(&accepted).unwrap().board, accepted);
    let mut session = Session::new(5);
    let Event::Observation(p) = session.accept(&raw).unwrap() else {
        panic!("expected advice frame");
    };
    assert_eq!(session.observe_native(&raw, p).unwrap().board, accepted);
    raw["native_current"] = json!(2);
    assert_eq!(
        session.observe_native(&raw, p).err().unwrap().code,
        "native_current_version"
    );
    raw["native_current"] = json!(1);
    raw["enemies"][1]["combat_id"] = raw["enemies"][0]["combat_id"].clone();
    assert!(session.observe_native(&raw, p).is_err());
    raw["enemies"][1]["combat_id"] = json!(93);
    raw["run_state"]["relics"] = json!([{"id":"LIZARD_TAIL", "status":"normal"}]);
    assert_eq!(
        session.observe_native(&raw, p).err().unwrap().code,
        "native_current_relic_counter"
    );
}

#[test]
fn native_current_matches_sparse_potion_belt_in_game_slots() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let mut raw = native_board();
    raw["potions"] = json!([
        {"slot":0,"empty":true},
        {"slot":1,"empty":false,"id":"EXPLOSIVE_AMPOULE","name":"Explosive Ampoule",
         "usage":"CombatOnly","target_type":"AllEnemies","requires_target":false,"can_use":true},
        {"slot":2,"empty":false,"id":"BLOCK_POTION","name":"Block Potion",
         "usage":"CombatOnly","target_type":"AnyPlayer","requires_target":false,"can_use":true}
    ]);
    raw["run_state"]["potion_slot_count"] = json!(3);
    raw["run_state"]["potions"] = raw["potions"].clone();
    raw["available_actions"] = json!(["PLAY", "END_TURN", "POTION"]);
    let obs = native_current::sanitize(&raw).unwrap();
    let mut rm = engine::reconstruct(&obs).unwrap();
    assert_eq!(
        &rm.combat.as_ref().unwrap().player.potion_slot_indices[..],
        &[1, 2]
    );
    let (engine_rows, actions) = engine::checked_actions(&obs, &rm).unwrap();
    for (kind, compact, physical) in [("EXPLOSIVE_AMPOULE", 0, 1), ("BLOCK_POTION", 1, 2)] {
        let advice = actions.iter().find(|a| a["action"]["id"] == kind).unwrap();
        assert_eq!(advice["action"]["slot"], physical);
        let index = advice["action_id"].as_u64().unwrap() as usize;
        assert_eq!(engine_rows[index]["slot"], compact);
    }
    engine::checked_decision(&obs, &mut rm, &engine_rows).unwrap();

    raw["potions"][1] = json!({"slot":1,"empty":false,"id":"FIRE_POTION","name":"Fire Potion",
        "usage":"CombatOnly","target_type":"AnyEnemy","requires_target":true,"can_use":true,
        "valid_target_indices":[0,1]});
    raw["run_state"]["potions"] = raw["potions"].clone();
    let obs = native_current::sanitize(&raw).unwrap();
    let rm = engine::reconstruct(&obs).unwrap();
    let (_, actions) = engine::checked_actions(&obs, &rm).unwrap();
    let fire_targets = actions
        .iter()
        .filter(|a| a["action"]["id"] == "FIRE_POTION")
        .map(|a| {
            (
                a["action"]["slot"].as_u64().unwrap(),
                a["action"]["target"]["combat_id"].as_u64().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(fire_targets, vec![(1, 91), (1, 93)]);

    raw["potions"][1]["valid_target_indices"] = json!([0]);
    raw["run_state"]["potions"] = raw["potions"].clone();
    let obs = native_current::sanitize(&raw).unwrap();
    let rm = engine::reconstruct(&obs).unwrap();
    assert_eq!(
        engine::checked_actions(&obs, &rm).unwrap_err().code,
        "action_coverage"
    );
}

#[test]
fn native_current_checks_complete_vine_shambler_telegraph() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let mut raw = native_board();
    raw["encounter_id"] = json!("VINE_SHAMBLER_NORMAL");
    raw["round"] = json!(2);
    raw["enemies"] = json!([{"id":"VINE_SHAMBLER","name":"Vine Shambler","combat_id":91,
        "hp":53,"max_hp":53,"block":0,"is_alive":true,"is_hittable":true,"powers":[],
        "current_move":"GRASPING_VINES_MOVE","intents":[
            {"kind":"SingleAttackIntent","intent_type":"Attack","damage":8,"hits":1},
            {"kind":"CardDebuffIntent","intent_type":"CardDebuff"}]}]);
    for c in raw["hand"].as_array_mut().unwrap() {
        c["valid_target_indices"] = json!([0]);
    }
    let obs = native_current::sanitize(&raw).unwrap();
    let rm = engine::reconstruct(&obs).unwrap();
    let cs = rm.combat.as_ref().unwrap();
    let shown = sts2_wire::emit::combat::enemy_telegraphs(cs).unwrap();
    assert_eq!(shown[0][0]["effective_amount"], 8);
    assert_eq!(shown[0][1]["kind"], "Debuff");
    engine::checked_actions(&obs, &rm).unwrap();
    for (index, key, value) in [
        (0, "damage", json!(9)),
        (0, "hits", json!(2)),
        (1, "intent_type", json!("Buff")),
    ] {
        let mut wrong = obs.board.clone();
        wrong["enemies"][0]["intents"][index][key] = value;
        let mut rm = engine::reconstruct(&obs).unwrap();
        assert_eq!(
            engine::check_telegraphs(&wrong, &mut rm, false)
                .unwrap_err()
                .code,
            "reconstruction"
        );
    }
}

#[test]
fn native_current_checks_x_energy_spent_against_the_original_play() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    for energy in [0, 1, 5] {
        let mut raw = native_board();
        raw["player"]["energy"] = json!(energy);
        raw["hand"] = json!([{
            "id":"CASCADE","name":"Cascade","type":"Skill","target_type":"Self","base_cost":-1,
            "cost":0,"effective_cost":energy,"costs_x":true,"instance_id":12,"upgrade_level":0,
            "playable":true,"valid_target_indices":[]
        }]);
        let obs = native_current::sanitize(&raw).unwrap();
        let rm = engine::reconstruct(&obs).unwrap();
        let (_, actions) = engine::checked_actions(&obs, &rm).unwrap();
        assert_eq!(actions.len(), 2);
        let mut cs = rm.combat.unwrap();
        let _ = sts2_core::combat_loop::play_card(&mut cs, 0, None);
        assert_eq!(cs.player.energy, 0);
        raw["hand"][0]["effective_cost"] = json!(energy + 1);
        let obs = native_current::sanitize(&raw).unwrap();
        let rm = engine::reconstruct(&obs).unwrap();
        assert_eq!(
            engine::checked_actions(&obs, &rm).unwrap_err().code,
            "action_coverage"
        );
    }
}

fn quest_hand_card(id: &str) -> Value {
    json!({
        "id":id,"name":id,"type":"Quest","target_type":"Self","base_cost":-1,
        "cost":0,"effective_cost":0,"costs_x":false,"instance_id":109,"upgrade_level":0,
        "playable":false,"unplayable_reason":"HasUnplayableKeyword","valid_target_indices":[]
    })
}

#[test]
fn native_current_quest_cost_is_not_x_and_card_cannot_be_played() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    for id in ["LANTERN_KEY", "BYRDONIS_EGG", "SPOILS_MAP", "DOWSING"] {
        let mut raw = native_board();
        raw["hand"]
            .as_array_mut()
            .unwrap()
            .push(quest_hand_card(id));
        let obs = native_current::sanitize(&raw).unwrap();
        let rm = engine::reconstruct(&obs).unwrap();
        let (_, actions) = engine::checked_actions(&obs, &rm).unwrap();
        assert_eq!(actions.len(), 5);
        assert!(actions.iter().all(|a| a["action"]["card"]["id"] != id));
        for (field, wrong) in [
            ("costs_x", json!(true)),
            ("playable", json!(true)),
            ("effective_cost", json!(3)),
        ] {
            let mut contradicted = raw.clone();
            contradicted["hand"][2][field] = wrong;
            let obs = native_current::sanitize(&contradicted).unwrap();
            let rm = engine::reconstruct(&obs).unwrap();
            assert_eq!(
                engine::checked_actions(&obs, &rm).unwrap_err().code,
                "action_coverage"
            );
        }
    }
}

#[test]
fn native_current_checks_known_zero_multiattack_and_rejects_missing_damage() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let mut raw = native_board();
    raw["encounter_id"] = json!("PHROG_PARASITE_ELITE");
    raw["room_type"] = json!("Elite");
    raw["current_room"] = json!("Elite");
    raw["enemies"] = json!([{
        "id":"PHROG_PARASITE","name":"Phrog Parasite","combat_id":1,"hp":47,"max_hp":64,
        "block":0,"is_alive":true,"is_hittable":true,"current_move":"LASH_MOVE",
        "move_history":["INFECT_MOVE"],"completed_move_flags":{"performed":false,"performed_first_move":true},
        "intents":[{"kind":"MultiAttackIntent","intent_type":"Attack","damage":0,"hits":4,"total_damage":0}],
        "powers":[{"id":"INFESTED_POWER","name":"Infested","amount":4},
            {"id":"STRENGTH_POWER","name":"Strength","amount":-9},
            {"id":"DARK_SHACKLES_POWER","name":"Dark Shackles","amount":9}]
    }]);
    for card in raw["hand"].as_array_mut().unwrap() {
        card["valid_target_indices"] = json!([0]);
    }
    let obs = native_current::sanitize(&raw).unwrap();
    let rm = engine::reconstruct(&obs).unwrap();
    let (_, actions) = engine::checked_actions(&obs, &rm).unwrap();
    assert_eq!(actions.len(), 3);
    raw["enemies"][0]["intents"][0]["total_damage"] = json!(4);
    assert_eq!(
        native_current::sanitize(&raw).err().unwrap().code,
        "native_current_intent"
    );
    raw["enemies"][0]["intents"][0]
        .as_object_mut()
        .unwrap()
        .remove("damage");
    assert!(native_current::sanitize(&raw).is_err());
}

fn native_pael_board(counter: i32) -> Value {
    let mut raw = native_board();
    raw["run_state"]["relics"] = json!([{
        "id":"PAELS_LEGION","name":"Pael's Legion","counter":(counter > 0).then_some(counter),
        "status":if counter == 0 {"active"} else {"normal"}
    }]);
    raw["pets"] = json!([{
        "id":"PAELS_LEGION","name":"Pael's Legion","combat_id":94,"hp":9999,"max_hp":9999,
        "block":0,"is_alive":true,"is_hittable":true,"powers":[],"intents":[],"move_history":[]
    }]);
    raw["hand"].as_array_mut().unwrap().push(json!({
        "id":"DEFEND_IRONCLAD","name":"Defend","type":"Skill","target_type":"Self","base_cost":1,
        "cost":1,"effective_cost":1,"costs_x":false,"instance_id":102,"upgrade_level":0,
        "playable":true,"valid_target_indices":[]
    }));
    raw
}

#[test]
fn native_current_pael_requires_matching_relic_and_settled_pet() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    for (field, value) in [
        ("/pets/0/id", json!("BYRDPIP")),
        ("/pets/0/hp", json!(1)),
        ("/pets/0/combat_id", json!(91)),
        ("/run_state/relics/0/counter", json!(3)),
        ("/run_state/relics/0/status", json!("disabled")),
    ] {
        let mut raw = native_pael_board(2);
        *raw.pointer_mut(field).unwrap() = value;
        let obs = native_current::sanitize(&raw).unwrap();
        assert_eq!(
            engine::reconstruct(&obs).err().unwrap().code,
            "native_current_pet"
        );
    }
    let mut raw = native_pael_board(2);
    let unknown = json!({"id":"BYRDPIP","name":"Byrdpip","combat_id":95});
    raw["pets"].as_array_mut().unwrap().push(unknown);
    let obs = native_current::sanitize(&raw).unwrap();
    assert_eq!(
        engine::reconstruct(&obs).err().unwrap().code,
        "native_current_board_warning"
    );
    raw["play_pile"] =
        json!({"count":1,"cards":[card("DEFEND_IRONCLAD","Defend","Skill",1,"Self")]});
    assert_eq!(
        native_current::sanitize(&raw).err().unwrap().code,
        "native_current_unsettled"
    );
}

#[test]
#[ignore = "requires official Instinct weights"]
fn native_current_pael_model_smoke_matches_native_spawn_and_combat() {
    use sts2_core::{
        MonsterKind, RelicKind, Side,
        combat_loop::{end_turn_dispatch, play_card},
        relic_effects::{dispatch_after_side_turn_start, dispatch_before_combat_start},
    };
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let net = model::load(&model::default_weights()).unwrap();
    for cooldown in 0..=2 {
        let obs = native_current::sanitize(&native_pael_board(cooldown)).unwrap();
        let mut imported = engine::reconstruct(&obs).unwrap();
        let mut reference = engine::reconstruct(&obs).unwrap();
        let cs = reference.combat.as_mut().unwrap();
        // Run the pinned simulator's own summon hook in the same arena.
        assert_eq!(
            cs.creatures.pop().unwrap().species,
            Some(MonsterKind::PaelsLegion)
        );
        let _ = dispatch_before_combat_start(cs);
        cs.relics
            .iter_mut()
            .find(|r| r.kind == RelicKind::PaelsLegion)
            .unwrap()
            .counter = cooldown;
        let candidate = imported.combat.as_ref().unwrap();
        assert_eq!(candidate.creatures.last(), cs.creatures.last());
        assert_eq!(candidate.enemy_uids, cs.enemy_uids);
        assert!(candidate.player.pet_uid.is_none());
        let policy = |rm: &mut sts2_core::run_manager::RunManager| {
            let (rows, actions) = engine::checked_actions(&obs, rm).unwrap();
            let decision = engine::checked_decision(&obs, rm, &rows).unwrap();
            let tokens = model::observed_combat_row(&net, &decision, rm).unwrap();
            let (logits, _) = model::forward(&net, &decision, &tokens).unwrap();
            (actions, decision.classes, decision.members, tokens, logits)
        };
        let (actions, classes, members, tokens, logits) = policy(&mut imported);
        assert_eq!(actions.len(), 6);
        assert!(actions.iter().any(|a| a["action"]["kind"] == "end_turn"));
        assert!(
            !actions
                .iter()
                .any(|a| a["action"]["target"]["combat_id"] == 94)
        );
        let (other_actions, other_classes, other_members, other_tokens, other_logits) =
            policy(&mut reference);
        assert_eq!(actions, other_actions);
        assert_eq!(classes, other_classes);
        assert_eq!(members, other_members);
        assert!(tokens == other_tokens);
        assert_eq!(logits, other_logits);
        let a = imported.combat.as_mut().unwrap();
        let b = reference.combat.as_mut().unwrap();
        let _ = play_card(a, 2, None);
        let _ = play_card(b, 2, None);
        assert_eq!(a.player.block, if cooldown == 0 { 10 } else { 5 });
        assert_eq!(a.player.block, b.player.block);
        let _ = end_turn_dispatch(a);
        let _ = end_turn_dispatch(b);
        let _ = dispatch_after_side_turn_start(a, Side::Player);
        let _ = dispatch_after_side_turn_start(b, Side::Player);
        assert_eq!(a.creatures.last(), b.creatures.last());
        assert_eq!(a.relics, b.relics);
        assert_eq!(
            sts2_wire::emit::legal_actions(a),
            sts2_wire::emit::legal_actions(b)
        );
    }
}

#[test]
#[ignore = "requires official Instinct weights"]
fn native_current_model_smoke_actions_tokens_and_logits_ignore_each_future_source() {
    use sts2_e2e::build::Scope;
    let _scope = Scope::enter(model::BUILD);
    let net = model::load(&model::default_weights()).unwrap();
    let mut raw = native_board();
    raw["enemies"][0]["completed_move_flags"] = json!({"performed":false});
    raw["hand"][0]["combat_vars"] = json!({});
    raw["hand"]
        .as_array_mut()
        .unwrap()
        .push(quest_hand_card("LANTERN_KEY"));
    raw["run_state"]["master_deck"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"LANTERN_KEY","upgrade_level":0}));
    let infer = |board: &Value| {
        let roundtrip = serde_json::from_str(&board.to_string()).unwrap();
        let obs = native_current::sanitize(&roundtrip).unwrap();
        let mut rm = engine::reconstruct(&obs).unwrap();
        let (rows, actions) = engine::checked_actions(&obs, &rm).unwrap();
        let d = engine::checked_decision(&obs, &mut rm, &rows).unwrap();
        let tokens = model::observed_combat_row(&net, &d, &rm).unwrap();
        let (logits, ms) = model::forward(&net, &d, &tokens).unwrap();
        assert!(ms > 0.0);
        (actions, d.classes, d.members, tokens, logits)
    };
    let expected = infer(&raw);
    assert_eq!(expected.0.len(), 5);
    assert!(
        expected
            .0
            .iter()
            .any(|a| a["action"]["target"]["combat_id"] == 93)
    );
    assert!(
        !expected
            .0
            .iter()
            .any(|a| a["action"]["target"]["combat_id"] == 92)
    );
    for axis in 0..3 {
        let mut dirty = raw.clone();
        change_native_future(&mut dirty, axis);
        assert!(
            expected == infer(&dirty),
            "future axis {axis} changed advice"
        );
    }
    let obs = native_current::sanitize(&raw).unwrap();
    let result = engine::advise(&net, &obs).unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(result["legal_actions"], json!(expected.0));
    raw["hand"][0]["valid_target_indices"] = json!([0]);
    let obs = native_current::sanitize(&raw).unwrap();
    assert_eq!(
        engine::advise(&net, &obs).unwrap_err().code,
        "action_coverage"
    );
}

fn hopper_run(ascension: u8) -> sts2_core::run_manager::RunManager {
    use sts2_content::{monster_dispatch::MonsterSpawnArgs, run_bridge::enter_combat_from_roster};
    use sts2_core::{CharacterId, MonsterKind, map::MapPointType, runstate::RoomType};
    use sts2_e2e::env::new_run_for;
    let mut run = new_run_for(754_255_493, CharacterId::Silent, ascension);
    run.debug_park_at_act_entrance(2, 16).unwrap();
    let map = run.run_state.current_act_map.as_ref().unwrap();
    let coord = map
        .children_idx_of(map.start.unwrap())
        .iter()
        .map(|&i| map.point(i))
        .find(|node| node.point_type == MapPointType::Monster)
        .unwrap()
        .coord;
    run.debug_place_on_map(2, coord, vec![coord], 1, 17)
        .unwrap();
    let mut deck = run.run_state.master_deck.clone();
    deck.extend_from_slice(&run.run_state.master_deck);
    run.debug_set_master_deck(deck);
    let fight = enter_combat_from_roster(
        &run.run_state,
        &[(MonsterKind::ThievingHopper, MonsterSpawnArgs::None, 48)],
        RoomType::Monster,
    );
    sts2_wire::graft::set_combat_encounter(&mut run, "THIEVING_HOPPER_WEAK").unwrap();
    run.debug_enter_combat(fight, RoomType::Monster);
    run
}

fn hopper_frame(run: &sts2_core::run_manager::RunManager) -> Value {
    super::advisor_experiment::allchar_frame(run, run.combat.as_ref().unwrap()).unwrap()
}

// Exercise the C# producer's spelling and extra icon, which a simulator
// round trip alone cannot test. Keep the unmodified simulator as reference.
fn hopper_game_frame(run: &sts2_core::run_manager::RunManager) -> Value {
    let mut frame = hopper_frame(run);
    let enemy = &mut frame["enemies"][0];
    if enemy["current_move"] == "THIEVERY_MOVE" {
        assert_eq!(enemy["intents"][0]["damage"], 17);
        enemy["intents"] = json!([
            {"kind":"SingleAttackIntent","intent_type":"Attack","damage":17,"hits":1,"total_damage":17},
            {"kind":"CardDebuffIntent","intent_type":"CardDebuff"}
        ]);
    }
    for power in enemy["powers"].as_array_mut().unwrap() {
        if power["id"] == "SWIPE" {
            power["id"] = json!("SWIPE_POWER");
            power["name"] = json!("Кража");
        }
    }
    frame
}

#[test]
fn native_current_hopper_checks_both_game_icons_and_swipe_witnesses() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let mut run = hopper_run(3);
    let frame = hopper_game_frame(&run);
    let obs = native_current::sanitize(&frame).unwrap();
    let mut imported = engine::reconstruct(&obs).unwrap();
    engine::checked_actions(&obs, &imported).unwrap();
    assert_eq!(
        obs.board["enemies"][0]["intents"].as_array().unwrap().len(),
        2
    );
    for (path, value) in [
        ("/intents/0/damage", json!(16)),
        ("/intents/0/hits", json!(2)),
        ("/intents/1/kind", json!("DebuffIntent")),
        ("/intents/1/intent_type", json!("Debuff")),
        ("/current_move", json!("NAB_MOVE")),
    ] {
        let mut wrong = obs.board.clone();
        *wrong["enemies"][0].pointer_mut(path).unwrap() = value;
        assert!(
            engine::check_telegraphs(&wrong, &mut imported, false).is_err(),
            "{path}"
        );
    }
    let_hopper_steal(&mut run);
    let after = hopper_game_frame(&run);
    let powers = after["enemies"][0]["powers"].as_array().unwrap();
    let swipe = powers
        .iter()
        .position(|p| p["id"] == "SWIPE_POWER")
        .unwrap();
    let observed = native_current::sanitize(&after).unwrap();
    let restored = engine::reconstruct(&observed).unwrap();
    assert_eq!(restored.combat.as_ref().unwrap().swipe_stolen.len(), 1);
    engine::checked_actions(&observed, &restored).unwrap();
    for (field, value) in [("id", json!("OTHER_POWER")), ("amount", json!(2))] {
        let mut wrong = after.clone();
        wrong["enemies"][0]["powers"][swipe][field] = value;
        assert_eq!(
            native_current::sanitize(&wrong).err().unwrap().code,
            "native_current_card_provenance"
        );
    }
    let mut missing = after;
    missing["enemies"][0]["stolen_cards"][0]["deck_version"] = Value::Null;
    assert_eq!(
        native_current::sanitize(&missing).err().unwrap().code,
        "native_current_card_provenance"
    );
}

fn let_hopper_steal(run: &mut sts2_core::run_manager::RunManager) {
    use sts2_core::{CardUid, card_effects::upgrade_card_uid, combat_loop::end_turn_dispatch};
    let fight = run.combat.as_mut().unwrap();
    // Upgrade combat copies only, so pairing by the held card's upgrade
    // would select the wrong persistent card or miss it altogether.
    for uid in 1..=fight.cards.len() as u32 {
        upgrade_card_uid(fight, CardUid::new(uid).unwrap());
    }
    let _ = end_turn_dispatch(fight);
    assert_eq!(fight.swipe_stolen.len(), 1);
    let stolen = fight.swipe_stolen[0];
    assert!(stolen.upgraded);
    assert!(!run.run_state.master_deck[stolen.deck_index.unwrap()].upgraded);
}

#[test]
fn native_current_hopper_requires_witness_and_restores_exact_deck_link() {
    use sts2_wire::emit::run_manager as deck;
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let mut run = hopper_run(2);
    let before = hopper_frame(&run);
    assert_eq!(before["enemies"][0]["stolen_cards"], json!([]));
    let shown = native_current::sanitize(&before).unwrap();
    assert!(
        engine::reconstruct(&shown)
            .unwrap()
            .combat
            .unwrap()
            .swipe_stolen
            .is_empty()
    );
    let_hopper_steal(&mut run);
    let actual = hopper_frame(&run);
    let mut no_witness = actual.clone();
    no_witness["enemies"][0]
        .as_object_mut()
        .unwrap()
        .remove("stolen_cards");
    let mut no_card = actual.clone();
    no_card["enemies"][0]["stolen_cards"] = json!([]);
    let mut wrong_card = actual.clone();
    wrong_card["enemies"][0]["stolen_cards"][0]["deck_version"]["id"] = json!("NIBBIT");
    for board in [no_witness, no_card, wrong_card] {
        assert_eq!(
            native_current::sanitize(&board).err().unwrap().code,
            "native_current_card_provenance"
        );
    }
    let shown = native_current::sanitize(&actual).unwrap();
    let restored = engine::reconstruct(&shown).unwrap();
    engine::checked_actions(&shown, &restored).unwrap();
    let held = restored.combat.as_ref().unwrap().swipe_stolen[0];
    assert!(held.upgraded);
    assert_eq!(
        held.deck_index,
        Some(restored.run_state.master_deck.len() - 1)
    );
    assert!(!restored.run_state.master_deck[held.deck_index.unwrap()].upgraded);
    assert_eq!(
        deck::master_deck_detailed(&restored),
        deck::master_deck_detailed(&run)
    );
    assert!(
        restored.run_state.master_deck[..held.deck_index.unwrap()]
            .iter()
            .any(|c| c.card_id == held.card_id),
        "the fixture must leave another copy in the visible deck"
    );
}

#[test]
#[ignore = "requires official Instinct AllChar weights"]
fn native_current_hopper_model_smoke_matches_simulator_policy() {
    check_hopper_policy(2, hopper_frame);
    check_hopper_policy(3, hopper_game_frame);
}

fn check_hopper_policy(ascension: u8, project: fn(&sts2_core::run_manager::RunManager) -> Value) {
    use super::advisor_experiment::{
        board_actions, candidate_policy, candidate_run, policy_difference,
    };
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let pin = model::Checkpoint::AllChar;
    let net = model::load_checkpoint(pin, &pin.default_weights()).unwrap();
    let mut run = hopper_run(ascension);
    for phase in 0..5 {
        if phase == 1 {
            let_hopper_steal(&mut run);
        } else if phase > 1 {
            let _ = sts2_core::combat_loop::end_turn_dispatch(run.combat.as_mut().unwrap());
        }
        let frame = project(&run);
        let obs = native_current::sanitize(&frame).unwrap();
        let imported = engine::reconstruct(&obs).unwrap();
        let (_, rows) = engine::checked_actions(&obs, &imported).unwrap();
        assert!(rows.len() > 1);
        let true_fight = run.combat.as_ref().unwrap();
        let expected = board_actions(true_fight).unwrap();
        // The independent reference starts from the original full deck and
        // the simulator's actual steal indices. Remove the ledger only
        // during graft entry: upstream otherwise assumes a live pruned deck.
        let mut reference_frame = obs.board;
        reference_frame["run_state"]["master_deck"] = json!(
            run.run_state
                .master_deck
                .iter()
                .map(super::sim_observation::card_model)
                .collect::<Vec<_>>()
        );
        let mut original = true_fight.clone();
        let ledger = std::mem::take(&mut original.swipe_stolen);
        let mut reference = candidate_run(&reference_frame, &original).unwrap();
        reference.combat.as_mut().unwrap().swipe_stolen = ledger;
        let expected_policy = candidate_policy(&net, reference, &expected).unwrap();
        let actual_policy = candidate_policy(&net, imported, &expected).unwrap();
        assert!(
            actual_policy == expected_policy,
            "Hopper A{ascension} phase {phase}: {:?}",
            policy_difference(&expected_policy, &actual_policy)
        );
    }
}

#[test]
fn synthetic_blocker_panel_reports_multiple_shapes_and_redacts_hidden_inputs() {
    use super::diagnostics;
    let mut raw = base(Context::Combat);
    raw["capabilities"] = json!({"spiremind_power_visibility":1});
    raw["player"]["powers"] = json!([
        {"id":"SLOW_POWER","amount":1,"display_amount":3,"name":"Slow","observer_visible":true,"vars":{"SlowAmount":3}},
        {"id":"SECRET_POWER","amount":1,"observer_visible":false,"vars":{"private":19}}
    ]);
    raw["enemies"][0]["powers"] = json!([
        {"id":"JUGGLING_POWER","amount":1,"display_amount":2,"name":"Juggling","observer_visible":true,"vars":{"Counter":4}}
    ]);
    raw["hand"][0]["combat_vars"] = json!({"private_card":99});
    let position = Position {
        session: 1,
        state_id: 11,
        request_id: 4,
    };
    let e = sanitize(&raw, Context::Combat).err().unwrap();
    assert_eq!(e.code, "unsupported_mechanic");
    let audit = diagnostics::record(&raw, position, "observation", e.code, None);
    let blockers = audit["blockers"].as_array().unwrap();
    assert_eq!(blockers.len(), 4);
    assert!(
        blockers
            .iter()
            .any(|e| e["id"] == "SLOW" && e["field_types"]["vars"] == "object")
    );
    assert!(
        blockers
            .iter()
            .any(|e| e["path"] == "$.player.powers[1]" && e["id"].is_null())
    );
    assert!(blockers.iter().any(|e| e["id"] == "JUGGLING"));
    assert!(!audit.to_string().contains("SECRET_POWER"));
    assert!(!audit.to_string().contains("private"));
    raw["rng"] = json!({"run_seed": 987654});
    raw["player"]["powers"][1]["id"] = json!("OTHER_PRIVATE_POWER");
    raw["player"]["powers"][0]["vars"]["SlowAmount"] = json!(987654);
    raw["draw_pile"]["cards"].as_array_mut().unwrap().reverse();
    assert_eq!(
        audit,
        diagnostics::record(&raw, position, "observation", e.code, None)
    );
    raw["player"]["hp"] = json!(69);
    assert_ne!(
        audit["public_fingerprint"],
        diagnostics::record(&raw, position, "observation", e.code, None)["public_fingerprint"]
    );
    raw["capabilities"] = json!({});
    let old = diagnostics::record(&raw, position, "observation", e.code, None);
    assert!(!old.to_string().contains("SLOW"));
    assert!(!old.to_string().contains("JUGGLING"));
    let mut hidden_strength = base(Context::Combat);
    hidden_strength["player"]["powers"] = json!([
        {"id":"STRENGTH_POWER","amount":1,"name":"Strength","observer_visible":false}
    ]);
    assert_eq!(
        sanitize(&hidden_strength, Context::Combat)
            .err()
            .unwrap()
            .code,
        "unsupported_mechanic"
    );
}

#[test]
fn synthetic_generated_choice_does_not_become_a_deck_reward() {
    let mut raw = base(Context::CardReward);
    raw["surface"] = json!("choose_a_card");
    raw["prompt_key"] = json!("TO_OBTAIN");
    assert_eq!(
        sanitize(&raw, Context::CardReward).err().unwrap().code,
        "unsupported_state"
    );
}

#[test]
fn live_requires_visibility_while_legacy_replay_keeps_supported_effects() {
    let mut raw = base(Context::Combat);
    let rank = json!({"id":"STRENGTH_POWER","name":"Strength","amount":2,"display_amount":2});
    raw["player"]["powers"] = json!([rank.clone()]);
    raw["enemies"][0]["powers"] = json!([rank]);
    let live_code = |b: &Value| {
        observation::sanitize_live(b, Context::Combat)
            .err()
            .unwrap()
            .code
    };
    assert!(sanitize(&raw, Context::Combat).is_ok());
    assert_eq!(live_code(&raw), "power_visibility_unverified");
    raw["player"]["powers"][0]["observer_visible"] = json!(true);
    raw["enemies"][0]["powers"][0]["observer_visible"] = json!("true");
    assert_eq!(live_code(&raw), "power_visibility_unverified");
    raw["enemies"][0]["powers"][0]["observer_visible"] = json!(false);
    assert_eq!(live_code(&raw), "unsupported_mechanic");
    raw["enemies"][0]["powers"][0]["observer_visible"] = json!(true);
    let board = observation::sanitize_live(&raw, Context::Combat)
        .unwrap()
        .board;
    assert_eq!(board, sanitize(&board, Context::Combat).unwrap().board);
    raw["capabilities"]["spiremind_power_visibility"] = json!(true);
    assert_eq!(live_code(&raw), "power_visibility_not_supported");
    raw["capabilities"]
        .as_object_mut()
        .unwrap()
        .remove("spiremind_power_visibility");
    assert_eq!(live_code(&raw), "power_visibility_not_supported");
}

#[test]
fn synthetic_slow_uses_only_the_public_counter_carrier() {
    use super::powers::Owner;
    let mut row = json!({"id":"SLOW_POWER","name":"Slow","amount":1,"display_amount":20,
        "observer_visible":true,"vars":{"SlowAmount":2}});
    let projected = observation::live_power(&row, Owner::Enemy).unwrap();
    row["vars"]["SlowAmount"] = json!(813);
    assert_eq!(
        projected,
        observation::live_power(&row, Owner::Enemy).unwrap()
    );
    assert!(projected.get("vars").is_none());
    assert!(observation::live_power(&row, Owner::Player).is_err());
    row["display_amount"] = json!(23);
    assert_eq!(
        observation::live_power(&row, Owner::Enemy)
            .unwrap_err()
            .code,
        "power_public_parameter"
    );
    row.as_object_mut().unwrap().remove("display_amount");
    assert!(observation::live_power(&row, Owner::Enemy).is_err());
}

#[test]
fn live_enchantment_display_rules_out_wrong_card_preview_with_same_actions() {
    use sts2_e2e::build::Scope;
    use sts2_wire::emit;

    let _scope = Scope::enter(model::BUILD);
    let mut raw = base(Context::Combat);
    raw["round"] = json!(2);
    raw["player"]["extra_turns_taken_this_combat"] = json!(0);
    raw["hand"][0]["enchantment"] = json!("VIGOROUS");
    raw["hand"][0]["enchantment_amount"] = json!(5);
    assert_eq!(
        observation::sanitize_live(&raw, Context::Combat)
            .err()
            .unwrap()
            .code,
        "card_public_state_missing"
    );
    raw["hand"][0]["observer_enchantment_status"] = json!("Normal");
    assert!(observation::sanitize_live(&raw, Context::Combat).is_err());
    raw["capabilities"]["spiremind_card_status"] = json!(1);
    let active = observation::sanitize_live(&raw, Context::Combat).unwrap();
    raw["hand"][0]["observer_enchantment_status"] = json!("Disabled");
    let spent = observation::sanitize_live(&raw, Context::Combat).unwrap();
    assert_ne!(active.board, spent.board);
    let active_fight = engine::reconstruct(&active).unwrap().combat.unwrap();
    let spent_fight = engine::reconstruct(&spent).unwrap().combat.unwrap();
    assert_eq!(
        emit::legal_actions(&active_fight),
        emit::legal_actions(&spent_fight)
    );
    assert_ne!(
        emit::card_damage_live(&active_fight),
        emit::card_damage_live(&spent_fight)
    );
    assert!(sanitize(&spent.board, Context::Combat).is_ok());
}

#[test]
fn live_and_replay_do_not_use_private_relic_latches() {
    let mut raw = base(Context::Combat);
    for (id, counter) in [
        ("PERMAFROST", json!(0)),
        ("Permafrost", json!(1)),
        ("RELIC.PERMAFROST", Value::Null),
    ] {
        raw["run_state"]["relics"] = json!([{"id":id,"counter":counter}]);
        assert_eq!(
            observation::sanitize_live(&raw, Context::Combat)
                .err()
                .unwrap()
                .code,
            "relic_public_state_missing"
        );
        assert_eq!(
            sanitize(&raw, Context::Combat).err().unwrap().code,
            "relic_public_state_missing"
        );
    }

    let mut reward = base(Context::CardReward);
    reward["run_state"]["relics"] = json!([
        {"id":"PERMAFROST","counter":0},
        {"id":"PEN_NIB","counter":4}
    ]);
    let before = observation::sanitize_live(&reward, Context::CardReward).unwrap();
    reward["run_state"]["relics"][0]["counter"] = json!(1);
    let after = observation::sanitize_live(&reward, Context::CardReward).unwrap();
    assert_eq!(before.board, after.board);
    assert_eq!(after.board["run_state"]["relics"][0]["id"], "PERMAFROST");
    assert!(
        after.board["run_state"]["relics"][0]
            .get("counter")
            .is_none()
    );
    assert_eq!(after.board["run_state"]["relics"][1]["counter"], 4);
}

fn relic_witness_cases() -> [(&'static str, &'static str, Value, Value, i32); 6] {
    [
        (
            "VAMBRACE",
            "observer_relic_status",
            json!("active"),
            json!("normal"),
            1,
        ),
        (
            "UNSETTLING_LAMP",
            "observer_relic_status",
            json!("active"),
            json!("normal"),
            2,
        ),
        (
            "THROWING_AXE",
            "observer_relic_status",
            json!("active"),
            json!("normal"),
            1,
        ),
        (
            "LIZARD_TAIL",
            "observer_relic_status",
            json!("normal"),
            json!("disabled"),
            1,
        ),
        (
            "PERMAFROST",
            "observer_trigger_seen",
            json!(false),
            json!(true),
            1,
        ),
        (
            "CENTENNIAL_PUZZLE",
            "observer_trigger_seen",
            json!(false),
            json!(true),
            1,
        ),
    ]
}

#[test]
fn live_relic_transitions_depend_only_on_current_public_witness() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    for (id, field, ready, spent, spent_counter) in relic_witness_cases() {
        let mut raw = base(Context::Combat);
        let mut relic = json!({"id":id, "counter":999, "status":"normal"});
        relic[field] = ready.clone();
        raw["run_state"]["relics"] = json!([relic]);
        assert!(
            observation::sanitize_live(&raw, Context::Combat).is_err(),
            "{id}"
        );
        raw["capabilities"]["spiremind_relic_witness"] = json!(1);
        for (index, (witness, expected)) in [(ready.clone(), 0), (spent, spent_counter), (ready, 0)]
            .into_iter()
            .enumerate()
        {
            if id == "LIZARD_TAIL" && index == 2 {
                break;
            }
            raw["state_id"] = json!(index + 1);
            raw["run_state"]["relics"][0][field] = witness;
            let mut reconnected = Session::new(index as u64 + 10);
            let position = pos(reconnected.accept(&raw).unwrap());
            let obs = reconnected.observe(&raw, position).unwrap();
            assert!(obs.board["run_state"]["relics"][0].get("counter").is_none());
            assert_eq!(
                obs.board,
                sanitize(&obs.board, Context::Combat).unwrap().board
            );
            let rebuilt = engine::reconstruct(&obs).unwrap().combat.unwrap();
            assert_eq!(
                rebuilt.relics.iter().next().unwrap().counter,
                expected,
                "{id}"
            );
        }
        raw["run_state"]["relics"][0][field] = Value::Null;
        assert!(
            observation::sanitize_live(&raw, Context::Combat).is_err(),
            "{id}"
        );
    }
}

#[test]
#[ignore = "requires the pinned Instinct weights"]
fn model_smoke_public_relic_witness_parity() {
    use sts2_e2e::build::Scope;
    use sts2_wire::emit;
    let _scope = Scope::enter(model::BUILD);
    let net = model::load(&model::default_weights()).unwrap();
    for (id, field, ready, spent, used) in relic_witness_cases() {
        for (public, counter) in [(ready, 0), (spent, used)] {
            let mut raw = base(Context::Combat);
            let mut relic = json!({"id":id, "counter":999});
            relic[field] = public;
            raw["capabilities"]["spiremind_relic_witness"] = json!(1);
            raw["run_state"]["relics"] = json!([relic]);
            let obs = observation::sanitize_live(&raw, Context::Combat).unwrap();
            let mut state = engine::reconstruct(&obs).unwrap();
            let actions = emit::legal_actions(state.combat.as_ref().unwrap());
            let mut oracle = state.clone();
            oracle
                .combat
                .as_mut()
                .unwrap()
                .relics
                .iter_mut()
                .next()
                .unwrap()
                .counter = counter;
            assert_eq!(
                actions,
                emit::legal_actions(oracle.combat.as_ref().unwrap())
            );
            let actual = engine::checked_decision(&obs, &mut state, &actions).unwrap();
            let expected = engine::checked_decision(&obs, &mut oracle, &actions).unwrap();
            assert_eq!(actual.classes, expected.classes, "{id}");
            assert_eq!(actual.members, expected.members, "{id}");
            let a = model::observed_combat_row(&net, &actual, &state).unwrap();
            let b = model::observed_combat_row(&net, &expected, &oracle).unwrap();
            assert!(a == b, "{id}");
            assert_eq!(
                net.try_logits(&a).unwrap(),
                net.try_logits(&b).unwrap(),
                "{id}"
            );
        }
    }
}

#[test]
fn sword_of_stone_counter_has_same_polarity_in_run_and_combat() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let mut raw = base(Context::Combat);
    raw["run_state"]["relics"] = json!([{"id":"SWORD_OF_STONE","counter":2}]);
    let obs = observation::sanitize_live(&raw, Context::Combat).unwrap();
    let state = engine::reconstruct(&obs).unwrap();
    assert_eq!(
        state.run_state.relic_counters[&sts2_core::RelicId::SwordOfStone],
        3
    );
    assert_eq!(
        state.combat.unwrap().relics.iter().next().unwrap().counter,
        3
    );
    for context in [Context::CardReward, Context::Map] {
        let mut raw = base(context);
        raw["run_state"]["relics"] = json!([{"id":"SWORD_OF_STONE","counter":2}]);
        let obs = observation::sanitize_live(&raw, context).unwrap();
        let state = engine::reconstruct(&obs).unwrap();
        assert_eq!(
            state.run_state.relic_counters[&sts2_core::RelicId::SwordOfStone],
            3
        );
    }
}

#[test]
fn imbalanced_accepts_only_rock_and_derives_dizzy_from_current_stun() {
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let mut raw = base(Context::Combat);
    raw["enemies"][0]["powers"] = json!([{"id":"IMBALANCED","name":"Imbalanced","amount":1,
        "display_amount":1,"observer_visible":true}]);
    assert!(observation::sanitize_live(&raw, Context::Combat).is_err());
    for id in ["BOWLBUG_ROCK", "BowlbugRock"] {
        raw["enemies"][0]["id"] = json!(id);
        raw["enemies"][0]["intents"] = json!([{"kind":"StunIntent","intent_type":"Stun"}]);
        let obs = observation::sanitize_live(&raw, Context::Combat).unwrap();
        let (wire, warnings) = engine::combat_wire(&obs.board, 0).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(wire["encounter"][0]["move_state"], "DIZZY");
    }
}

#[test]
fn live_power_tooltip_requires_explicit_public_provenance() {
    let mut raw = base(Context::Combat);
    raw["player"]["powers"] = json!([
        {"id":"CRIMSON_MANTLE","name":"Crimson Mantle","amount":17,"display_amount":17,
         "observer_visible":true,"vars":{"SelfDamage":99}},
        {"id":"SELF_FORMING_CLAY","name":"Self-Forming Clay","amount":6,"display_amount":6,"observer_visible":true},
        {"id":"PYRE","name":"Pyre","amount":2,"display_amount":2,"observer_visible":true},
        {"id":"FREE_ATTACK","name":"Free Attack","amount":2,"display_amount":2,"observer_visible":true}
    ]);
    assert!(observation::sanitize_live(&raw, Context::Combat).is_err());
    raw["player"]["powers"][0]["observer_self_damage"] = json!(2);
    assert!(observation::sanitize_live(&raw, Context::Combat).is_err());
    raw["capabilities"]["spiremind_power_tooltip"] = json!(1);
    let obs = observation::sanitize_live(&raw, Context::Combat).unwrap();
    assert!(obs.board["player"]["powers"][0].get("vars").is_none());
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let (wire, warnings) = engine::combat_wire(&obs.board, 0).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(wire["player"]["powers"][0]["counter"], 2);
}

#[test]
fn targeted_potion_requires_current_observed_legal_enemy_indices() {
    let mut raw = base(Context::Combat);
    raw["capabilities"]["spiremind_potion_targets"] = json!(1);
    raw["potions"][0] = json!({"slot":0,"empty":false,"id":"FIRE_POTION","name":"Fire Potion",
        "usage":"CombatOnly","can_use":true,"target_type":"AnyEnemy","requires_target":true,
        "valid_target_indices":[0,2]});
    raw["run_state"]["potions"] = raw["potions"].clone();
    raw["available_actions"] = json!(["PLAY", "END_TURN", "POTION"]);
    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    let obs = observation::sanitize_live(&raw, Context::Combat).unwrap();
    let rm = engine::reconstruct(&obs).unwrap();
    let (_, actions) = engine::checked_actions(&obs, &rm).unwrap();
    let targets = actions
        .iter()
        .filter(|a| a["action"]["kind"] == "potion")
        .map(|a| a["action"]["target"]["combat_id"].clone())
        .collect::<Vec<_>>();
    assert_eq!(targets, vec![json!(91), json!(93)]);
    for bad in [json!([0]), json!([0, 1, 2]), json!([0, 0, 2]), Value::Null] {
        raw["potions"][0]["valid_target_indices"] = bad;
        raw["run_state"]["potions"] = raw["potions"].clone();
        let obs = observation::sanitize_live(&raw, Context::Combat).unwrap();
        assert!(engine::checked_actions(&obs, &rm).is_err());
    }
}

#[test]
fn simulator_compatibility_structural_suite() {
    let result = super::compatibility::run(None, 1, 95).unwrap();
    assert_eq!(result["campaign"]["source"], "simulator_derived");
    assert_eq!(result["campaign"]["live_validate_count"], 0);
    assert_eq!(
        result["campaign"]["parity_checks"]["same_public_projection_after_redeal"],
        8
    );
    assert!(result["campaign"]["unique"].as_u64().unwrap() >= 20);
    assert!(
        result["campaign"]["outcomes"]["structural_ok"]
            .as_u64()
            .unwrap()
            > 0
    );
    let targeted = &result["configured_fights"]["CORPSE_SLUGS_NORMAL"];
    assert!(targeted["multiple_enemies"].as_u64().unwrap() > 0);
    assert!(targeted["modified_cards"].as_u64().unwrap() > 0);
    assert_eq!(
        targeted["parity_checks"]["same_public_projection_after_redeal"],
        8
    );
}

#[test]
fn matrix_uses_the_model_build_registry() {
    let matrix = super::compatibility::power_matrix();
    let ids: std::collections::BTreeSet<_> = matrix["powers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    let upstream: std::collections::BTreeSet<_> = sts2_core::PowerKind::all_for(model::BUILD)
        .iter()
        .map(|kind| kind.python_name())
        .collect();
    assert_eq!(ids, upstream);
    assert_eq!(matrix["powers"].as_array().unwrap().len(), upstream.len());
    assert!(ids.contains("AMBERGRIS"));
    assert!(!ids.contains("AIM") && !ids.contains("OUTBREAK"));
}

#[test]
#[ignore = "requires the pinned Instinct weights"]
fn compatibility_model_smoke_simulator_policy_parity() {
    let net = model::load(&model::default_weights()).unwrap();
    let result = super::compatibility::run(Some(&net), 1, 95).unwrap();
    let campaign = &result["campaign"];
    assert!(
        campaign["parity_checks"]["exact_masked_tokens"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        campaign["parity_checks"]["logits_within_1e_5"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(campaign["outcomes"]["ok"].as_u64().unwrap() > 0);
    assert_eq!(campaign["live_validate_count"], 0);
}

#[test]
fn synthetic_schema_and_game_gates() {
    for (path, value, code) in [
        (
            "/game_version",
            json!("v0.111.2"),
            "incompatible_game_version",
        ),
        (
            "/game_version",
            json!("v0.113.0"),
            "incompatible_game_version",
        ),
        ("/mod_version", json!("0.11.9"), "schema_mismatch"),
        ("/player_count", json!(2), "unsupported_run"),
        ("/run_state/game_mode", json!("blitz"), "unsupported_run"),
        ("/run_state/character", json!("FOOL"), "unsupported_run"),
        ("/run_state/ascension", json!(11), "unsupported_ascension"),
        ("/run_state/ascension", json!(255), "unsupported_ascension"),
        ("/can_skip", Value::Null, "schema_mismatch"),
        ("/cards/0/upgrade_level", json!(7), "schema_mismatch"),
    ] {
        let mut b = base(Context::CardReward);
        *b.pointer_mut(path).unwrap() = value;
        assert_eq!(
            sanitize(&b, Context::CardReward).err().unwrap().code,
            code,
            "{path}"
        );
    }
    let mut b = base(Context::CardReward);
    b["run_state"]["surprise"] = json!(1);
    assert_eq!(
        sanitize(&b, Context::CardReward).err().unwrap().code,
        "unknown_field"
    );
    b["advice_for"] = json!("event");
    assert_eq!(observation::context(&b).unwrap(), Context::Event);
    assert!(matches!(observation::sanitize_live(&b, Context::Event),
        Err(err) if err.code == "event_producer_required"));
    b["advice_for"] = json!("treasure");
    assert_eq!(
        observation::context(&b).unwrap_err().code,
        "unsupported_state"
    );
}

fn pos(event: Event) -> Position {
    if let Event::Observation(p) = event {
        p
    } else {
        panic!("expected advisor observation")
    }
}

#[test]
fn synthetic_map_correlation_and_reconnect_are_fail_closed() {
    let mut s = Session::new(10);
    let map = base(Context::Map);
    let p = pos(s.accept(&map).unwrap());
    assert!(s.observe(&map, p).is_ok());
    assert!(matches!(s.accept(&map).unwrap(), Event::Ignore));
    let mut old = map.clone();
    old["state_id"] = json!(10);
    assert_eq!(s.accept(&old).err().unwrap().code, "schema_mismatch");
    assert!(matches!(
        s.accept(&json!({"type":"snapshot_saved","snapshot_id":"discarded"}))
            .unwrap(),
        Event::Invalidate("snapshot_saved")
    ));
    let acted = json!({"type":"human_action","decision_type":"map_select","advice_request_id":"a4","position_id":11,"choice":{"index":1}});
    assert!(matches!(
        s.accept(&acted).unwrap(),
        Event::Invalidate("player_action")
    ));
    let mut fight = base(Context::Combat);
    fight["request_id"] = json!("a5");
    fight["state_id"] = json!(13);
    fight.as_object_mut().unwrap().remove("map");
    let p = pos(s.accept(&fight).unwrap());
    assert_eq!(
        s.observe(&fight, p).unwrap().board["map"]["current"],
        json!({"col":4,"row":1})
    );
    let mut new = Session::new(11);
    let p = pos(new.accept(&fight).unwrap());
    assert_eq!(
        new.observe(&fight, p).err().unwrap().code,
        "missing_visible_map"
    );
    assert!(matches!(
        s.accept(&json!({"type":"game_over"})).unwrap(),
        Event::Invalidate("run_boundary")
    ));
    assert_eq!(
        s.observe(&fight, p).err().unwrap().code,
        "missing_visible_map"
    );
}

#[test]
fn synthetic_latest_state_gate_handles_races_and_ttl() {
    let p = |session, state_id| Position {
        session,
        state_id,
        request_id: state_id,
    };
    let mut latest = Latest::default();
    let received = Instant::now();
    let ttl = Duration::from_millis(500);
    latest.new_position(p(1, 1), received);
    assert!(latest.valid(p(1, 1), received, ttl));
    latest.new_position(p(1, 2), received);
    assert!(!latest.valid(p(1, 1), received, ttl));
    assert!(!latest.valid(p(1, 2), received + ttl, ttl));
    latest.new_position(p(2, 2), received);
    assert!(!latest.valid(p(1, 2), received, ttl));
    assert!(latest.valid(p(2, 2), received, ttl));
}

#[test]
fn synthetic_position_lease_lasts_ten_seconds_and_cannot_revive() {
    let mut session = Session::new(7);
    let mut latest = Latest::default();
    let observation = base(Context::Map);
    let position = pos(session.accept(&observation).unwrap());
    let at = Instant::now();
    let ttl = Duration::from_millis(1500);
    latest.new_position(position, at);
    assert!(!latest.confirmed);
    let confirm = |seq, state_id| json!({"type":"spiremind_confirm","request_id":"a4","state_id":state_id,"lease_seq":seq});
    for seq in 1..=22 {
        let Event::Confirm(p, n) = session.accept(&confirm(seq, 11)).unwrap() else {
            panic!("fresh confirmation expected");
        };
        assert_eq!(n, seq);
        assert!(latest.confirm(p, at + Duration::from_millis(500 * n), ttl));
        assert!(latest.pending.is_none());
    }
    assert!(latest.confirmed);
    assert!(latest.valid(position, at + Duration::from_secs(11), ttl));
    assert!(matches!(
        session.accept(&confirm(22, 11)).unwrap(),
        Event::Ignore
    ));
    assert!(matches!(
        session.accept(&confirm(23, 10)).unwrap(),
        Event::Ignore
    ));
    assert!(matches!(
        session.accept(&json!({"type":"pong"})).unwrap(),
        Event::Ignore
    ));
    assert!(!latest.confirm(position, at + Duration::from_millis(12500), ttl));
    let close = json!({"type":"spiremind_withdraw","request_id":"a4","state_id":11});
    assert!(matches!(session.accept(&close).unwrap(), Event::Withdraw(p) if p == position));
    assert!(matches!(
        Session::new(8).accept(&confirm(24, 11)).unwrap(),
        Event::Ignore
    ));
    assert!(!Latest::default().confirm(position, at, ttl));
}

#[test]
fn synthetic_live_requires_local_build_manifest() {
    assert!(crate::Cli::try_parse_from(["spire", "live"]).is_err());
    assert!(crate::Cli::try_parse_from(["spire", "live", "--game-version", "v0.111.1"]).is_err());
    assert!(
        crate::Cli::try_parse_from(["spire", "live", "--release-info", "release_info.json"])
            .is_ok()
    );
}

#[test]
fn synthetic_combat_recovers_only_from_a_confirmed_visible_map() {
    let mut fight = base(Context::Combat);
    let mut session = Session::new(12);
    let p = pos(session.accept(&fight).unwrap());
    assert!(session.observe(&fight, p).is_ok());
    fight["map"]["current"] = json!({"col":4,"row":1});
    assert_eq!(
        session.observe(&fight, p).err().unwrap().code,
        "missing_visible_map"
    );
}

#[test]
fn synthetic_bounded_frame_reader_handles_fragments_and_eof() {
    let mut input = Cursor::new(b"abc\r\ndef\nrest");
    let mut reader = Frames::default();
    assert!(matches!(reader.read(&mut input).unwrap(),Receive::Frame(v,_) if v==b"abc"));
    assert!(matches!(reader.read(&mut input).unwrap(),Receive::Frame(v,_) if v==b"def"));
    assert_eq!(
        reader.read(&mut input).err().unwrap().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    let mut huge = Cursor::new(vec![b'x'; MAX_FRAME + 1]);
    assert_eq!(
        Frames::default().read(&mut huge).err().unwrap().kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[test]
fn synthetic_transport_writes_only_advice_ack_and_refuses_autopilot() {
    struct Duplex {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }
    impl Read for Duplex {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(out)
        }
    }
    impl Write for Duplex {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.output.write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut live = Live {
        native_current: false,
        latest: Mutex::new(Latest::default()),
        cache: Mutex::new(None),
        blocked_corpus: Mutex::new(None),
        wake: Condvar::new(),
        plan_wake: None,
        terminal: Terminal { json: true },
        ttl: Duration::from_secs(1),
    };
    let mut duplex = Duplex {
        input: Cursor::new(b"{\"type\":\"combat_action\",\"request_id\":\"3\"}\n".to_vec()),
        output: Vec::new(),
    };
    assert_eq!(
        live.serve(&mut duplex, 1, "v0.111.1").unwrap_err().code,
        "non_advisor_frame"
    );
    assert!(duplex.output.is_empty());
    let mut advisor = base(Context::Map);
    advisor.as_object_mut().unwrap().remove("capabilities");
    duplex.input = Cursor::new(format!("{advisor}\n").into_bytes());
    assert_eq!(
        live.serve(&mut duplex, 1, "v0.111.1").unwrap_err().code,
        "lease_not_supported"
    );
    assert!(duplex.output.is_empty());
    advisor["capabilities"] = json!({"spiremind_lease":1});
    duplex.input = Cursor::new(format!("{advisor}\n").into_bytes());
    assert_eq!(
        live.serve(&mut duplex, 1, "v0.111.1").unwrap_err().code,
        "power_visibility_not_supported"
    );
    assert!(duplex.output.is_empty());
    advisor["capabilities"] = json!({"spiremind_lease":1,"spiremind_power_visibility":1});
    advisor["advice_for"] = json!("shop");
    duplex.input = Cursor::new(format!("{advisor}\n").into_bytes());
    live.serve(&mut duplex, 1, "v0.111.1").unwrap();
    let reply: Value = serde_json::from_slice(&duplex.output).unwrap();
    let supported = &reply["capabilities"];
    assert_eq!(supported["coach"], 2);
    assert_eq!(supported["spiremind_lease"], 1);
    let targets = supported["instinct"].as_array().unwrap();
    assert_eq!(targets.len(), 10);
    for character in ["Ironclad", "Silent", "Defect", "Regent", "Necrobinder"] {
        for version in ["v0.111.0", "v0.111.1"] {
            assert!(targets.contains(&json!({"character":character,"game_version":version})));
        }
    }
    assert_eq!(
        reply,
        json!({"action":"advice","request_id":"a4","state_id":11,"advice":{"hand_back":"SpireMind terminal only"},"capabilities":supported})
    );
    let ack = serde_json::to_value(Ack::for_position(
        Position {
            session: 1,
            state_id: 42,
            request_id: 3,
        },
        false,
    ))
    .unwrap();
    assert_eq!(
        ack,
        json!({"action":"advice","request_id":"a3","state_id":42,"advice":{"hand_back":"SpireMind terminal only"},"capabilities":supported})
    );
    advisor["advice_for"] = json!("map_select");
    duplex.output.clear();
    duplex.input = Cursor::new(format!("{advisor}\n{{\"type\":\"spiremind_confirm\",\"request_id\":\"a4\",\"state_id\":11,\"lease_seq\":1}}\n{{\"type\":\"spiremind_withdraw\",\"request_id\":\"a4\",\"state_id\":11}}\n").into_bytes());
    live.serve(&mut duplex, 2, "v0.111.1").unwrap();
    assert_eq!(
        duplex.output.iter().filter(|&&byte| byte == b'\n').count(),
        1
    );
    let latest = live.latest.lock().unwrap();
    assert!(latest.position.is_none() && latest.pending.is_none() && !latest.confirmed);
    drop(latest);
    let native = native_board();
    duplex.output.clear();
    duplex.input = Cursor::new(format!("{native}\n").into_bytes());
    assert_eq!(
        live.serve(&mut duplex, 3, "v0.111.1").unwrap_err().code,
        "producer_profile"
    );
    assert!(duplex.output.is_empty());
    live.native_current = true;
    duplex.input = Cursor::new(format!("{advisor}\n").into_bytes());
    assert_eq!(
        live.serve(&mut duplex, 3, "v0.111.1").unwrap_err().code,
        "producer_profile"
    );
    assert!(duplex.output.is_empty());
    duplex.input = Cursor::new(format!("{native}\n").into_bytes());
    live.serve(&mut duplex, 3, "v0.111.1").unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&duplex.output).unwrap(),
        reply
    );
    let latest = live.latest.lock().unwrap();
    let admitted = &latest.pending.as_ref().unwrap().observation.board;
    assert_eq!(admitted["native_current"], 1);
    assert!(admitted.get("rng").is_none());
}

#[test]
fn synthetic_cancelled_result_never_enters_reuse_cache() {
    let live = Live {
        native_current: false,
        latest: Mutex::new(Latest::default()),
        cache: Mutex::new(None),
        blocked_corpus: Mutex::new(None),
        wake: Condvar::new(),
        plan_wake: None,
        terminal: Terminal { json: true },
        ttl: Duration::from_secs(1),
    };
    let now = Instant::now();
    let mut latest = Latest::default();
    let p = Position {
        session: 1,
        state_id: 1,
        request_id: 1,
    };
    latest.new_position(p, now);
    latest.completed = Some((
        now,
        json!({"status":"ok","observation_id":"test","reused":false,"forward_ms":1}),
    ));
    live.publish(&mut latest, now);
    assert!(live.cache.lock().unwrap().is_none());
    live.clear(&mut latest, "producer_withdraw");
    assert!(!latest.confirm(p, now, live.ttl));
    live.publish(&mut latest, now);
    assert!(live.cache.lock().unwrap().is_none());
    let p = Position {
        state_id: 2,
        request_id: 2,
        ..p
    };
    latest.new_position(p, now);
    latest.completed = Some((
        now,
        json!({"status":"ok","observation_id":"test","reused":false,"forward_ms":1}),
    ));
    assert!(latest.confirm(p, now, live.ttl));
    live.publish(&mut latest, now);
    let cache = live.cache.lock().unwrap();
    let saved = cache.as_ref().unwrap();
    assert_eq!(saved.observation_id, "test");
    assert!(saved.result.get("forward_ms").is_none());
}

#[test]
fn hud_caps_require_native_opt_in_and_project_only_class_representatives() {
    let p = Position {
        session: 2,
        state_id: 11,
        request_id: 4,
    };
    let ack = serde_json::to_value(Ack::for_position(p, true)).unwrap();
    assert_eq!(ack["capabilities"]["spiremind_hud"], 1);
    assert!(ack["advice"].get("best").is_none());
    let report = json!({
        "status":"ok","context":"combat","forward_ms":4.2,"receive_to_result_ms":19.0,
        "legal_actions":[
            {"action_id":0,"action":{"kind":"play","card":{"hand_index":0,"instance_id":50,"id":"BASH"},
                "target":{"enemy_index":0,"combat_id":22,"name":"unused"}}},
            {"action_id":1,"action":{"kind":"play","card":{"hand_index":1,"instance_id":51,"id":"BASH"}}},
            {"action_id":2,"action":{"kind":"potion","id":"BLOCK_POTION","slot":2}},
            {"action_id":3,"action":{"kind":"end_turn"}},
            {"action_id":4,"action":{"kind":"end_turn"}}
        ],
        "recommendations":[
            {"representative_action_id":0,"action_ids":[0,1],"policy_probability":0.5},
            {"representative_action_id":2,"action_ids":[2],"policy_probability":0.3},
            {"representative_action_id":3,"action_ids":[3],"policy_probability":0.15},
            {"representative_action_id":4,"action_ids":[4],"policy_probability":0.05}
        ]
    });
    let frame = hud::result(p, &report).unwrap();
    assert_eq!(frame["request_id"], "a4");
    assert_eq!(frame["state_id"], 11);
    assert_eq!(frame["suggestions"].as_array().unwrap().len(), 3);
    assert_eq!(
        frame["suggestions"][0],
        json!({
            "display_kind":"card","hand_index":0,"instance_id":50,"card_id":"BASH",
            "enemy_index":0,"combat_id":22,"policy_probability":0.5
        })
    );
    assert_eq!(frame["suggestions"][1]["slot"], 2);
    assert_eq!(frame["suggestions"][2]["display_kind"], "end_turn");
    assert_eq!(hud::clear(p)["state_id"], 11);
    let mut newest = Latest::default();
    newest.new_position(p, Instant::now());
    newest.hud_result = Some(frame);
    newest.new_position(
        Position {
            state_id: 12,
            request_id: 5,
            ..p
        },
        Instant::now(),
    );
    assert!(newest.hud_result.is_none());
}

#[test]
fn toy_box_blocks_unconfirmed_wax_membership_and_ambiguous_counters() {
    let mut raw = base(Context::CardReward);
    raw["run_state"]["relics"] = json!([
        {"id":"TOY_BOX","is_wax":false,"is_melted":false,"counter":1},
        {"id":"RED_SKULL","is_wax":true,"is_melted":true},
        {"id":"BOOK_OF_FIVE_RINGS","is_wax":true,"is_melted":false},
        {"id":"PERMAFROST","is_wax":true,"is_melted":false},
        {"id":"VENERABLE_TEA_SET","is_wax":true,"is_melted":false},
        {"id":"MERCURY_HOURGLASS","is_wax":true,"is_melted":false}
    ]);
    let rebuild =
        |frame: &Value| engine::reconstruct(&sanitize(frame, Context::CardReward).unwrap());
    let rebuilt = rebuild(&raw).unwrap();
    assert_eq!(
        rebuilt.run_state.relic_counters[&sts2_core::RelicId::ToyBox],
        4
    );
    for (index, key, value) in [
        (0, "counter", json!(3)),
        (0, "counter", Value::Null),
        (0, "is_wax", json!(true)),
        (1, "is_wax", json!(false)),
        (3, "is_melted", json!(true)),
        (4, "id", json!("PERMAFROST")),
        (5, "is_melted", Value::Null),
    ] {
        let mut bad = raw.clone();
        bad["run_state"]["relics"][index][key] = value;
        assert!(rebuild(&bad).is_err(), "{index} {key}");
    }
    raw["run_state"]["relics"].as_array_mut().unwrap().pop();
    assert!(rebuild(&raw).is_err());
}

#[test]
fn live_does_not_infer_an_event_fight_or_an_entrance_reward() {
    let mut combat = native_board();
    combat["room_type"] = json!("Event");
    combat["current_room"] = json!("Event");
    combat["encounter_id"] = json!("PUNCH_OFF_EVENT_ENCOUNTER");
    assert!(native_current::sanitize(&combat).is_err());

    let mut reward = base(Context::CardReward);
    reward["floor"] = json!(1);
    reward["act"] = json!(1);
    reward["current_room"] = json!("Event");
    reward["map"]["visited"] = json!([]);
    reward["map"]["current"] = Value::Null;
    let obs = sanitize(&reward, Context::CardReward).unwrap();
    assert_eq!(
        engine::reconstruct(&obs).err().unwrap().code,
        "reconstruction"
    );
}

#[test]
fn live_ascension_admission_preserves_guards() {
    for level in 0..=11 {
        let mut combat = native_board();
        combat["run_state"]["ascension"] = json!(level);
        assert_eq!(native_current::sanitize(&combat).is_ok(), level <= 10);
        for context in [Context::Combat, Context::CardReward, Context::Map] {
            let mut board = base(context);
            board["run_state"]["ascension"] = json!(level);
            assert_eq!(sanitize(&board, context).is_ok(), level <= 10);
        }
    }
}

#[test]
#[ignore = "requires official Instinct weights; the Advisor-shaped observations are synthetic"]
fn live_model_smoke_synthetic_wire_real_instinct() {
    let net = model::load(&model::default_weights()).unwrap();
    let mut compound = base(Context::Combat);
    compound["enemies"][0]["intents"] = json!([
        {"kind":"SingleAttackIntent", "intent_type":"Attack", "damage":6, "hits":1},
        {"kind":"DefendIntent", "intent_type":"Defend"}
    ]);
    let report = engine::advise(&net, &sanitize(&compound, Context::Combat).unwrap()).unwrap();
    assert_eq!(report["status"], "ok");
    assert_eq!(report["legal_actions"].as_array().unwrap().len(), 5);
    compound["enemies"][0]["intents"][1]["intent_type"] = json!("Heal");
    assert_eq!(
        engine::advise(&net, &sanitize(&compound, Context::Combat).unwrap())
            .unwrap_err()
            .code,
        "reconstruction"
    );

    let mut entrance = base(Context::Map);
    entrance["act"] = json!(2);
    entrance["floor"] = json!(17);
    entrance["current_room"] = json!("Map");
    entrance["map"]["current"] = Value::Null;
    entrance["map"]["nodes"].as_array_mut().unwrap().remove(0);
    entrance["nodes"] = json!([{"col":3,"row":0,"type":"Ancient","index":0}]);
    let forced = engine::advise(&net, &sanitize(&entrance, Context::Map).unwrap()).unwrap();
    assert_eq!(forced["status"], "forced");
    assert_eq!(forced["legal_actions"][0]["action"]["room_type"], "Ancient");
    for ascension in 0..=10 {
        for c in [Context::Combat, Context::CardReward, Context::Map] {
            let mut b = base(c);
            b["run_state"]["ascension"] = json!(ascension);
            let o = sanitize(&b, c).unwrap();
            let result =
                engine::advise(&net, &o).unwrap_or_else(|e| panic!("{c:?} A{ascension}: {e:?}"));
            assert_eq!(result["status"], "ok");
            let legal = result["legal_actions"].as_array().unwrap();
            match c {
                Context::Combat => {
                    assert_eq!(legal.len(), 5);
                    assert!(
                        legal
                            .iter()
                            .any(|a| a["action"]["target"]["combat_id"] == 93)
                    );
                    assert!(
                        !legal
                            .iter()
                            .any(|a| a["action"]["target"]["combat_id"] == 92)
                    );
                    assert!(
                        legal
                            .iter()
                            .any(|a| a["action"]["card"]["effective_cost"] == 0)
                    );
                }
                Context::CardReward => {
                    assert!(legal.iter().any(|a| a["action"]["kind"] == "skip"));
                    check_strategy_impact(&o, &result);
                }
                Context::Map => assert_eq!(legal.len(), 2),
                Context::Shop
                | Context::ShopRemoval
                | Context::RestSite
                | Context::RestUpgrade
                | Context::Event
                | Context::CombatChoice
                | Context::RunOffer => {
                    unreachable!("SM-01 contexts only");
                }
            }
            assert!(result["forward_ms"].as_f64().unwrap() > 0.0);
            println!(
                "Synthetic {c:?} A{ascension}, real forward {:.3} ms",
                result["forward_ms"].as_f64().unwrap()
            );
        }
    }
    for ascension in 1..=3 {
        use sts2_core::AscensionLevel::{Poverty, SwarmingElites, WearyTraveler};
        let mut run = sts2_e2e::env::new_run_at(16_000_008, ascension);
        assert_eq!(run.ascension_level, ascension);
        assert!(run.run_state.has_ascension(SwarmingElites));
        assert_eq!(run.run_state.has_ascension(WearyTraveler), ascension >= 2);
        assert_eq!(run.run_state.has_ascension(Poverty), ascension == 3);
        assert!(run.run_state.map_ascension() >= 1);
        run.run_state.current_hp = run.run_state.max_hp - 20;
        assert_eq!(
            run.run_state.apply_ancient_event_heal(),
            if ascension == 1 { 20 } else { 16 }
        );
        let gold = run
            .run_state
            .append_encounter_gold_drop(sts2_core::runstate::RoomType::Monster, 1.0)
            .unwrap();
        assert!(if ascension == 3 {
            (7..=15).contains(&gold)
        } else {
            (10..=20).contains(&gold)
        });
        let mut b = native_board();
        b["run_state"]["ascension"] = json!(ascension);
        b["run_state"]["gold"] = json!(99 + gold);
        let observation = native_current::sanitize(&b).unwrap();
        let result = engine::advise(&net, &observation).unwrap();
        assert_eq!(result["status"], "ok");
        assert!(result["forward_ms"].as_f64().unwrap() > 0.0);
        println!(
            "Native-current Ironclad A{ascension}, real forward {:.3} ms",
            result["forward_ms"].as_f64().unwrap()
        );
    }
    let mut forced = base(Context::CardReward);
    forced["can_skip"] = json!(false);
    forced["cards"].as_array_mut().unwrap().truncate(1);
    let result = engine::advise(&net, &sanitize(&forced, Context::CardReward).unwrap()).unwrap();
    assert_eq!(result["status"], "forced");
    assert!(result.get("forward_ms").is_none() && result.get("recommendations").is_none());
    let mut mismatch = base(Context::Combat);
    mismatch["hand"][0]["valid_target_indices"] = json!([0]);
    assert_eq!(
        engine::advise(&net, &sanitize(&mismatch, Context::Combat).unwrap())
            .err()
            .unwrap()
            .code,
        "action_coverage"
    );
    let mut target = base(Context::Combat);
    target["hand"][0]["valid_target_indices"] = json!([0, 1]);
    assert_eq!(
        engine::advise(&net, &sanitize(&target, Context::Combat).unwrap())
            .err()
            .unwrap()
            .code,
        "action_coverage"
    );
    let correct = base(Context::Combat);
    let mut hidden = correct.clone();
    hidden["seed"] = json!("changed");
    hidden["draw_pile"]["cards"]
        .as_array_mut()
        .unwrap()
        .reverse();
    hidden["enemies"][0]["forecast"] = json!("changed");
    let infer = |board: &Value| {
        let mut result = engine::advise(&net, &sanitize(board, Context::Combat).unwrap()).unwrap();
        result.as_object_mut().unwrap().remove("forward_ms");
        result
    };
    assert_eq!(infer(&correct), infer(&hidden));
    let mut potion = base(Context::Combat);
    potion["potions"][0] = json!({"slot":0,"empty":false,"id":"SKILL_POTION","name":"Skill Potion","usage":"CombatOnly","target_type":"AnyPlayer","requires_target":false,"can_use":true});
    potion["run_state"]["potions"] = potion["potions"].clone();
    potion["available_actions"] = json!(["PLAY", "END_TURN", "POTION"]);
    let result = engine::advise(&net, &sanitize(&potion, Context::Combat).unwrap()).unwrap();
    assert!(
        result["legal_actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| {
                row["action"]["kind"] == "potion" && row["action"]["id"] == "SKILL_POTION"
            })
    );
    potion["potions"][0]["requires_target"] = json!(true);
    potion["run_state"]["potions"] = potion["potions"].clone();
    assert_eq!(
        engine::advise(&net, &sanitize(&potion, Context::Combat).unwrap())
            .unwrap_err()
            .code,
        "action_coverage"
    );
    let mut entrance = base(Context::Map);
    entrance["map"]["current"] = Value::Null;
    assert_eq!(
        engine::advise(&net, &sanitize(&entrance, Context::Map).unwrap()).unwrap()["status"],
        "ok"
    );
    entrance["map"]["nodes"].as_array_mut().unwrap().remove(0);
    entrance["nodes"] = json!([{"index":0,"col":3,"row":0,"type":"Monster"}]);
    let result = engine::advise(&net, &sanitize(&entrance, Context::Map).unwrap()).unwrap();
    assert_eq!(result["status"], "forced");
    assert_eq!(result["legal_actions"][0]["action"]["row"], 0);
    assert!(result.get("forward_ms").is_none());
    entrance["nodes"][0]["col"] = json!(2);
    assert!(engine::advise(&net, &sanitize(&entrance, Context::Map).unwrap()).is_err());
}
