//! Run advice is downstream of policy selection. No model inputs, game commands
//! or random state enter this module. The CLI accepts only a projected run.
mod impact;
mod profile;
#[cfg(test)]
mod tests;

use super::{
    observation::{Observation, list, number, schema, string},
    relics,
};
use crate::{
    Result,
    contract::Context,
    model::{self, BUILD},
};
use profile::{Profile, Role::*};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;
use sts2_core::{Card, RelicId};
use sts2_e2e::build::Scope;
use sts2_wire::graft;

#[derive(Clone, Debug, Serialize)]
struct Line {
    ru: String,
    en: String,
}
impl Line {
    fn new(ru: impl Into<String>, en: impl Into<String>) -> Self {
        Self {
            ru: ru.into(),
            en: en.into(),
        }
    }
}

fn card(row: &Value) -> Result<Card> {
    let level = number(row, "upgrade_level", 1)?;
    if !row["upgraded"].is_null() && row["upgraded"].as_bool() != Some(level == 1) {
        return Err(schema("conflicting card upgrade"));
    }
    let id = string(row, "id")?;
    let mut current = json!({"id":id,"upgrade_level":level});
    if !row["enchantment"].is_null() {
        current["enchantment"] = json!(string(row, "enchantment")?);
        let amount = number(row, "enchantment_amount", i32::MAX as u64)?;
        if amount == 0 {
            return Err(schema("zero enchantment amount"));
        }
        current["enchantment_amount"] = json!(amount);
    }
    graft::card_spec(&sts2_advisor::graft::card_spec(&current))
        .and_then(|spec| graft::build_card(&spec, BUILD))
        .map_err(|_| schema("strategy card"))
}

struct Deck {
    cards: Vec<Card>,
    active: Vec<RelicId>,
    profile: Profile,
    evidence: Option<Line>,
}

fn active_relic(r: &Value) -> bool {
    !relics::toy_box_related(r)
        && !["status", "observer_relic_status"].iter().any(|k| {
            r[*k]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("disabled"))
        })
}

// Use only display names from the current public deck. They are already
// localized by the game. Synthetic inputs can omit them and use stable IDs.
fn evidence(link: &profile::Link, rows: &[Value], relic_rows: &[Value]) -> Option<Line> {
    // The HUD bounds strings in UTF-16 code units. Never split a surrogate.
    let limit = if link.prerequisite_index.is_some() {
        16
    } else {
        20
    };
    let title = |row: &Value| {
        let valid = |s: &&str| {
            !s.trim().is_empty()
                && !s.contains(['[', ']', '\u{2028}', '\u{2029}'])
                && !s.chars().any(char::is_control)
        };
        let name = row["name"]
            .as_str()
            .filter(valid)
            .or_else(|| row["id"].as_str().filter(valid))?;
        let mut short = String::new();
        let mut units = 0;
        for ch in name.chars() {
            units += ch.len_utf16();
            if units > limit {
                if short.encode_utf16().count() == limit {
                    short.pop();
                }
                short.push('…');
                break;
            }
            short.push(ch);
        }
        Some(short)
    };
    let source = title(rows.get(link.source_index)?)?;
    let payoff = if let Some(id) = link.relic {
        let row = relic_rows.iter().find(|r| {
            active_relic(r) && relics::id(r).is_some_and(|relic| relic.to_python_name() == id)
        })?;
        title(row)?
    } else {
        title(rows.get(link.payoff_index?)?)?
    };
    let text = if let Some(j) = link.prerequisite_index {
        format!("{source} + {} → {payoff}", title(rows.get(j)?)?)
    } else {
        format!("{source} + {payoff}")
    };
    Some(Line::new(text.clone(), text))
}

impl Deck {
    fn read(run: &Value) -> Result<Self> {
        sts2_e2e::env::ensure_engine_installed();
        let rows = list(run, "master_deck", 128)?;
        if rows.is_empty() {
            return Err(schema("empty deck"));
        }
        let cards = rows.iter().map(card).collect::<Result<Vec<_>>>()?;
        let relic_rows = list(run, "relics", 128)?;
        let active = relic_rows
            .iter()
            .filter(|r| active_relic(r))
            .map(|r| relics::id(r).ok_or_else(|| schema("strategy relic")))
            .collect::<Result<Vec<_>>>()?;
        let profile = Profile::build(&cards, &active);
        let evidence = profile
            .links
            .first()
            .and_then(|l| evidence(l, rows, relic_rows));
        Ok(Self {
            cards,
            active,
            profile,
            evidence,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Resources {
    act: u64,
    hp: u64,
    max: u64,
    gold: u64,
}

impl Resources {
    fn read(board: &Value) -> Result<Self> {
        let r = &board["run_state"];
        let act = number(board, "act", 3)?;
        let max = number(r, "max_hp", 100_000)?;
        let hp = number(r, "hp", max)?;
        if act == 0 || max == 0 {
            return Err(schema("strategy act or max HP"));
        }
        Ok(Self {
            act,
            hp,
            max,
            gold: number(r, "gold", 100_000)?,
        })
    }
}

// These are prompts to review a constraint. Never rank offers or contradict
// an already checked action by suggesting a different target.
fn priorities(p: &Profile, res: Resources, routes: &[Value]) -> Vec<Line> {
    let mut tips = Vec::new();
    let has = |kind: &str| routes.iter().any(|n| n["type"] == kind);
    let hp = res.hp;
    let max = res.max;
    if hp * 3 <= max {
        tips.push(if has("RestSite") {
            Line::new(
                format!("{hp}/{max} HP · доступен костёр"),
                format!("{hp}/{max} HP · rest site in reach"),
            )
        } else if has("Elite") {
            Line::new(
                format!("{hp}/{max} HP · проверьте риск элиты"),
                format!("{hp}/{max} HP · check elite risk"),
            )
        } else {
            Line::new(
                format!("{hp}/{max} HP · берегите здоровье"),
                format!("{hp}/{max} HP · protect health"),
            )
        });
    }
    let heavy = p.fixed_cost.range(2..).map(|(_, n)| n).sum::<usize>();
    let dead = p.count(Unplayable);
    if dead > 0 {
        tips.push(Line::new(
            format!("Неиграбельных: {dead} · проверьте добор"),
            format!("{dead} unplayable · check draw"),
        ));
    }
    if heavy * 3 >= p.size && p.count(Energy) == 0 {
        tips.push(Line::new(
            format!("{heavy} за 2+ · проверьте энергию"),
            format!("{heavy} cost 2+ · check energy"),
        ));
    }
    if has("Shop") {
        let g = res.gold;
        tips.push(Line::new(
            format!("Магазин рядом · бюджет {g} зол."),
            format!("Shop in reach · {g} gold budget"),
        ));
    }
    if p.count(Block) * 5 < p.size && p.count(Summon) == 0 {
        let b = p.count(Block);
        tips.push(Line::new(
            format!("Блок у {b} карт · проверьте защиту"),
            format!("{b} Block cards · check defence"),
        ));
    }
    if res.act == 1
        && p.count(Attack) * 4 < p.size
        && p.count(Poison) + p.count(Doom) + p.count(Orbs) == 0
    {
        tips.push(Line::new(
            "Мало атак · проверьте ранний урон",
            "Few attacks · check early damage",
        ));
    }
    tips.extend(p.directions.iter().take(3).cloned());
    if p.size >= 15 && p.count(Draw) * 10 < p.size {
        tips.push(Line::new(
            "Редкий добор · проверьте цикл",
            "Sparse draw · check cycling",
        ));
    }
    if res.act >= 2 && p.count(Scaling) == 0 && p.links.is_empty() {
        tips.push(Line::new(
            "Проверьте рост урона в долгом бою",
            "Check scaling for long fights",
        ));
    }
    tips.truncate(3);
    tips
}

#[derive(Serialize)]
struct Panel {
    version: u8,
    facts: Line,
    strength: Option<Line>,
    tips: Vec<Line>,
    impact: Option<Line>,
}

fn panel(deck: &Deck, res: Resources, routes: &[Value], impact: Option<Line>) -> Panel {
    let p = &deck.profile;
    let (a, b, d, n, u) = (
        p.count(Attack),
        p.count(Block),
        p.count(Draw),
        p.size,
        p.upgraded,
    );
    Panel {
        version: 1,
        facts: Line::new(
            format!("{n} ({u}+) · атак {a} · блок {b} · добор {d}"),
            format!("{n} ({u}+) · atk {a} · block {b} · draw {d}"),
        ),
        strength: deck.evidence.clone(),
        tips: priorities(p, res, routes),
        impact,
    }
}

// Cache only stable deck inputs, never a request id, advice or shop offer.
// No combat hand, draw order, enemy state or relic counters in this key.
struct Cached {
    hero: sts2_core::CharacterId,
    rows: Vec<Value>,
    relics: Vec<Value>,
    deck: Deck,
    combat: Option<(Resources, Value)>,
}

fn same(a: &[Value], b: &[Value], keys: &[&str]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| keys.iter().all(|k| x[*k] == y[*k]))
}
const CARD_KEYS: &[&str] = &[
    "id",
    "name",
    "upgrade_level",
    "upgraded",
    "enchantment",
    "enchantment_amount",
];
const RELIC_KEYS: &[&str] = &[
    "id",
    "name",
    "is_wax",
    "is_melted",
    "status",
    "observer_relic_status",
];

fn project(rows: &[Value], keys: &[&str]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            Value::Object(
                keys.iter()
                    .filter_map(|&k| row.get(k).map(|v| (k.to_owned(), v.clone())))
                    .collect(),
            )
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Cache(Option<Cached>);

impl Cache {
    pub(super) fn view(&mut self, obs: &Observation, answer: &Value) -> Option<Value> {
        self.optional(|cache| cache.analyze_position(obs, answer))
    }

    // Keep this boundary strictly downstream of the checked policy. Never
    // contain a failure of inference, legality, or position validation here.
    fn optional(&mut self, analyze: impl FnOnce(&mut Self) -> Option<Value>) -> Option<Value> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| analyze(self))) {
            Ok(value) => value,
            Err(_) => {
                self.0 = None;
                None
            }
        }
    }

    fn analyze_position(&mut self, obs: &Observation, answer: &Value) -> Option<Value> {
        if !matches!(answer["status"].as_str(), Some("ok" | "forced"))
            || obs.context == Context::CombatChoice
        {
            return None;
        }
        let _scope = Scope::enter(BUILD);
        let b = &obs.board;
        let run = &b["run_state"];
        let hero = model::observed_character(run).ok()?;
        let res = Resources::read(b).ok()?;
        let rows = run["master_deck"].as_array()?;
        let relics = run["relics"].as_array()?;
        if self.0.as_ref().is_none_or(|old| {
            old.hero != hero
                || !same(rows, &old.rows, CARD_KEYS)
                || !same(relics, &old.relics, RELIC_KEYS)
        }) {
            let deck = Deck::read(run).ok()?;
            self.0 = Some(Cached {
                hero,
                rows: project(rows, CARD_KEYS),
                relics: project(relics, RELIC_KEYS),
                deck,
                combat: None,
            });
        }
        let entry = self.0.as_mut()?;
        if obs.context == Context::Combat {
            if let Some((r, view)) = &entry.combat
                && *r == res
            {
                return Some(view.clone());
            }
            let view = json!(panel(&entry.deck, res, &[], None));
            entry.combat = Some((res, view.clone()));
            return Some(view);
        }
        let routes = if obs.context == Context::Map {
            b["nodes"].as_array()?.as_slice()
        } else {
            &[]
        };
        let effect = impact::explain(&entry.deck, b, answer, res);
        Some(json!(panel(&entry.deck, res, routes, effect)))
    }
}

fn report(b: &Value) -> Result<Value> {
    let r = &b["run_state"];
    let hero = model::observed_character(r)?;
    let res = Resources::read(b)?;
    let deck = Deck::read(r)?;
    let p = &deck.profile;
    let routes = b["nodes"].as_array().map(Vec::as_slice).unwrap_or_default();
    let cards = deck
        .cards
        .iter()
        .map(|c| json!({"id":c.card_id.to_python_name(),"upgraded":c.upgraded}))
        .collect::<Vec<_>>();
    Ok(
        json!({"character":sts2_wire::emit::names::character_str(hero),"act":res.act,
        "cards":cards,"facts":{"size":p.size,"upgraded":p.upgraded,"energy_curve":p.fixed_cost,
        "x_cost":p.x_cost,"other_cost":p.nonstandard,"sources":p.roles},
        "interactions":p.links,"heuristics":priorities(p,res,routes),
        "panel":panel(&deck,res,routes,None)}),
    )
}

pub(crate) fn analyze(path: &Path) -> Result<(Value, bool)> {
    let _scope = Scope::enter(BUILD);
    let raw = super::read_capture(path)?;
    let items = raw
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(&raw));
    if items.is_empty() || items.len() > 256 {
        return Err(schema("strategy input count"));
    }
    let mut ok = true;
    let reports = items
        .iter()
        .map(|b| {
            report(b).unwrap_or_else(|e| {
                ok = false;
                json!({"error":e})
            })
        })
        .collect::<Vec<_>>();
    Ok((
        json!({"schema_version":1,"source":"offline_deck_analysis","upstream_revision":model::REVISION,"reports":reports}),
        ok,
    ))
}
