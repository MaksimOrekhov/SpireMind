//! Adapt the visible merchant inventory to the original SHOP decision.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sts2_core::{GameVersion, run_manager::RunManager, shop::SHOP_ENTRY_SOLD_OUT_PRICE};
use sts2_wire::{emit::run_manager as run_wire, graft};

use super::{
    engine::Action,
    observation::{boolean, list, number, schema, string},
};
use crate::{Failure, Result, contract::Context};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Item {
    Card,
    Relic,
    Potion,
}

impl Item {
    fn kind(self) -> &'static str {
        match self {
            Self::Card => "buy_card",
            Self::Relic => "buy_relic",
            Self::Potion => "buy_potion",
        }
    }

    fn group(self) -> &'static str {
        match self {
            Self::Card => "cards",
            Self::Relic => "relics",
            Self::Potion => "potions",
        }
    }
}

const ITEMS: [Item; 3] = [Item::Card, Item::Relic, Item::Potion];

fn fail(detail: &str) -> Failure {
    Failure::new("shop_observation", detail)
}

pub(super) fn card_fields(card: &Value, out: &mut Value) -> Result<()> {
    out["id"] = json!(string(card, "id")?);
    out["name"] = json!(string(card, "name")?);
    let up = number(card, "upgrade_level", 1)?;
    out["upgrade_level"] = json!(up);
    out["upgraded"] = json!(up == 1);
    if !card["enchantment"].is_null() {
        out["enchantment"] = json!(string(card, "enchantment")?);
        out["enchantment_amount"] = json!(number(card, "enchantment_amount", i32::MAX as u64)?);
    }
    Ok(())
}

pub(super) fn project(b: &mut Value, context: Context) -> Result<()> {
    let gold = number(b, "shop_gold", 100_000)?;
    if b["run_state"]["gold"] != gold || b["current_room"] != "Shop" {
        return Err(fail("Merchant room or gold does not match the game"));
    }
    let mut identities = BTreeSet::new();
    let mut removal_slots = 0;
    let mut may_remove = false;
    let mut slots = Vec::new();
    for (i, row) in list(b, "shop_slots", 40)?.iter().enumerate() {
        let index = number(row, "index", 40)?;
        let handle = number(row, "instance_id", i64::MAX as u64)?;
        let kind = string(row, "kind")?;
        if index != i as u64 + 1
            || handle == 0
            || !identities.insert(handle)
            || !matches!(
                kind,
                "buy_card" | "buy_relic" | "buy_potion" | "remove_card"
            )
        {
            return Err(schema("merchant slot identity"));
        }
        let stocked = boolean(row, "stocked")?;
        let enabled = boolean(row, "enabled")?;
        let price = stocked.then(|| number(row, "price", 100_000)).transpose()?;
        let affordable = price.is_some_and(|p| p <= gold);
        if (enabled && !affordable) || (kind != "buy_potion" && enabled != affordable) {
            return Err(fail(
                "A merchant slot disagrees with its displayed price or stock",
            ));
        }
        if kind == "remove_card" {
            removal_slots += 1;
            may_remove |= enabled;
        }
        let on_sale = boolean(row, "on_sale")?;
        let colorless = boolean(row, "is_colorless")?;
        if (on_sale || colorless) && kind != "buy_card" {
            return Err(schema("merchant card flags"));
        }
        let mut clean = json!({
            "index":index,"instance_id":handle,"kind":kind,"stocked":stocked,"enabled":enabled,
            "price":price,"on_sale":on_sale,"is_colorless":colorless
        });
        if stocked && kind == "buy_card" {
            card_fields(row, &mut clean)?;
        } else if stocked && kind != "remove_card" {
            clean["id"] = json!(string(row, "id")?);
            clean["name"] = json!(string(row, "name")?);
        }
        slots.push(clean);
    }
    let mut deck_indices = BTreeSet::new();
    let mut removal_cards = Vec::new();
    for (i, row) in list(b, "removal_cards", 128)?.iter().enumerate() {
        let index = number(row, "index", 127)?;
        let deck_index = number(row, "deck_index", 127)?;
        let handle = number(row, "instance_id", i64::MAX as u64)?;
        if index != i as u64
            || handle == 0
            || !identities.insert(handle)
            || !deck_indices.insert(deck_index)
        {
            return Err(schema("merchant removal identity"));
        }
        let mut clean = json!({"index":index,"instance_id":handle,"deck_index":deck_index});
        card_fields(row, &mut clean)?;
        removal_cards.push(clean);
    }
    let cancel = boolean(b, "can_cancel_removal")?;
    if context == Context::Shop {
        if removal_slots != 1
            || (!may_remove && !removal_cards.is_empty())
            || cancel
            || !b["removal_price"].is_null()
        {
            return Err(fail("Merchant removal availability could not be verified"));
        }
    } else if !slots.is_empty()
        || removal_cards.is_empty()
        || number(b, "removal_price", 100_000)? > gold
    {
        return Err(fail(
            "A removal grid needs the current affordable service and visible cards",
        ));
    }
    b["shop_slots"] = json!(slots);
    b["removal_cards"] = json!(removal_cards);
    Ok(())
}

fn stock(b: &Value, item: Item) -> Vec<&Value> {
    let mut rows: Vec<_> = b["shop_slots"]
        .as_array()
        .expect("checked shop")
        .iter()
        .filter(|row| row["kind"] == item.kind())
        .collect();
    if item == Item::Card {
        // The native shop indexes character cards before colorless cards.
        rows.sort_by_key(|row| row["is_colorless"] == true);
    }
    rows
}

fn service(b: &Value) -> &Value {
    b["shop_slots"]
        .as_array()
        .expect("checked shop")
        .iter()
        .find(|r| r["kind"] == "remove_card")
        .expect("checked service")
}

pub(super) fn reconstruct(b: &Value, context: Context, rm: &mut RunManager) -> Result<()> {
    if context == Context::ShopRemoval {
        // This is the original CARD_REMOVE choice on the observed deck. The
        // user already opened the service grid. No shop action is simulated.
        rm.debug_queue_deck_removals(1);
        return Ok(());
    }
    let mut inv = json!({
        "removal_cost":service(b)["price"].as_i64().unwrap_or(i64::from(SHOP_ENTRY_SOLD_OUT_PRICE)),
        "removal_used": service(b)["stocked"] != true
    });
    for item in ITEMS {
        inv[item.group()] = json!(
            stock(b, item)
                .into_iter()
                .map(|row| {
                    let mut slot = row.clone();
                    if row["stocked"] != true {
                        slot["price"] = json!(SHOP_ENTRY_SOLD_OUT_PRICE);
                    }
                    slot
                })
                .collect::<Vec<_>>()
        );
    }
    let notes = graft::open_shop(rm, &inv)
        .map_err(|_| fail("Upstream cannot reconstruct this inventory"))?;
    if !notes.is_empty() {
        return Err(fail(
            "Upstream could not match the displayed merchant discounts",
        ));
    }
    check_stock(b, &run_wire::shop_inventory(rm), rm.run_state.game_version)?;
    let inventory = rm
        .shop_inventory()
        .ok_or_else(|| fail("The rebuilt merchant has no inventory"))?;
    for (row, entry) in stock(b, Item::Card)
        .into_iter()
        .zip(inventory.cards.iter().chain(&inventory.colorless_cards))
    {
        if row["stocked"] != true {
            continue;
        }
        let card = entry
            .card
            .as_ref()
            .ok_or_else(|| fail("The rebuilt merchant has no card instance"))?;
        let enchantment = row["enchantment"]
            .as_str()
            .map(|name| {
                let id = graft::resolve_enchantment(name)
                    .ok_or_else(|| fail("Unknown offer enchantment"))?;
                let amount = number(row, "enchantment_amount", i32::MAX as u64)? as i32;
                Ok::<_, Failure>((id, amount))
            })
            .transpose()?;
        if row["upgrade_level"].as_u64() != Some(u64::from(card.upgrade_level()))
            || !card.enchantments.iter().eq(enchantment)
        {
            return Err(fail("Rebuilt merchant card instance differs from the game"));
        }
    }
    Ok(())
}

pub(super) fn check_stock(b: &Value, actual: &Value, version: GameVersion) -> Result<()> {
    for item in ITEMS {
        let expected = stock(b, item);
        let imported = list(actual, item.group(), 40)?;
        if expected.len() != imported.len()
            || expected.iter().zip(imported).any(|(a, b)| {
                a["stocked"] != b["available"]
                    || (a["stocked"] == true
                        && (a["price"] != b["price"] || !same_item(item, a, b, version)))
            })
        {
            return Err(fail(
                "Rebuilt merchant stock, price or item order differs from the game",
            ));
        }
    }
    if service(b)["stocked"] == true && service(b)["price"] != actual["removal_cost"] {
        return Err(fail("Rebuilt removal price differs from the game"));
    }
    Ok(())
}

fn same_item(item: Item, shown: &Value, imported: &Value, version: GameVersion) -> bool {
    let Some(shown_id) = shown["id"].as_str() else {
        return false;
    };
    let Some(imported_id) = imported["id"].as_str() else {
        return false;
    };
    match item {
        Item::Card => {
            let id = graft::resolve_card_id(shown_id, version);
            id.is_some()
                && id == graft::resolve_card_id(imported_id, version)
                && shown["on_sale"] == imported["on_sale"]
                && shown["is_colorless"] == imported["is_colorless"]
        }
        Item::Relic => {
            let id = graft::resolve_relic_id(shown_id, version);
            id.is_some() && id == graft::resolve_relic_id(imported_id, version)
        }
        Item::Potion => {
            let id = graft::resolve_potion(shown_id);
            id.is_some() && id == graft::resolve_potion(imported_id)
        }
    }
}

fn checked_removals<'a>(b: &'a Value, rm: &RunManager) -> Result<Vec<&'a Value>> {
    let offered = list(b, "removal_cards", 128)?;
    let order = rm.run_state.removal_offer_order();
    if order.len() != offered.len() {
        return Err(fail("The full set of removable card instances differs"));
    }
    order
        .into_iter()
        .map(|deck_index| {
            let live_card = offered
                .iter()
                .find(|card| card["deck_index"] == deck_index)
                .ok_or_else(|| fail("The full set of removable card instances differs"))?;
            let seen = &b["run_state"]["master_deck"][deck_index];
            if ["id", "upgrade_level", "enchantment", "enchantment_amount"]
                .iter()
                .any(|k| seen[*k] != live_card[*k])
            {
                return Err(fail("Removal offer differs from the current deck instance"));
            }
            Ok(live_card)
        })
        .collect()
}

pub(super) fn actions(
    b: &Value,
    context: Context,
    rm: &RunManager,
) -> Result<BTreeMap<Action, Value>> {
    let mut actions = BTreeMap::new();
    if context == Context::ShopRemoval {
        for (engine_index, card) in checked_removals(b, rm)?.into_iter().enumerate() {
            actions.insert(Action::RemoveDeck(engine_index as u64), json!({
                "kind":"shop_remove_pick","id":card["id"],"name":card["name"],"offer_index":card["index"],
                "instance_id":card["instance_id"],"deck_index":card["deck_index"],"price":b["removal_price"]
            }));
        }
        return Ok(actions);
    }
    actions.insert(Action::ShopLeave, json!({"kind":"shop_leave"}));
    for item in ITEMS {
        for (index, row) in stock(b, item).into_iter().enumerate() {
            if row["enabled"] == true {
                actions.insert(
                    Action::ShopBuy(item, index as u64),
                    json!({
                        "kind":"shop_offer","shop_kind":row["kind"],"offer_index":row["index"],
                        "instance_id":row["instance_id"],"id":row["id"],"name":row["name"],
                        "price":row["price"],"on_sale":row["on_sale"]
                    }),
                );
            }
        }
    }
    let slot = service(b);
    if slot["enabled"] == true {
        for card in checked_removals(b, rm)? {
            actions.insert(
                Action::ShopRemove(card["deck_index"].as_u64().unwrap()),
                json!({
                    "kind":"shop_offer","shop_kind":"remove_card","offer_index":slot["index"],
                    "instance_id":slot["instance_id"],"price":slot["price"],"removal_card":card
                }),
            );
        }
    }
    Ok(actions)
}
