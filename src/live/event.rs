use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use serde_json::{Value, json};
use sts2_content::events::dispatch;
use sts2_core::run_manager::{Phase, RunAction, RunManager};
use sts2_core::{EventOptionInfo, EventVar, run_rng_set::RunRngSet};
use sts2_wire::{emit::run_manager as run_wire, graft};

use super::{
    engine::Action,
    observation::{boolean, list, number, schema, string},
};
use crate::{Failure, Result};

pub(super) fn contracts() -> &'static Value {
    static CONTRACTS: OnceLock<Value> = OnceLock::new();
    CONTRACTS.get_or_init(|| {
        serde_json::from_str(include_str!("../../patches/event-contracts.json"))
            .expect("checked event contracts")
    })
}

fn fail(detail: &str) -> Failure {
    Failure::new("event_observation", detail)
}

pub(super) fn project(b: &mut Value) -> Result<()> {
    if b["current_room"] != "Event" {
        return Err(fail("Event advice requires the active event room"));
    }
    let trail = list(b, "event_trail", 10)?;
    let page = string(b, "event_page")?;
    let id = string(b, "event_id")?;
    let contract = contracts()
        .get(page)
        .filter(|_| {
            page.split_once(".pages.")
                .is_some_and(|(event, _)| event == id)
        })
        .ok_or_else(|| fail("This event page has no exact reconstruction"))?;
    let after = contract["after"]
        .as_str()
        .map(|key| json!(format!("{key}.title")));
    let expected_trail = contract["trail"]
        .as_array()
        .map(|keys| {
            keys.iter()
                .map(|key| json!(format!("{}.title", key.as_str().unwrap())))
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| after.into_iter().collect());
    if trail != expected_trail {
        return Err(fail(
            "This event page does not match the observed choice history",
        ));
    }
    let mut identities = BTreeSet::new();
    let mut slots = BTreeSet::new();
    let mut visible = Vec::new();
    let expected = contract["options"]
        .as_object()
        .expect("checked event options");
    let shown = list(b, "event_options", 8)?;
    if shown.is_empty() || (shown.len() > expected.len() && id != "THE_FUTURE_OF_POTIONS") {
        return Err(fail("The displayed list is incomplete for this event page"));
    }
    let mut keys = BTreeSet::new();
    for (i, row) in shown.iter().enumerate() {
        let index = number(row, "index", 7)?;
        let slot = number(row, "slot", 7)?;
        let handle = number(row, "instance_id", i64::MAX as u64)?;
        let key = string(row, "key")?;
        if index != i as u64
            || handle == 0
            || !identities.insert(handle)
            || !slots.insert(slot)
            || slot >= shown.len() as u64
            || (!keys.insert(key) && id != "THE_FUTURE_OF_POTIONS")
        {
            return Err(schema("event option identity"));
        }
        // The game swaps to a distinct template when a choice locks.
        // Never accept the enabled template as the disabled one.
        if !boolean(row, "enabled")? && expected.contains_key(&format!("{key}_LOCKED")) {
            return Err(fail("Missing locked option key"));
        }
        let terms = row["terms"]
            .as_object()
            .ok_or_else(|| schema("event terms"))?;
        let option = expected
            .get(key)
            .and_then(Value::as_object)
            .ok_or_else(|| fail("The displayed option does not belong to this page"))?;
        if terms.len() != option.len()
            || !option.iter().all(|(name, kind)| {
                if kind == "int" {
                    terms
                        .get(name)
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n <= 100_000)
                } else {
                    let Some(value) = terms.get(name).and_then(Value::as_str) else {
                        return false;
                    };
                    match kind.as_str().unwrap_or_default() {
                        "potion" | "relic" | "unique_card" | "offer_relic" | "card_type"
                        | "card_rarity" | "potion_rarity" => {
                            !value.is_empty()
                                && value.len() <= 80
                                && value.bytes().all(|c| {
                                    c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_'
                                })
                        }
                        fixed => value == fixed.split_once(':').map_or(fixed, |(_, id)| id),
                    }
                }
            })
        {
            return Err(schema("visible event terms"));
        }
        visible.push(
            json!({"index":index,"slot":slot,"instance_id":handle,"key":key,
            "name":string(row,"name")?,"enabled":boolean(row,"enabled")?,
            "lethal":boolean(row,"lethal")?,"terms":terms}),
        );
    }
    b["event_options"] = json!(visible);
    Ok(())
}

pub(super) fn reconstruct(b: &Value, rm: &mut RunManager) -> Result<()> {
    graft::enter_event(rm, string(b, "event_id")?)
        .map_err(|_| fail("Upstream cannot reconstruct this event"))?;
    if b["event_id"] == "ZEN_WEAVER"
        && rm.run_state.gold < sts2_content::events::shared_wave_b::ZEN_WEAVER_MIN_GOLD
    {
        return Err(fail("Zen Weaver entry price not met"));
    }
    let profile = &contracts()[string(b, "event_page")?];
    if let Some(keys) = profile["trail"].as_array() {
        // Baths, Tablet and Dense Vegetation store only a page counter.
        // The observed HP, deck and rewards already reflect prior payments.
        rm.run_state.event_state.page = keys.len() as u8;
    }
    let rows = list(b, "event_options", 8)?;
    match string(b, "event_id")? {
        "WAR_HISTORIAN_REPY"
            if !rm
                .run_state
                .master_deck
                .iter()
                .any(|c| c.card_id == sts2_core::cards::CardId::LanternKey) =>
        {
            return Err(fail("Missing Lantern Key"));
        }
        "ENDLESS_CONVEYOR" => {
            let dish = rows
                .iter()
                .find(|r| r["slot"] == 0)
                .ok_or_else(|| fail("Missing dish"))?;
            let key = string(dish, "key")?;
            if !key.ends_with(".LOCKED")
                && !sts2_content::events::act2_hive::endless_conveyor_graft_dish(
                    &mut rm.run_state,
                    0,
                    key,
                )
            {
                return Err(fail("Unrecognized current dish"));
            }
        }
        "SLIPPERY_BRIDGE" => {
            let card = rows
                .iter()
                .find_map(|r| r["terms"]["RandomCard"].as_str())
                .ok_or_else(|| fail("Missing displayed card"))?;
            if rm
                .run_state
                .master_deck
                .iter()
                .filter(|c| c.card_id.to_python_name() == card)
                .count()
                != 1
            {
                return Err(fail("The displayed card must identify one instance"));
            }
        }
        "RELIC_TRADER" => bind_displayed_relics(rm, rows, profile)?,
        _ => {}
    }
    let after = profile["after"]
        .as_str()
        .map(|key| {
            run_wire::event_option_infos_with(rm, true)
                .as_array()
                .and_then(|options| {
                    options
                        .iter()
                        .position(|o| o["loc_key"] == key && o["enabled"] == true)
                })
                .ok_or_else(|| fail("Witnessed transition is unavailable upstream"))
        })
        .transpose()?;
    if profile["rolled"] == true {
        bind_offer(b, rm, after, 0)?;
    } else if let Some(idx) = after {
        advance(rm, idx)?;
    }
    Ok(())
}

// Limit the simulator's stock to the exact public relics on the buttons.
// No access to the game's future bag, even when previewing another option.
fn bind_displayed_relics(rm: &mut RunManager, rows: &[Value], profile: &Value) -> Result<()> {
    let state = &mut rm.run_state;
    let mut stock = BTreeMap::new();
    for row in rows {
        for (name, kind) in profile["options"][string(row, "key")?].as_object().unwrap() {
            if kind != "offer_relic" {
                continue;
            }
            let id = graft::resolve_relic_id(string(&row["terms"], name)?, state.game_version)
                .ok_or_else(|| fail("Unknown relic on event button"))?;
            if id.is_starter_rarity()
                || state.relics.contains(&id)
                || stock.values().any(|&old| old == id)
            {
                return Err(fail("Inconsistent displayed relic set"));
            }
            stock.insert(number(row, "slot", 7)?, id);
        }
    }
    state.relic_grab_bag_by_rarity.clear();
    state.relic_grab_bag_fallback = stock.into_values().collect();
    state
        .relic_grab_bag
        .clone_from(&state.relic_grab_bag_fallback);
    Ok(())
}

// Only declared transitions without resource changes. The simulator owns
// the intermediate state (including the two visible Tinker Time types).
fn advance(rm: &mut RunManager, idx: usize) -> Result<()> {
    let _ = rm.take_action(RunAction::EventChoice { idx });
    if rm.phase() != Phase::Event || rm.run_state.event_state.page != 1 {
        return Err(fail("Upstream did not reach the witnessed page"));
    }
    Ok(())
}

// Like the seedless Advisor, materialize *only* a public offer in a synthetic
// run. No game seed, nearest match, preview of rewards or future rollout.
pub(super) fn bind_offer(
    b: &Value,
    rm: &mut RunManager,
    after: Option<usize>,
    start: u64,
) -> Result<()> {
    use sts2_content::events::{act2_hive, shared_wave_b};
    let rows = list(b, "event_options", 8)?;
    let gold = |field: &str| {
        rows.iter()
            .find_map(|r| r["terms"][field].as_i64())
            .unwrap_or(-1) as i32
    };
    type Pair = fn(&RunRngSet) -> (i32, i32);
    let pair: Option<(Pair, _)> = match string(b, "event_id")? {
        "JUNGLE_MAZE_ADVENTURE" => Some((
            act2_hive::jungle_maze_gold_for,
            (gold("SoloGold"), gold("JoinForcesGold")),
        )),
        "SUNKEN_TREASURY" => Some((
            shared_wave_b::sunken_treasury_gold_for,
            (gold("SmallChestGold"), gold("LargeChestGold")),
        )),
        _ => None,
    };
    // The trader samples an ordered triple without replacement. Late runs
    // can have thousands of triples. Reject synthetic candidates cheaply
    // before constructing the complete run streams and rendering the offer.
    let trader = if b["event_id"] == "RELIC_TRADER" {
        let state = &rm.run_state;
        let pool: Vec<_> = state
            .relics
            .iter()
            .copied()
            .filter(|&id| sts2_content::relics::tradable::relic_is_tradable_in(state, id))
            .collect();
        let mut target = Vec::new();
        for (slot, field) in ["TopRelicOwned", "MiddleRelicOwned", "BottomRelicOwned"]
            .iter()
            .enumerate()
        {
            let row = rows
                .iter()
                .find(|r| r["slot"] == slot)
                .ok_or_else(|| fail("Missing trader slot"))?;
            let id = graft::resolve_relic_id(string(&row["terms"], field)?, state.game_version)
                .filter(|id| pool.contains(id) && !target.contains(id))
                .ok_or_else(|| fail("Invalid owned relic in trade"))?;
            target.push(id);
        }
        Some((pool, target))
    } else {
        None
    };
    let mut shuffled = Vec::new();
    let initial = after.map(|_| rm.clone());
    let limit = if trader.is_some() {
        65_536
    } else if pair.is_some() {
        20_000
    } else if after.is_some() {
        64
    } else {
        512
    };
    let mut named = RunRngSet::new_for(rm.run_state.game_version, 0);
    for n in start..start + limit {
        if let Some(base) = &initial {
            rm.clone_from(base);
        }
        // The pair helpers touch only named streams. Avoid constructing
        // all unrelated streams for every rejected pair.
        named.seed = n;
        if let Some((pool, target)) = &trader {
            shuffled.clone_from(pool);
            named.named("RELIC_TRADER").stable_shuffle_by_for(
                rm.run_state.game_version,
                &mut shuffled,
                &|a: sts2_core::RelicId, b: sts2_core::RelicId| {
                    a.to_python_name().cmp(b.to_python_name())
                },
            );
            if !shuffled.starts_with(target) {
                continue;
            }
        }
        if pair.is_some_and(|(roll, target)| roll(&named) != target) {
            continue;
        }
        rm.run_state.rng = RunRngSet::new_for(rm.run_state.game_version, n);
        if let Some(idx) = after {
            advance(rm, idx)?;
        }
        if let Some(opts) = dispatch::present(&rm.run_state)
            && opts.len() == rows.len()
            && rows
                .iter()
                .all(|r| matches_option(r, &opts[r["slot"].as_u64().unwrap() as usize]))
        {
            return Ok(());
        }
    }
    Err(fail("No exact synthetic match for the visible event offer"))
}

fn matches_option(row: &Value, info: &EventOptionInfo) -> bool {
    let key = row["key"].as_str().unwrap();
    let enabled = row["enabled"] == true;
    if enabled != info.enabled || (enabled && row["lethal"] == true) {
        return false;
    }
    let locked = !enabled && key.strip_suffix("_LOCKED") == Some(info.loc_key);
    if key != info.loc_key && !locked {
        return false;
    }
    let terms = row["terms"].as_object().unwrap();
    // dispatch::present backfills the base variables even on locked
    // variants. Their own localized schema sometimes renders only cost.
    // Some v0.111.1 options emit the same static and versioned
    // variables. Check both values and count each rendered name once.
    let mut matched = BTreeSet::new();
    for (field, var) in &info.vars {
        let Some(value) = terms.get(*field) else {
            // The belt supplies all four default fields for every dish.
            // Compare only the fields in this dish's verified template.
            if (key.starts_with("ENDLESS_CONVEYOR.pages.ALL.options.")
                && matches!(
                    *field,
                    "Gold" | "CaviarMaxHp" | "ClamRollHeal" | "GoldenFyshGold"
                ))
                || locked
                || (!enabled && key == "ZEN_WEAVER.pages.INITIAL.options.LOCKED")
            {
                continue;
            }
            return false;
        };
        let same = match var {
            EventVar::Int(n) => value == n,
            EventVar::Text(text) => {
                value
                    == &text
                        .trim_end_matches(".title")
                        .replace('\'', "")
                        .replace(' ', "_")
                        .to_ascii_uppercase()
            }
        };
        if !same {
            return false;
        }
        matched.insert(*field);
    }
    let mut count = matched.len();
    for (field, var) in &info.title_vars {
        let ("Rarity", EventVar::Text(rarity)) = (*field, var) else {
            return false;
        };
        if row["terms"]["TitleRarity"] != rarity.to_ascii_uppercase() {
            return false;
        }
        count += 1;
    }
    // Static localized witnesses validated by the producer and project().
    if key == "MORPHIC_GROVE.pages.INITIAL.options.GROUP"
        || (key.starts_with("TEA_MASTER.pages.INITIAL.options.") && !locked)
    {
        count += 1;
    }
    count == terms.len()
}

pub(super) fn actions(b: &Value, rm: &RunManager) -> Result<BTreeMap<Action, Value>> {
    let source = &b["event_options"];
    let shown = source.as_array().ok_or_else(|| schema("event options"))?;
    let native = dispatch::present(&rm.run_state)
        .ok_or_else(|| fail("The rebuilt event has no current options"))?;
    if shown.len() != native.len() {
        return Err(fail("Upstream and the current page differ in option count"));
    }
    let mut actions = BTreeMap::new();
    for row in shown {
        let slot = row["slot"].as_u64().unwrap();
        let Some(info) = native.get(slot as usize) else {
            return Err(fail("The visible event slot does not exist upstream"));
        };
        if !matches_option(row, info) {
            return Err(fail(
                "Event option identities, availability or visible terms differ",
            ));
        }
        if row["enabled"] == true {
            actions.insert(
                Action::EventChoice(slot),
                json!({
                    "kind":"event_option","id":row["key"],"name":row["name"],
                    "offer_index":row["index"],"instance_id":row["instance_id"],
                }),
            );
        }
    }
    Ok(actions)
}
