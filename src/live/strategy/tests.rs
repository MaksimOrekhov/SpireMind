use super::super::{hud, session::Position, sim_observation};
use super::*;
use sts2_content::cards::spec_index::card_pod_from_id;
use sts2_core::{CharacterId::*, cards::CardId};
use sts2_e2e::env::new_run_for;

fn board(cards: &[CardId]) -> Value {
    json!({"act":1,"run_state":{"character":"IRONCLAD","hp":70,"max_hp":80,"gold":140,
    "master_deck": cards.iter().map(|c|json!({"id":c.to_python_name(),"upgrade_level":0})).collect::<Vec<_>>(),
    "relics":[]}})
}

#[test]
fn simulator_projects_all_heroes_across_three_acts() {
    use CardId::*;
    let _scope = Scope::enter(BUILD);
    for (hero, pair, key) in [
        (Ironclad, [Inflame, TwinStrike], "strength"),
        (Silent, [BladeDance, AccuracyCard], "shiv"),
        (Defect, [Coolheaded, Defragment], "focus"),
        (Regent, [Glow, FallingStar], "stars"),
        (Necrobinder, [Bodyguard, Fetch], "osty"),
    ] {
        for act in 1..=3 {
            let mut run = new_run_for(663031 + i64::from(act), hero, 2);
            run.debug_park_at_act_entrance(act, i32::from(act - 1) * 16)
                .unwrap();
            let mut deck = run.run_state.master_deck.clone();
            if act >= 2 {
                for id in pair {
                    deck.push(card_pod_from_id(id, act == 3).unwrap());
                }
            }
            if act == 3 {
                for id in [FlashOfSteel, Finesse, Whirlwind] {
                    deck.push(card_pod_from_id(id, false).unwrap());
                }
            }
            run.debug_set_master_deck(deck);
            let b = sim_observation::screen(&run, Context::Map, &[]).unwrap();
            let v = report(&b).unwrap();
            let facts = &v["facts"];
            let cards = &run.run_state.master_deck;
            assert_eq!(facts["size"], cards.len());
            assert_eq!(
                facts["upgraded"],
                cards.iter().filter(|c| c.upgraded).count()
            );
            let fixed = facts["energy_curve"]
                .as_object()
                .unwrap()
                .values()
                .map(|n| n.as_u64().unwrap())
                .sum::<u64>();
            assert_eq!(
                fixed + facts["x_cost"].as_u64().unwrap() + facts["other_cost"].as_u64().unwrap(),
                cards.len() as u64
            );
            if act >= 2 {
                assert!(
                    v["interactions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|l| l["mechanism"] == key),
                    "{hero:?} {act} {facts}"
                );
            }
            if act == 3 {
                assert_eq!(facts["x_cost"], 1);
            }
            assert!(v["heuristics"].as_array().unwrap().len() <= 3);
        }
    }
}

#[test]
fn hybrid_has_independent_evidence_and_no_phantom_pairs() {
    use CardId::*;
    let _scope = Scope::enter(BUILD);
    for ids in [
        vec![Fusion, Defragment],
        vec![SummonForth],
        vec![AccuracyCard, AccuracyCard],
        vec![FeelNoPainCard],
    ] {
        assert_eq!(report(&board(&ids)).unwrap()["interactions"], json!([]));
    }
    let mut b = board(&[
        TwinStrike,
        BodySlam,
        ShrugItOff,
        BurningPact,
        FeelNoPainCard,
    ]);
    b["run_state"]["relics"] = json!([{"id":"VAJRA"}]);
    let links = report(&b).unwrap()["interactions"].clone();
    assert_eq!(links.as_array().unwrap().len(), 3);
    assert_eq!(links[1]["source_index"], 0);
    assert_eq!(links[1]["relic"], "VAJRA");
    for flag in [
        json!({"status":"disabled"}),
        json!({"is_melted":true}),
        json!({"is_wax":true}),
    ] {
        let r = &mut b["run_state"]["relics"][0];
        *r = flag;
        r["id"] = json!("VAJRA");
        assert_eq!(
            report(&b).unwrap()["interactions"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
}

#[test]
fn combat_cache_excludes_ephemeral_state_and_retires_stale_advice() {
    let mut obs = Observation {
        context: Context::Combat,
        board: board(&[CardId::Survivor]),
    };
    let answer = json!({"status":"ok"});
    let mut cache = Cache::default();
    let mut v = cache.view(&obs, &answer).unwrap();
    assert!(v["strength"].is_null());
    obs.board["draw_pile"] = json!({"cards":["new"]});
    obs.board["run_state"]["relics"] = json!([{"id":"TINGSHA","counter":8}]);
    v = cache.view(&obs, &answer).unwrap();
    assert!(v["strength"].is_object());
    let old = cache.0.as_ref().unwrap();
    assert!(old.relics[0].get("counter").is_none());
    let ptr = old.deck.cards.as_ptr();
    obs.board["run_state"]["relics"][0]["counter"] = json!(9);
    obs.board["hand"] = json!([]);
    assert_eq!(cache.view(&obs, &answer).unwrap(), v);
    assert_eq!(cache.0.as_ref().unwrap().deck.cards.as_ptr(), ptr);
    obs.board["run_state"]["hp"] = json!(5);
    let low = cache.view(&obs, &answer).unwrap();
    assert_ne!(low, v);
    obs.board["run_state"]["master_deck"][0]["upgrade_level"] = json!(1);
    assert_ne!(cache.view(&obs, &answer).unwrap()["facts"], low["facts"]);
    obs.context = Context::Map;
    obs.board["nodes"] = json!([{"type":"RestSite"},{"type":"Shop"}]);
    let view = cache.view(&obs, &answer).unwrap();
    assert!(
        view["tips"][0]["en"]
            .as_str()
            .unwrap()
            .contains("rest site")
    );
    assert!(view["tips"][1]["en"].as_str().unwrap().contains("140 gold"));
    obs.board["nodes"] = json!([{"type":"Unknown"}]);
    assert_ne!(cache.view(&obs, &answer).unwrap(), view);
    assert!(cache.view(&obs, &json!({"status":"blocked"})).is_none());
    obs.board["run_state"]["master_deck"][0]["id"] = json!("UNKNOWN_CARD");
    assert!(cache.view(&obs, &answer).is_none());
}

fn answer(action: Value) -> Value {
    json!({"status":"ok","context":"card_reward","recommendations":[{"representative_action_id":42,"policy_probability":0.8}],
     "legal_actions":[{"action_id":42,"action":action}]})
}

#[test]
fn only_checked_action_explained_without_changing_hud_pick() {
    let mut obs = Observation {
        context: Context::CardReward,
        board: board(&[CardId::Bash, CardId::TwinStrike]),
    };
    let b = &mut obs.board;
    b["cards"] = json!([{"id":"INFLAME","index":1,"upgrade_level":0}]);
    let mut result =
        answer(json!({"kind":"reward_card","id":"INFLAME","offer_index":1,"upgrade_level":0}));
    let pos = Position {
        session: 1,
        state_id: 1,
        request_id: 4,
    };
    let before = hud::result(pos, &result).unwrap();
    let mut cache = Cache::default();
    result["strategy"] = cache.view(&obs, &result).unwrap();
    assert!(
        result["strategy"]["impact"]["en"]
            .as_str()
            .unwrap()
            .contains("Strength")
    );
    let mut after = hud::result(pos, &result).unwrap();
    after.as_object_mut().unwrap().remove("strategy");
    assert_eq!(before, after);
    obs.board["cards"][0]["upgrade_level"] = json!(1);
    assert!(cache.view(&obs, &result).unwrap()["impact"].is_null());
    obs.context = Context::RestUpgrade;
    let upgrade = answer(json!({"kind":"rest_upgrade_pick","id":"BASH","deck_index":0}));
    assert!(
        cache.view(&obs, &upgrade).unwrap()["impact"]["en"]
            .as_str()
            .unwrap()
            .contains("8 → 10")
    );
    obs.context = Context::Shop;
    let buy = answer(
        json!({"kind":"shop_offer","shop_kind":"buy_relic","id":"VAJRA","price":80,"instance_id":71,"offer_index":1}),
    );
    obs.board["shop_slots"] = json!([{"index":1,"instance_id":71,"id":"VAJRA","price":80,"kind":"buy_relic","enabled":true}]);
    let view = cache.view(&obs, &buy).unwrap();
    assert!(view["impact"]["en"].as_str().unwrap().contains("60 gold"));
    obs.board["shop_slots"][0]["price"] = json!(95);
    assert!(cache.view(&obs, &buy).unwrap()["impact"].is_null());
    obs.board["shop_slots"][0]["price"] = json!(80);
    obs.board["shop_slots"][0]["instance_id"] = json!(72);
    assert!(cache.view(&obs, &buy).unwrap()["impact"].is_null());
    obs.context = Context::ShopRemoval;
    let remove = answer(json!({"kind":"shop_remove_pick","id":"BASH","price":75,"deck_index":0}));
    assert!(
        cache.view(&obs, &remove).unwrap()["impact"]["en"]
            .as_str()
            .unwrap()
            .contains("2 → 1")
    );
}
