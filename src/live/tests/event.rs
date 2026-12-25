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
    // Retain original resources for the SM-04.3 regression panel.
    if matches!(
        id,
        "ZEN_WEAVER"
            | "TEA_MASTER"
            | "LUMINOUS_CHOIR"
            | "MORPHIC_GROVE"
            | "CRYSTAL_SPHERE"
            | "RANWID_THE_ELDER"
            | "WELCOME_TO_WONGOS"
            | "ENDLESS_CONVEYOR"
    ) {
        run.run_state.gold = 300;
    }
    if matches!(
        id,
        "THE_FUTURE_OF_POTIONS" | "RANWID_THE_ELDER" | "STONE_OF_ALL_TIME"
    ) {
        use sts2_core::{RelicId, potions::PotionKind};
        run.run_state.potions = vec![PotionKind::BloodPotion, PotionKind::FirePotion];
        run.run_state.potion_slot_indices = vec![0, 1];
        run.run_state.relics.push(RelicId::Anchor);
    }
    if id == "RELIC_TRADER" {
        use sts2_core::RelicId;
        run.run_state.relics.extend([
            RelicId::Anchor,
            RelicId::BloodVial,
            RelicId::HappyFlower,
            RelicId::BagOfMarbles,
            RelicId::MealTicket,
        ]);
    }
    if id == "WAR_HISTORIAN_REPY" {
        let key = sts2_content::cards::spec_index::card_pod_from_id(
            sts2_core::cards::CardId::LanternKey,
            false,
        )
        .unwrap();
        run.run_state.master_deck.push(key);
    }
    if id == "SLIPPERY_BRIDGE" {
        let mut ids = std::collections::BTreeSet::new();
        run.run_state
            .master_deck
            .retain(|c| ids.insert(c.card_id.to_python_name()));
    }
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
        let Ok(obs) = observation::sanitize_live(&changed, Context::Event) else {
            continue;
        };
        let rebuilt = engine::reconstruct(&obs).unwrap();
        assert!(engine::checked_actions(&obs, &rebuilt).is_err(), "{field}");
    }
    let mut hidden = raw.clone();
    hidden["event_options"][0]["terms"]["future_gold"] = json!(999);
    assert!(observation::sanitize_live(&hidden, Context::Event).is_err());
}

fn declared_frame(run: &RunManager, page: &str, profile: &Value) -> Value {
    let mut raw = sim_observation::screen(run, Context::Map, &[]).unwrap();
    raw.as_object_mut().unwrap().remove("nodes");
    raw["advice_for"] = json!("event");
    raw["capabilities"] = json!({"spiremind_event":1,"spiremind_native_current":1,
        "spiremind_power_visibility":1,"spiremind_allchar":1});
    raw["event_id"] = json!(page.split_once(".pages.").unwrap().0);
    raw["event_page"] = json!(page);
    raw["event_trail"] = profile["after"]
        .as_str()
        .map_or_else(|| json!([]), |key| json!([format!("{key}.title")]));
    if let Some(trail) = profile["trail"].as_array() {
        raw["event_trail"] = json!(
            trail
                .iter()
                .map(|k| format!("{}.title", k.as_str().unwrap()))
                .collect::<Vec<_>>()
        );
    }
    let infos = run_wire::event_option_infos(run);
    let inputs = infos
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .rev()
        .enumerate()
        .map(|(index, (slot, info))| {
            let key = info["loc_key"].as_str().unwrap();
            let locked = format!("{key}_LOCKED");
            let key = if info["enabled"] == false && !profile["options"][&locked].is_null() {
                &locked
            } else {
                key
            };
            let declared = profile["options"][key]
                .as_object()
                .unwrap_or_else(|| panic!("Undeclared native option {key} for {page}"));
            let terms = declared
                .iter()
                .map(|(field, kind)| {
                    let observed = match kind.as_str().unwrap() {
                        "int" => info["vars"][field].clone(),
                        "potion_rarity" => json!(
                            info["title_vars"]["Rarity"]
                                .as_str()
                                .unwrap()
                                .to_ascii_uppercase()
                        ),
                        "potion" | "relic" | "offer_relic" | "unique_card" | "card_type"
                        | "card_rarity" => json!(
                            info["vars"][field]
                                .as_str()
                                .unwrap()
                                .trim_end_matches(".title")
                                .to_ascii_uppercase()
                        ),
                        fixed => json!(fixed.split_once(':').map_or(fixed, |(_, id)| id)),
                    };
                    (field.clone(), observed)
                })
                .collect::<serde_json::Map<_, _>>();
            json!({"index":index,"slot":slot,"key":key,"name":info["label"],"instance_id":100+slot,
                "enabled":info["enabled"],"lethal":false,"terms":terms})
        })
        .collect::<Vec<_>>();
    raw["event_options"] = json!(inputs);
    raw
}

fn advance(run: &mut RunManager, profile: &Value) {
    if let Some(trail) = profile["trail"].as_array() {
        for key in trail {
            let spec =
                sts2_content::events::dispatch::spec_for(run.run_state.current_event.unwrap());
            let visible = sts2_content::events::dispatch::present(&run.run_state).unwrap();
            let option = visible
                .iter()
                .find(|o| key == o.loc_key && o.enabled)
                .unwrap();
            let handler = spec
                .options
                .iter()
                .find(|o| o.option_id == option.option_id)
                .unwrap()
                .handler;
            assert!(!handler(&mut run.run_state).finished);
        }
        assert_eq!(usize::from(run.run_state.event_state.page), trail.len());
        assert!(run.run_state.event_state.scratch.is_empty());
    }
    if let Some(after) = profile["after"].as_str() {
        let infos = run_wire::event_option_infos(run);
        let slot = infos
            .as_array()
            .unwrap()
            .iter()
            .position(|o| o["loc_key"] == after)
            .unwrap();
        let before = run.run_state.clone();
        let actions = run_wire::available_actions(run);
        assert!(
            actions
                .as_array()
                .unwrap()
                .contains(&json!({"action":"event_choice","idx":slot}))
        );
        let _ = run.take_action(RunAction::EventChoice { idx: slot });
        assert_eq!(before.rng, run.run_state.rng);
        assert_eq!(before.gold, run.run_state.gold);
        assert_eq!(before.current_hp, run.run_state.current_hp);
        assert_eq!(before.max_hp, run.run_state.max_hp);
        assert_eq!(before.master_deck, run.run_state.master_deck);
        assert_eq!(before.relics, run.run_state.relics);
        assert_eq!(before.potions, run.run_state.potions);
    }
}

#[test]
fn event_declared_pages_match_the_pinned_registry_and_templates() {
    let _scope = Scope::enter(model::BUILD);
    let descriptions: Value = serde_json::from_str(include_str!(
        "../../../.local/upstream/sts2-pycli/localization_eng_v0.111.0/events.json"
    ))
    .unwrap();
    let mut failures = Vec::new();
    let matrix = include_str!("../../../docs/research/sm04-event-coverage.md");
    let covered = matrix
        .lines()
        .filter(|line| line.starts_with("| `"))
        .count();
    assert_eq!(covered, sts2_core::EventId::all().len());
    for event in sts2_core::EventId::all() {
        assert!(
            matrix
                .lines()
                .any(|line| line.starts_with(&format!("| `{event:?}` |"))),
            "Missing {event:?} in the event registry report"
        );
    }
    for (page, profile) in crate::live::event::contracts().as_object().unwrap() {
        let id = page.split_once(".pages.").unwrap().0;
        if let Err(failure) = std::panic::catch_unwind(|| {
            assert!(descriptions[page].is_string(), "{page}");
            for (key, terms) in profile["options"].as_object().unwrap() {
                let title = format!("{key}.title");
                let body = format!("{key}.description");
                assert!(descriptions[&title].is_string(), "{title}");
                let placeholders = [&title, &body]
                    .into_iter()
                    .flat_map(|key| descriptions[key].as_str().unwrap_or("").split('{').skip(1))
                    .map(|term| {
                        term.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .next()
                            .unwrap()
                    })
                    .filter(|term| !term.is_empty())
                    .collect::<std::collections::BTreeSet<_>>();
                assert_eq!(
                    placeholders,
                    terms
                        .as_object()
                        .unwrap()
                        .keys()
                        .filter(|k| *k != "TitleRarity")
                        .map(String::as_str)
                        .collect(),
                    "{key}"
                );
            }
            let mut reference = native_event(CharacterId::Ironclad, id);
            advance(&mut reference, profile);
            let observation = observation::sanitize_live(
                &declared_frame(&reference, page, profile),
                Context::Event,
            )
            .unwrap();
            let rebuilt = engine::reconstruct(&observation).unwrap();
            let (rows, _) = engine::checked_actions(&observation, &rebuilt)
                .unwrap_or_else(|e| panic!("{page}: {}", e.message));
            assert_eq!(rows, run_wire::available_actions(&reference));
        }) {
            failures.push((page, failure));
        }
    }
    assert!(
        failures.is_empty(),
        "failed pages: {:?}",
        failures.iter().map(|(page, _)| page).collect::<Vec<_>>()
    );
}

#[test]
#[ignore = "requires both pinned original weights"]
fn neow_model_smoke_uses_the_native_offer_graft_and_its_own_decision_type() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for &hero in sts2_e2e::env::characters_for(model::BUILD) {
        let net = models.selected(hero).unwrap();
        let mut original = native_event(hero, "NEOW");
        let preview = run_wire::neow_offers(&original).unwrap();
        let mut replica = original.clone();
        graft::set_neow_offers(&mut replica, &preview.0, &preview.1, &preview.2).unwrap();
        assert_eq!(run_wire::neow_offers(&replica).unwrap(), preview);
        let Next::Decision(expected) = Driver::new(0).peek(&mut original) else {
            panic!("Neow");
        };
        assert_eq!(expected.dtype, sts2_e2e::contracts::dt::NEOW);
        let Next::Decision(found) = Driver::new(0).peek(&mut replica) else {
            panic!("grafted Neow");
        };
        assert_eq!(found.actions, expected.actions);
        assert_eq!(found.classes, expected.classes);
        let a = model::policy_tokens(net, &found, &replica, &mut TokCache::new()).unwrap();
        let b = model::policy_tokens(net, &expected, &original, &mut TokCache::new()).unwrap();
        assert!(a == b, "{hero:?}");
        assert_eq!(
            model::forward(net, &found, &a.into()).unwrap().0,
            model::forward(net, &expected, &b.into()).unwrap().0
        );
    }
}

#[test]
#[ignore = "requires both pinned original weights"]
fn event_model_smoke_all_heroes_match_exact_native_pages() {
    let _scope = Scope::enter(model::BUILD);
    let mut models = model::LiveModels::new(model::load(&model::default_weights()).unwrap(), None);
    for &hero in sts2_e2e::env::characters_for(model::BUILD) {
        let net = models.selected(hero).unwrap();
        for (page, profile) in crate::live::event::contracts().as_object().unwrap() {
            let id = page.split_once(".pages.").unwrap().0;
            let mut original = native_event(hero, id);
            advance(&mut original, profile);
            let raw = declared_frame(&original, page, profile);
            let obs = observation::sanitize_live(&raw, Context::Event)
                .unwrap_or_else(|e| panic!("{hero:?} {page}: {}", e.message));
            let mut rebuilt =
                engine::reconstruct(&obs).unwrap_or_else(|e| panic!("{page}: {}", e.message));
            let (rows, actions) = engine::checked_actions(&obs, &rebuilt)
                .unwrap_or_else(|e| panic!("{hero:?} {page}: {}", e.message));
            assert_eq!(rows, run_wire::available_actions(&original), "{page}");
            for action in &actions {
                let item = &action["action"];
                let button = &raw["event_options"][item["offer_index"].as_u64().unwrap() as usize];
                assert_eq!(item["id"], button["key"]);
                assert_eq!(item["instance_id"], button["instance_id"]);
                assert_eq!(button["enabled"], true);
            }
            if actions.len() == 1 {
                assert_eq!(
                    engine::advise(net, &obs).unwrap()["status"],
                    "forced",
                    "{page}"
                );
                continue;
            }
            let found = engine::checked_decision(&obs, &mut rebuilt, &rows).unwrap();
            let Next::Decision(expected) = Driver::new(0).peek(&mut original) else {
                panic!("{id}");
            };

            assert_eq!(found.actions, expected.actions);
            assert_eq!(found.classes, expected.classes);
            assert_eq!(found.members, expected.members);
            let live_row =
                model::policy_tokens(net, &found, &rebuilt, &mut TokCache::new()).unwrap();
            let expected_row =
                model::policy_tokens(net, &expected, &original, &mut TokCache::new()).unwrap();
            assert!(live_row == expected_row, "{hero:?} {page} token parity");
            let (want, _) = model::forward(net, &expected, &expected_row.clone().into()).unwrap();
            let (got, _) = model::forward(net, &found, &live_row.into()).unwrap();
            assert_eq!(got, want);
            assert_eq!(
                json!(crate::contract::rank(&found.classes, &found.members, &got).unwrap()),
                json!(crate::contract::rank(&expected.classes, &expected.members, &want).unwrap())
            );
            for seed in [411, 9031] {
                let mut alternate = rebuilt.clone();
                alternate.run_state.rng =
                    sts2_core::run_rng_set::RunRngSet::new_for(model::BUILD, seed);
                // Keep the *public* roll unchanged across synthetic worlds.
                // Tinker Time already holds the two displayed types in scratch.
                if profile["rolled"] == true && profile["after"].is_null() {
                    crate::live::event::bind_offer(&obs.board, &mut alternate, None, seed)
                        .unwrap_or_else(|e| panic!("{page}: {}", e.message));
                }
                assert_eq!(engine::checked_actions(&obs, &alternate).unwrap().0, rows);
                let fresh = engine::checked_decision(&obs, &mut alternate, &rows).unwrap();
                let row =
                    model::policy_tokens(net, &fresh, &alternate, &mut TokCache::new()).unwrap();
                assert!(
                    row == expected_row,
                    "{hero:?} {page} uses a hidden event roll"
                );
                assert_eq!(model::forward(net, &fresh, &row.into()).unwrap().0, want);
            }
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

fn supported(raw: &Value) -> bool {
    observation::sanitize_live(raw, Context::Event)
        .and_then(|obs| {
            let run = engine::reconstruct(&obs)?;
            engine::checked_actions(&obs, &run)
        })
        .is_ok()
}

#[test]
fn event_zen_weaver_price_boundaries_and_button_identity() {
    let _scope = Scope::enter(model::BUILD);
    let page = "ZEN_WEAVER.pages.INITIAL.description";
    let profile = &crate::live::event::contracts()[page];
    for gold in [124, 125, 249, 250, 251] {
        let mut run = native_event(CharacterId::Ironclad, "ZEN_WEAVER");
        run.run_state.gold = gold;
        let mut raw = declared_frame(&run, page, profile);
        if gold == 124 {
            assert!(!supported(&raw));
            continue;
        }
        assert_eq!(raw["event_options"][0]["enabled"], gold >= 250);
        assert!(supported(&raw), "{gold}");
        for label in ["Техника дыхания", "Breathing Techniques"] {
            raw["event_options"][2]["name"] = json!(label);
            let obs = observation::sanitize_live(&raw, Context::Event).unwrap();
            let rebuilt = engine::reconstruct(&obs).unwrap();
            let (rows, actions) = engine::checked_actions(&obs, &rebuilt).unwrap();
            assert_eq!(rows, run_wire::available_actions(&run));
            assert_eq!(actions.len(), if gold >= 250 { 3 } else { 2 });
            assert!(actions.iter().any(|a| a["action"]["name"] == label
                && a["action"]["instance_id"] == 100
                && a["action"]["offer_index"] == 2));
        }
        for (index, field, value) in [
            (0, "enabled", json!(gold < 250)),
            (1, "slot", json!(2)),
            (1, "instance_id", json!(100)),
            (2, "terms", json!({"BreathingTechniquesCost":49})),
            (1, "lethal", json!(true)),
            (1, "key", json!("ZEN_WEAVER.pages.INITIAL.options.LOCKED")),
        ] {
            let mut bad = raw.clone();
            bad["event_options"][index][field] = value;
            assert!(!supported(&bad), "{gold} {field}");
        }
        raw["event_options"].as_array_mut().unwrap().pop();
        assert!(!supported(&raw));
    }
}

#[test]
fn event_late_trader_matches_all_three_pairs_and_rejects_duplicate_payment() {
    let _scope = Scope::enter(model::BUILD);
    let page = "RELIC_TRADER.pages.INITIAL.description";
    let mut run = native_event(CharacterId::Ironclad, "RELIC_TRADER");
    let version = run.run_state.game_version;
    run.run_state.relics = "BURNING_BLOOD LEAD_PAPERWEIGHT HAPPY_FLOWER JUZU_BRACELET
        BLOOD_VIAL MEAL_TICKET PENDULUM BAG_OF_PREPARATION ALCHEMICAL_COFFER BING_BONG
        AMETHYST_AUBERGINE SHOVEL KUSARIGAMA CLOAK_CLASP LORDS_PARASOL VENERABLE_TEA_SET
        REPTILE_TRINKET SCREAMING_FLAGON FRAGRANT_MUSHROOM CENTENNIAL_PUZZLE LANTERN
        STRAWBERRY RIPPLE_BASIN THE_ABACUS"
        .split_whitespace()
        .map(|name| graft::resolve_relic_id(name, version).unwrap())
        .collect();
    let mut raw = declared_frame(&run, page, &crate::live::event::contracts()[page]);
    for row in raw["event_options"].as_array_mut().unwrap() {
        row["terms"] = match row["slot"].as_u64().unwrap() {
            0 => json!({"TopRelicOwned":"RIPPLE_BASIN","TopRelicNew":"NUNCHAKU"}),
            1 => json!({"MiddleRelicOwned":"PENDULUM","MiddleRelicNew":"FESTIVE_POPPER"}),
            2 => json!({"BottomRelicOwned":"HAPPY_FLOWER","BottomRelicNew":"REGAL_PILLOW"}),
            _ => unreachable!(),
        };
    }
    assert!(supported(&raw));
    raw["event_options"][0]["terms"]["TopRelicOwned"] = json!("PENDULUM");
    assert!(!supported(&raw));
}

#[test]
fn event_dynamic_offers_reject_corrupt_terms_and_history() {
    let _scope = Scope::enter(model::BUILD);
    for (id, term) in [
        ("THE_FUTURE_OF_POTIONS", "TitleRarity"),
        ("THE_FUTURE_OF_POTIONS", "Type"),
        ("RANWID_THE_ELDER", "Potion"),
        ("LUMINOUS_CHOIR", "Gold"),
        ("SUNKEN_TREASURY", "SmallChestGold"),
        ("TEA_MASTER", "EmberTeaDescription"),
        ("RELIC_TRADER", "TopRelicNew"),
        ("SLIPPERY_BRIDGE", "RandomCard"),
    ] {
        let page = format!("{id}.pages.INITIAL.description");
        let run = native_event(CharacterId::Ironclad, id);
        let mut raw = declared_frame(&run, &page, &crate::live::event::contracts()[&page]);
        assert!(supported(&raw), "{id}");
        let button = raw["event_options"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|r| !r["terms"][term].is_null())
            .unwrap();
        button["terms"][term] = if button["terms"][term].is_number() {
            json!(9999)
        } else {
            json!("UNSEEN")
        };
        assert!(!supported(&raw), "{id} {term}");
    }
    for page in [
        "ABYSSAL_BATHS.pages.LINGER2.description",
        "TABLET_OF_TRUTH.pages.DECIPHER_2.description",
        "TINKER_TIME.pages.CHOOSE_CARD_TYPE.description",
    ] {
        let profile = &crate::live::event::contracts()[page];
        let mut run = native_event(CharacterId::Ironclad, page.split('.').next().unwrap());
        advance(&mut run, profile);
        let mut raw = declared_frame(&run, page, profile);
        assert!(supported(&raw), "{page}");
        raw["event_trail"][0] = json!("OTHER.title");
        assert!(!supported(&raw));
    }
}

#[test]
fn event_wongos_public_stock_alone_changes_bargain_preview() {
    let _scope = Scope::enter(model::BUILD);
    let mut run = native_event(CharacterId::Ironclad, "WELCOME_TO_WONGOS");
    let full = run_wire::event_option_infos_with(&run, true);
    let visible = graft::resolve_relic_id(
        full[1]["vars"]["RandomRelic"]
            .as_str()
            .unwrap()
            .trim_end_matches(".title"),
        model::BUILD,
    )
    .unwrap();
    let state = &mut run.run_state;
    state.relic_grab_bag_by_rarity.clear();
    state.relic_grab_bag_fallback = vec![visible];
    state.relic_grab_bag = vec![visible];
    let limited = run_wire::event_option_infos_with(&run, true);
    assert_eq!(full[1]["vars"], limited[1]["vars"]);
    assert_ne!(full[0]["relics_gained"], limited[0]["relics_gained"]);
    assert!(
        crate::live::event::contracts()["WELCOME_TO_WONGOS.pages.INITIAL.description"].is_null()
    );
}

#[test]
fn event_locked_scriptorium_costs_and_duplicate_card_guard() {
    let _scope = Scope::enter(model::BUILD);
    let page = "WATERLOGGED_SCRIPTORIUM.pages.INITIAL.description";
    for (gold, n) in [(54, 1), (55, 2), (98, 2), (99, 3)] {
        let mut run = native_event(CharacterId::Ironclad, "WATERLOGGED_SCRIPTORIUM");
        run.run_state.gold = gold;
        let mut raw = declared_frame(&run, page, &crate::live::event::contracts()[page]);
        let obs = observation::sanitize_live(&raw, Context::Event).unwrap();
        let rebuilt = engine::reconstruct(&obs).unwrap();
        let (rows, actions) = engine::checked_actions(&obs, &rebuilt).unwrap();
        assert_eq!(rows, run_wire::available_actions(&run));
        assert_eq!(actions.len(), n);
        if gold < 99 {
            raw["event_options"][0]["terms"]["PricklySpongeGold"] = json!(98);
            assert!(!supported(&raw));
        }
    }
    let page = "SLIPPERY_BRIDGE.pages.INITIAL.description";
    let mut run = native_event(CharacterId::Ironclad, "SLIPPERY_BRIDGE");
    run.run_state.master_deck.extend_from_within(..);
    let raw = declared_frame(&run, page, &crate::live::event::contracts()[page]);
    assert!(!supported(&raw));
}
