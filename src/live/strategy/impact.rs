//! Describe only the checked representative, never an imagined policy motive.
use super::{
    Deck, Line, Resources, card,
    profile::{Profile, Role, cost},
};
use serde_json::Value;
use sts2_core::Card;

fn difference(p: &Profile, q: &Profile) -> Option<Line> {
    if let Some(new) = q
        .links
        .iter()
        .find(|l| !p.links.iter().any(|old| old.mechanism == l.mechanism))
    {
        return Some(Line::new(
            format!("+ {}", new.summary.ru),
            format!("+ {}", new.summary.en),
        ));
    }
    if let Some(lost) = p
        .links
        .iter()
        .find(|l| !q.links.iter().any(|new| new.mechanism == l.mechanism))
    {
        return Some(Line::new(
            format!("− {}", lost.summary.ru),
            format!("− {}", lost.summary.en),
        ));
    }
    for (role, ru, en) in [
        (Role::Unplayable, "Неиграбельные", "Unplayable"),
        (Role::Draw, "Добор", "Draw"),
        (Role::Energy, "Энергия", "Energy"),
        (Role::Scaling, "Рост", "Scaling"),
        (Role::Block, "Блок", "Block"),
        (Role::Attack, "Атаки", "Attacks"),
    ] {
        let (a, b) = (p.count(role), q.count(role));
        if a != b {
            return Some(Line::new(
                format!("{ru} · {a} → {b}"),
                format!("{en} · {a} → {b}"),
            ));
        }
    }
    None
}

fn upgrade(before: &Card, after: &Card) -> Line {
    for (a, b, ru, en) in [
        (
            cost(before).map(i32::from),
            cost(after).map(i32::from),
            "Цена карты",
            "Cost",
        ),
        (
            Some(before.base_damage),
            Some(after.base_damage),
            "Базовый урон",
            "Base damage",
        ),
        (
            Some(before.base_block),
            Some(after.base_block),
            "Базовый блок",
            "Base Block",
        ),
    ] {
        if let (Some(a), Some(b)) = (a, b)
            && a != b
        {
            return Line::new(format!("{ru} · {a} → {b}"), format!("{en} · {a} → {b}"));
        }
    }
    Line::new("Улучшение без роста колоды", "Upgrade keeps deck size")
}

pub(super) fn explain(deck: &Deck, b: &Value, answer: &Value, res: Resources) -> Option<Line> {
    let id = if answer["status"] == "forced" {
        &answer["forced_action_id"]
    } else {
        &answer["recommendations"][0]["representative_action_id"]
    };
    let action = &answer["legal_actions"]
        .as_array()?
        .iter()
        .find(|r| r["action_id"] == *id && id.is_u64())?["action"];
    let mut cards = deck.cards.clone();
    let mut relics = deck.active.clone();
    let n = cards.len();
    let p = &deck.profile;
    let kind = action["kind"].as_str()?;
    let item = action["shop_kind"].as_str();
    if kind == "shop_offer"
        && !b["shop_slots"].as_array()?.iter().any(|row| {
            row["index"] == action["offer_index"]
                && row["instance_id"] == action["instance_id"]
                && row["enabled"] == true
                && row["kind"] == action["shop_kind"]
                && row["price"] == action["price"]
        })
    {
        return None;
    }
    let balance = if matches!(kind, "shop_offer" | "shop_remove_pick") {
        Some(res.gold.checked_sub(action["price"].as_u64()?)?)
    } else {
        None
    };
    let find = |key: &str| {
        b[key].as_array()?.iter().find(|row| {
            row["index"] == action["offer_index"]
                && row["id"] == action["id"]
                && if kind == "reward_card" {
                    row["upgrade_level"] == action["upgrade_level"]
                        && row["enchantment"] == action["enchantment"]
                } else {
                    row["instance_id"] == action["instance_id"] && action["instance_id"].is_u64()
                }
        })
    };
    match (kind, item) {
        ("reward_card", _) => cards.push(card(find("cards")?).ok()?),
        ("shop_offer", Some("buy_card")) => cards.push(card(find("shop_slots")?).ok()?),
        ("shop_offer", Some("buy_relic")) => relics.push(super::relics::id(find("shop_slots")?)?),
        ("shop_offer", Some("buy_potion")) => {}
        ("shop_remove_pick", _)
        | ("shop_offer", Some("remove_card"))
        | ("rest_upgrade_pick", _) => {
            let selected = if item == Some("remove_card") {
                &action["removal_card"]
            } else {
                action
            };
            let index = usize::try_from(selected["deck_index"].as_u64()?).ok()?;
            let old = cards.get(index)?;
            if b["run_state"]["master_deck"][index]["id"] != selected["id"] {
                return None;
            }
            if kind == "rest_upgrade_pick" {
                let mut upgraded = *old;
                if !upgraded.upgrade_for(super::BUILD) {
                    return None;
                }
                return Some(upgrade(old, &upgraded));
            }
            cards.remove(index);
        }
        ("skip", _) => {
            return Some(Line::new(
                format!("Пропуск · остаётся {n} карт"),
                format!("Skip · stays at {n} cards"),
            ));
        }
        ("shop_leave", _) => {
            return Some(Line::new(
                format!("Без покупки · {} зол.", res.gold),
                format!("Leave · {} gold", res.gold),
            ));
        }
        ("rest_option", _) if action["id"] == "HEAL" => {
            return Some(Line::new(
                format!("Не хватает {} HP", res.max - res.hp),
                format!("Missing {} HP", res.max - res.hp),
            ));
        }
        ("rest_option", _) if action["id"] == "SMITH" => {
            return Some(Line::new(
                format!("Уже улучшено {}/{n}", p.upgraded),
                format!("{}/{n} already upgraded", p.upgraded),
            ));
        }
        _ => return None,
    }
    let next = Profile::build(&cards, &relics);
    let impact = difference(p, &next).unwrap_or_else(|| {
        Line::new(
            format!("Размер · {n} → {}", cards.len()),
            format!("Size · {n} → {}", cards.len()),
        )
    });
    if let Some(left) = balance {
        if cards.len() == n && next.links.len() == p.links.len() {
            return Some(Line::new(
                format!("Остаток без бонусов · {left} зол."),
                format!("Before bonuses · {left} gold"),
            ));
        }
        return Some(Line::new(
            format!("{} · после цены {left} зол.", impact.ru),
            format!("{} · after cost {left} gold", impact.en),
        ));
    }
    Some(impact)
}
