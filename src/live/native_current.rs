//! Versioned current-state observation shared with the opt-in C# producer.
use std::{collections::BTreeSet, sync::OnceLock};

use serde_json::{Map, Value, json};
use sts2_advisor::{
    board,
    board_targets::BoardTargets,
    combat_mirror, instinct_combat,
    instinct_screens::{self, norm_id},
};
use sts2_core::{
    Card, CharacterId, CombatState, MonsterKind, RelicKind, cards::EnchantmentId, creature_by_id,
    run_manager::RunManager,
};
use sts2_e2e::snapshot::{engine_counter, engine_counter_unshown};
use sts2_wire::graft;

use super::{
    engine,
    observation::{self, MOD, Observation, boolean, list, number, schema, string},
    relics,
};
use crate::{Failure, Result, contract::Context, model};

pub(super) const VERSION: u8 = 1;
pub(super) const PROFILE: &str = "native-current-v1";
pub(super) const CAPABILITY: &str = "spiremind_native_current";
pub(super) const ENERGY_SPENT: &str = "energy_spent_this_turn";
pub(super) const FINISHED_PLAYS: &str = "finished_card_plays_this_combat";

pub(super) fn game_costs_x(card: &Card) -> bool {
    // At this pin is_x_cost uses -1 for cards outside Curse/Status.
    // Quest cards also use -1 but their EnergyCost.CostsX is false.
    card.is_x_cost() && !card.is_quest()
}

pub(super) fn observes_card(board: &Value, id: &str) -> bool {
    [
        &board["hand"],
        &board["draw_pile"]["cards"],
        &board["discard_pile"]["cards"],
        &board["exhaust_pile"]["cards"],
    ]
    .into_iter()
    .flat_map(|pile| pile.as_array().into_iter().flatten())
    .any(|card| instinct_screens::registry_id(&card["id"]) == id)
}

pub(super) fn require_live_card_history(board: &Value) -> Result<()> {
    for (id, field) in [("HELIX_DRILL", ENERGY_SPENT), ("GOLD_AXE", FINISHED_PLAYS)] {
        if observes_card(board, id) && number(&board["player"], field, i32::MAX as u64).is_err() {
            return Err(fail(
                "native_current_card_history",
                format!("Missing current history for {id}"),
            ));
        }
    }
    Ok(())
}

fn project(value: &Value, shape: &Value, schema_root: &Value) -> Result<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let invalid = || schema("native current-state field type");
    match shape {
        Value::String(name) => match name.as_str() {
            "s" if value.as_str().is_some_and(|s| s.len() <= 512) => Ok(value.clone()),
            "i" if value.as_i64().is_some() => Ok(value.clone()),
            "b" if value.is_boolean() => Ok(value.clone()),
            "s" | "i" | "b" => Err(invalid()),
            object => project(value, &schema_root[object], schema_root),
        },
        Value::Object(fields) => {
            let raw = value.as_object().ok_or_else(invalid)?;
            fields
                .iter()
                .filter_map(|(k, s)| raw.get(k).map(|v| (k, s, v)))
                .map(|(k, s, v)| Ok((k.clone(), project(v, s, schema_root)?)))
                .collect::<Result<Map<_, _>>>()
                .map(Value::Object)
        }
        Value::Array(items) => {
            let raw = value
                .as_array()
                .filter(|items| items.len() <= 512 && items.iter().all(|v| !v.is_null()))
                .ok_or_else(invalid)?;
            let mut rows = raw
                .iter()
                .map(|v| project(v, &items[0], schema_root))
                .collect::<Result<Vec<_>>>()?;
            if items.len() == 2 {
                rows.sort_by_cached_key(Value::to_string);
            }
            Ok(Value::Array(rows))
        }
        _ => unreachable!("invalid embedded native-current schema"),
    }
}

fn fail(code: &'static str, message: impl Into<String>) -> Failure {
    Failure::new(code, message)
}

fn import_sly(board: &Value, wire: &mut Value) {
    for pile in ["hand", "draw_pile", "discard_pile", "exhaust_pile"] {
        let hand = pile == "hand";
        let cards = if hand {
            &board[pile]
        } else {
            &board[pile]["cards"]
        };
        let key = if hand { "flags" } else { "pile_flags" };
        for (card, entry) in cards
            .as_array()
            .into_iter()
            .flatten()
            .zip(wire["deck"][pile].as_array_mut().into_iter().flatten())
        {
            let flag = if card["sly"] == true {
                "sly"
            } else if card["sly_this_turn"] == true {
                "sly_turn"
            } else {
                continue;
            };
            // The pinned parser restores the correct lifetime using its own flags.
            if entry[key].is_null() {
                entry[key] = json!([]);
            }
            entry[key]
                .as_array_mut()
                .expect("wire flags")
                .push(json!(flag));
        }
    }
}

fn import_power_tally(
    source: &Value,
    translated: &mut Value,
    kind: &str,
    field: &str,
    code: &'static str,
) -> Result<()> {
    let missing = || fail(code, format!("Missing current {kind} tally"));
    let matches = |p: &Value, key: &str| {
        let id = norm_id(&p[key]);
        id.strip_suffix("POWER").unwrap_or(&id) == kind
    };
    let mut counters = list(source, "powers", 64)?
        .iter()
        .filter(|p| matches(p, "id"))
        .map(|power| number(&power["vars"], field, i32::MAX as u64).map_err(|_| missing()));
    for power in translated
        .get_mut("powers")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter(|p| matches(p, "name"))
    {
        power["counter"] = json!(counters.next().ok_or_else(missing)??);
    }
    if counters.next().is_some() {
        return Err(missing());
    }
    Ok(())
}

fn verify_character_state(
    board: &Value,
    fight: &CombatState,
    character: CharacterId,
) -> Result<()> {
    use sts2_core::{card_by_uid, card_printed_star_cost, creature_by_id, effective_star_cost};

    if character == CharacterId::Regent && board["player"]["stars"] != fight.player.stars {
        return Err(fail(
            "native_current_stars",
            "The current star count changed in import",
        ));
    }
    for (card, &uid) in list(board, "hand", 32)?.iter().zip(&fight.player.hand) {
        let c = card_by_uid(&fight.cards, uid).ok_or_else(|| schema("native card identity"))?;
        if card_printed_star_cost(c.card_id, fight.game_version) > 0
            && (card["star_cost"] != effective_star_cost(c)
                || card["persistent_star_cost"].as_i64().is_none())
        {
            return Err(fail(
                "native_current_stars",
                "The star cost of a hand card is unconfirmed",
            ));
        }
    }
    if character == CharacterId::Defect || board["orb_capacity"].as_u64().is_some_and(|n| n > 0) {
        let output = sts2_wire::emit::combat_state_to_value(fight)
            .map_err(|e| fail("native_current_orbs", e.to_string()))?;
        let actual = list(board, "orbs", 16)?;
        let copied = output["player"]["orbs"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let matches = actual.iter().zip(copied).all(|(a, b)| {
            let id = format!(
                "{}ORB",
                b["type"].as_str().unwrap_or_default().to_ascii_uppercase()
            );
            norm_id(&a["id"]) == id
                && a["passive_value"] == b["passive"]
                && a["evoke_value"] == b["evoke"]
        });
        if board["orb_capacity"] != fight.player.orbs.capacity
            || actual.len() != copied.len()
            || !matches
        {
            return Err(fail(
                "native_current_orbs",
                "Orb identities, order, capacity or values changed in import",
            ));
        }
    }
    if character == CharacterId::Necrobinder {
        let mut osty = list(board, "pets", 16)?
            .iter()
            .filter(|p| norm_id(&p["id"]) == "OSTY");
        let game = osty.next();
        let pet = fight
            .player
            .pet_uid
            .and_then(|id| creature_by_id(&fight.creatures, id.0));
        let same = match (game, pet) {
            (None, None) => true,
            (Some(g), Some(p)) => {
                g["hp"] == p.current_hp.max(0)
                    && g["max_hp"] == p.max_hp
                    && g["block"] == p.block
                    && g["is_alive"] == (p.current_hp > 0)
            }
            _ => false,
        };
        if osty.next().is_some() || !same {
            return Err(fail(
                "native_current_osty",
                "The current Osty state changed in import",
            ));
        }
    }
    Ok(())
}

pub(super) fn sanitize(raw: &Value) -> Result<Observation> {
    let mut b = project_frame(raw)?;
    if !b["map"].is_null() {
        b["map"] = observation::map(&b["map"])?;
    }
    verify_board(&b)?;
    Ok(Observation {
        context: Context::Combat,
        board: b,
    })
}

pub(super) fn project_frame(raw: &Value) -> Result<Value> {
    static SHAPE: OnceLock<Value> = OnceLock::new();
    let shape = SHAPE.get_or_init(|| {
        serde_json::from_str(include_str!("../../patches/native-current-v1.json"))
            .expect("native-current schema")
    });
    if raw["native_current"] != VERSION {
        return Err(fail(
            "native_current_version",
            "Combat must use the versioned native-current producer contract",
        ));
    }
    let mut b = project(raw, &shape["frame"], shape)?;
    b.as_object_mut()
        .ok_or_else(|| schema("native current-state frame"))?
        .remove("capabilities");
    b["native_current"] = json!(VERSION);
    if b["type"] != "advice_request"
        || b["advice_for"] != "combat_action"
        || b["mod_version"] != MOD
        || b["player_count"] != 1
        || !matches!(b["room_type"].as_str(), Some("Monster" | "Elite" | "Boss"))
    {
        return Err(schema("native combat envelope"));
    }
    observation::live_build(string(&b, "game_version")?)?;
    if number(&b, "act", 3)? == 0
        || number(&b, "round", 1000)? == 0
        || number(&b, "state_id", i64::MAX as u64)? == 0
    {
        return Err(schema("native combat act, round or state"));
    }
    number(&b, "floor", 100)?;
    string(&b, "act_name")?;
    string(&b, "encounter_id")?;
    Ok(b)
}

fn verify_board(b: &Value) -> Result<()> {
    let run = &b["run_state"];
    let character = model::observed_character(run)?;
    if run["game_mode"] != "standard"
        || !run["ascension"]
            .as_u64()
            .is_some_and(super::supported_ascension)
        || !list(b, "allies", 16)?.is_empty()
    {
        return Err(fail(
            "unsupported_run",
            "Native current supports standard solo runs at A0–A10",
        ));
    }
    if character == CharacterId::Regent {
        number(&b["player"], "stars", 100_000).map_err(|_| {
            fail(
                "native_current_stars",
                "Regent requires the current star count from the observer",
            )
        })?;
    }
    if character == CharacterId::Defect {
        let capacity = number(b, "orb_capacity", 16)?;
        if list(b, "orbs", 16)?.len() as u64 > capacity {
            return Err(schema("Defect orb count and capacity"));
        }
    }
    let max_hp = number(run, "max_hp", 100_000)?;
    if max_hp == 0
        || number(run, "hp", max_hp)? != number(&b["player"], "hp", max_hp)?
        || b["player"]["max_hp"] != max_hp
    {
        return Err(schema("native current run and combat HP"));
    }
    number(run, "gold", 100_000)?;
    number(&b["player"], "block", 100_000)?;
    number(&b["player"], "energy", 100_000)?;
    number(&b["player"], "max_energy", 100_000)?;
    if list(&b["player"], "cards_played_this_turn", 5)?.len() != 5 {
        return Err(schema("native current card play history"));
    }
    verify_powers(&b["player"])?;
    let deck = list(run, "master_deck", 128)?;
    let slots = number(run, "potion_slot_count", 16)?;
    let belt = list(b, "potions", 16)?;
    if slots != belt.len() as u64 || belt != list(run, "potions", 16)? || deck.is_empty() {
        return Err(schema("native current run deck or belt"));
    }
    for potion in belt {
        observation::potion(potion)?;
    }
    let available = list(b, "available_actions", 3)?;
    let actions: BTreeSet<_> = available.iter().filter_map(Value::as_str).collect();
    if available.len() != actions.len()
        || !actions.contains("PLAY")
        || !actions.contains("END_TURN")
        || !actions.is_subset(&BTreeSet::from(["PLAY", "END_TURN", "POTION"]))
    {
        return Err(schema("native current available actions"));
    }
    for relic in list(run, "relics", 128)? {
        string(relic, "id")?;
        if relics::id(relic).is_some_and(relics::has_private_latch)
            && relic["counter"].as_i64().is_none()
        {
            return Err(fail(
                "native_current_relic_counter",
                "A current relic latch is missing from the producer frame",
            ));
        }
    }
    let hand = list(b, "hand", 32)?;
    let mut piles = Vec::with_capacity(4);
    for name in ["draw_pile", "discard_pile", "exhaust_pile", "play_pile"] {
        let cards = list(&b[name], "cards", 256)?;
        if number(&b[name], "count", 256)? != cards.len() as u64 {
            return Err(schema("native current pile count"));
        }
        if name == "play_pile" && !cards.is_empty() {
            return Err(fail(
                "native_current_unsettled",
                "A card is still resolving",
            ));
        }
        piles.push(cards);
    }
    for card in deck.iter().chain(hand).chain(piles.into_iter().flatten()) {
        string(card, "id")?;
        number(card, "upgrade_level", 1)?;
    }
    let mut hand_ids = BTreeSet::new();
    for card in hand {
        boolean(card, "playable")?;
        list(card, "valid_target_indices", 32)?;
        let handle = number(card, "instance_id", i64::MAX as u64)?;
        if handle == 0 || !hand_ids.insert(handle) {
            return Err(schema("native current distinct hand instances"));
        }
    }
    let mut ids = BTreeSet::new();
    let mut active = false;
    for enemy in list(b, "enemies", 32)? {
        if !ids.insert(number(enemy, "combat_id", u32::MAX.into())?) {
            return Err(schema("native current distinct enemy combat IDs"));
        }
        string(enemy, "id")?;
        string(enemy, "name")?;
        stolen_cards(enemy)?;
        active |= boolean(enemy, "is_alive")? || awaiting_test_subject_respawn(enemy);
        boolean(enemy, "is_hittable")?;
        // WaterfallGiant.TriggerAboutToBlowState replaces both HP fields.
        // Further hits reduce current HP even though the UI hides the bar.
        let max_hp = if enemy["max_hp"] == 999_999_999
            && b["encounter_id"] == "WATERFALL_GIANT_BOSS"
            && b["room_type"] == "Boss"
            && b["enemies"].as_array().is_some_and(|rows| rows.len() == 1)
            && enemy["id"] == "WATERFALL_GIANT"
            && enemy["is_alive"] == true
            && enemy["hp"].as_u64().is_some_and(|hp| hp > 0)
            && matches!(list(enemy, "intents", 8)?, [intent] if matches!(
                (enemy["current_move"].as_str(),intent["intent_type"].as_str()),
                (Some("ABOUT_TO_BLOW_MOVE"),Some("Stun")) | (Some("EXPLODE_MOVE"),Some("DeathBlow"))
            )) {
            999_999_999
        } else {
            number(enemy, "max_hp", 100_000)?
        };
        number(enemy, "hp", max_hp)?;
        number(enemy, "block", 100_000)?;
        for intent in list(enemy, "intents", 8)? {
            observation::intent(intent)?;
            if let (Some(damage), Some(hits), Some(total)) = (
                intent["damage"].as_i64(),
                intent["hits"].as_i64(),
                intent["total_damage"].as_i64(),
            ) && damage * hits != total
            {
                return Err(fail(
                    "native_current_intent",
                    "Attack amount and total disagree",
                ));
            }
        }
        verify_powers(enemy)?;
    }
    if !active {
        return Err(fail(
            "native_current_unsettled",
            "No living enemy on the current frame",
        ));
    }
    Ok(())
}

pub(super) fn awaiting_test_subject_respawn(enemy: &Value) -> bool {
    observation::monster_kind(enemy) == Some(MonsterKind::TestSubject)
        && enemy["is_alive"] == false
        && enemy["is_hittable"] == false
        && enemy["hp"] == 0
        && enemy["current_move"] == "RESPAWN_MOVE"
        && enemy["powers"].as_array().is_some_and(|powers| {
            powers.iter().any(|power| {
                matches!(power["id"].as_str(), Some("ADAPTABLE" | "ADAPTABLE_POWER"))
                    && power["amount"].as_i64().is_some_and(|n| n > 0)
            })
        })
        && enemy["intents"].as_array().is_some_and(|intents| {
            intents
                .iter()
                .any(|intent| norm_id(&intent["intent_type"]) == "HEAL")
        })
}

fn invalid_swipe() -> Failure {
    fail(
        "native_current_card_provenance",
        "The producer does not identify the thief's card provenance",
    )
}

fn stolen_cards(enemy: &Value) -> Result<&[Value]> {
    if observation::monster_kind(enemy) != Some(MonsterKind::ThievingHopper) {
        return Ok(&[]);
    }
    let cards = list(enemy, "stolen_cards", 1).map_err(|_| invalid_swipe())?;
    let powers = list(enemy, "powers", 64)?;
    // The game exports SWIPE_POWER, whereas the simulator emits SWIPE.
    // Resolve the same registered effect before counting its card witnesses.
    let mut swipes = powers.iter().filter(|p| {
        p["id"].as_str().and_then(super::powers::registry_id) == Some(sts2_core::PowerKind::Swipe)
    });
    if swipes.clone().count() != cards.len() || !swipes.all(|p| p["amount"] == 1) {
        return Err(invalid_swipe());
    }
    for row in cards {
        let deck = &row["deck_version"];
        let id = string(row, "id").map_err(|_| invalid_swipe())?;
        let deck_id = string(deck, "id").map_err(|_| invalid_swipe())?;
        let upgraded = boolean(deck, "upgraded").map_err(|_| invalid_swipe())?;
        let level = number(deck, "upgrade_level", 1).map_err(|_| invalid_swipe())?;
        if id != deck_id
            || boolean(row, "upgraded").is_err()
            || upgraded != (level > 0)
            || (!deck["enchantment"].is_null()
                && number(deck, "enchantment_amount", i32::MAX as u64).is_err())
        {
            return Err(invalid_swipe());
        }
    }
    Ok(cards)
}

fn restore_swipes(board: &Value, rm: &mut RunManager) -> Result<()> {
    let fight = rm.combat.as_mut().expect("entered native combat");
    let targets = BoardTargets::of(fight);
    for (index, enemy) in list(board, "enemies", 32)?.iter().enumerate() {
        for row in stolen_cards(enemy)? {
            let thief = targets
                .to_engine(index as i64)
                .and_then(|slot| fight.enemy_uids.get(slot as usize).copied())
                .filter(|uid| {
                    creature_by_id(&fight.creatures, uid.0)
                        .is_some_and(|c| c.species == Some(MonsterKind::ThievingHopper))
                })
                .ok_or_else(invalid_swipe)?;
            let card = graft::card_spec(&row["deck_version"])
                .and_then(|spec| graft::build_card(&spec, rm.game_version))
                .map_err(|_| invalid_swipe())?;
            let deck = &mut rm.run_state.master_deck;
            // The producer's deck already excludes this card. Append its exact
            // DeckVersion and link the steal so upstream masks this entry.
            // A combat-only upgrade or a matching duplicate in the deck is
            // never used to guess the permanent card's identity.
            let deck_index = deck.len();
            deck.push(card);
            fight.record_swipe_steal(thief, card.card_id, row["upgraded"] == true);
            fight
                .swipe_stolen
                .last_mut()
                .expect("recorded steal")
                .deck_index = Some(deck_index);
        }
    }
    Ok(())
}

fn verify_powers(creature: &Value) -> Result<()> {
    for power in list(creature, "powers", 64)? {
        string(power, "id")?;
        string(power, "name")?;
        if power["amount"].as_i64().is_none() {
            return Err(schema("native current power amount"));
        }
    }
    Ok(())
}

fn restore_potion_slots(board: &Value, fight: &mut CombatState) -> Result<()> {
    let belt = list(board, "potions", 16)?;
    let inconsistent = || {
        fail(
            "action_coverage",
            "Game and reconstructed potion belts differ",
        )
    };
    let occupied = belt
        .iter()
        .enumerate()
        .filter(|(_, potion)| potion["empty"] == false);
    if occupied.clone().count() != fight.player.potions.len() {
        return Err(inconsistent());
    }
    // The upstream importer deliberately flattens empty wire entries. Carry
    // the physical slots separately and verify each imported potion in order.
    let slots = occupied
        .zip(&fight.player.potions)
        .map(|((index, shown), imported)| {
            if shown["slot"] != index
                || norm_id(&shown["id"]) != norm_id(&json!(imported.python_name()))
            {
                return Err(inconsistent());
            }
            Ok(index as u8)
        })
        .collect::<Result<_>>()?;
    fight.player.potion_slot_indices = slots;
    Ok(())
}

/// Split this pet between the upstream board translator and the native
/// creature arena. The observation retains the whole game-side pet.
fn translate_paels_legion(board: &mut Value) -> Result<Option<(i32, i32)>> {
    let invalid = || {
        fail(
            "native_current_pet",
            "Pael's Legion lacks a matching settled pet or cooldown",
        )
    };
    let mut pets = list(board, "pets", 32)?
        .iter()
        .enumerate()
        .filter(|(_, pet)| observation::monster_kind(pet) == Some(MonsterKind::PaelsLegion));
    let pet = pets.next();
    let mut relics = list(&board["run_state"], "relics", 128)?
        .iter()
        .enumerate()
        .filter(|(_, relic)| relics::id(relic) == Some(sts2_core::RelicId::PaelsLegion));
    let relic = relics.next();
    if pets.next().is_some() || relics.next().is_some() {
        return Err(invalid());
    }
    let (pet_index, pet, relic_index, relic) = match (pet, relic) {
        (None, None) => return Ok(None),
        (Some((i, pet)), Some((j, relic))) => (i, pet, j, relic),
        _ => return Err(invalid()),
    };
    let id = number(pet, "combat_id", u32::MAX.into())?;
    let max_hp = number(pet, "max_hp", 100_000)?;
    // The pinned core's display pet has full HP, no block, powers or moves.
    // Reject a different state rather than approximating it with summon_pet.
    if max_hp == 0
        || pet["hp"] != max_hp
        || pet["is_alive"] != true
        || pet["is_hittable"] != true
        || pet["block"] != 0
        || !list(pet, "powers", 64)?.is_empty()
        || !list(pet, "intents", 8)?.is_empty()
        || !list(pet, "move_history", 1024)?.is_empty()
        || list(board, "enemies", 32)?
            .iter()
            .any(|enemy| enemy["combat_id"] == id)
        || relic["is_melted"] == true
        || relic["is_wax"] == true
    {
        return Err(invalid());
    }
    // On a settled frame the active status with a hidden counter is the
    // armed state. Pending doubles are excluded by the play-pile gate.
    let max_cooldown = i64::from(sts2_content::relics::shop_event::PAELS_LEGION_TURNS);
    let counter = match (relic["status"].as_str(), &relic["counter"]) {
        (Some("active"), value) if value.is_null() || value == &json!(0) => 0,
        (Some("normal"), value)
            if value
                .as_i64()
                .is_some_and(|n| (1..=max_cooldown).contains(&n)) =>
        {
            value.as_i64().unwrap() as i32
        }
        _ => return Err(invalid()),
    };
    board["run_state"]["relics"][relic_index]["counter"] = json!(counter);
    board["pets"]
        .as_array_mut()
        .expect("checked pet list")
        .remove(pet_index);
    Ok(Some((max_hp as i32, counter)))
}

pub(super) fn reconstruct(board: &Value, rm: &mut RunManager) -> Result<()> {
    let mut current = board.clone();
    let paels_legion = translate_paels_legion(&mut current)?;
    let relics = current["run_state"]["relics"]
        .as_array_mut()
        .expect("admitted relics");
    for relic in relics.iter_mut() {
        if let Some(id) = relics::id(relic) {
            let name = id.to_python_name();
            let counter = match relic["counter"].as_i64() {
                Some(shown) => engine_counter(name, shown),
                None => engine_counter_unshown(name),
            };
            if let Some(counter) = counter {
                relic["counter"] = json!(counter);
            }
        }
    }
    engine::remove_pickup_only_relics(relics);
    for enemy in current["enemies"].as_array_mut().expect("admitted enemies") {
        enemy["move_state"] = enemy["current_move"].take();
        // The native restore accepts completed bookkeeping. Construct the
        // subobject explicitly. The rolled-state log and resumed move are
        // deliberately absent, including in an archival replay.
        if enemy["completed_move_flags"].is_object() {
            enemy["ai"] = enemy["completed_move_flags"].take();
        }
    }
    let stamp = |cards: &mut Value| {
        for card in cards.as_array_mut().into_iter().flatten() {
            if card["observer_enchantment_status"] != "Disabled"
                || !card["combat_vars"]["enchantment_used"].is_null()
            {
                continue;
            }
            if let Some(used) = card["enchantment"]
                .as_str()
                .and_then(EnchantmentId::from_wire_name)
                .and_then(engine::enchantment_used_var)
            {
                card["combat_vars"]["enchantment_used"] = json!(used);
            }
        }
    };
    stamp(&mut current["hand"]);
    for pile in ["draw_pile", "discard_pile", "exhaust_pile", "play_pile"] {
        stamp(&mut current[pile]["cards"]);
    }
    let character = sts2_wire::emit::names::character_str(rm.character_id);
    let (mut wire, warnings) =
        board::combat_wire(&current, Some(character), rm.ascension_level.into(), 0, 0)
            .map_err(|e| fail("native_current_board", e.to_string()))?;
    if !warnings.is_empty() {
        return Err(fail("native_current_board_warning", warnings.join(" | ")));
    }
    import_sly(&current, &mut wire);
    import_power_tally(
        &current["player"],
        &mut wire["player"],
        "VOIDFORM",
        "VoidFormCardsPlayedThisTurn",
        "native_current_void_form",
    )?;
    for (enemy, translated) in current["enemies"]
        .as_array()
        .into_iter()
        .flatten()
        .zip(wire["encounter"].as_array_mut().into_iter().flatten())
    {
        // The producer's DynamicVars.Gold is the amount already stolen.
        // The amount field remains the gain on the next hit.
        import_power_tally(
            enemy,
            translated,
            "THIEVERY",
            "Gold",
            "native_current_thievery",
        )?;
    }
    let mirror = combat_mirror::build_state(&wire)
        .map_err(|e| fail("native_current_mirror", e.to_string()))?;
    // The pinned wire parser uses zero as its missing-damage sentinel.
    // verify_board required an explicit amount and hit count for every attack.
    // The final telegraph check below still proves the engine displays that zero.
    let observed_zero = list(board, "enemies", 32)?.iter().any(|enemy| {
        enemy["intents"].as_array().is_some_and(|intents| {
            intents.iter().any(|intent| {
                matches!(
                    norm_id(&intent["intent_type"]).as_str(),
                    "ATTACK" | "DEATHBLOW"
                ) && intent["damage"] == 0
            })
        })
    });
    if !mirror.intent_damage_known && !observed_zero {
        return Err(fail(
            "native_current_intent",
            "The game did not provide all current attack damage",
        ));
    }
    let mut fight = mirror.state;
    for (row, uid) in list(board, "enemies", 32)?
        .iter()
        .zip(fight.enemy_uids.iter())
    {
        // Wire inverts damage with ordinary Weak. Paper Krane modifies the
        // forward multiplier, so use the named move from the pinned factory
        // instead. Neither Myte attack depends on its slot or on a roll.
        if row["id"] == "MYTE"
            && matches!(
                row["current_move"].as_str(),
                Some("BITE_MOVE" | "SUCK_MOVE")
            )
            && fight.relics.iter().any(|r| r.kind == RelicKind::PaperKrane)
            && list(row, "powers", 128)?
                .iter()
                .any(|p| p["id"] == "WEAK_POWER")
        {
            let enemy = fight
                .creatures
                .iter_mut()
                .find(|c| c.id == uid.0 && c.species == Some(MonsterKind::Myte))
                .ok_or_else(|| fail("native_current_intent", "Missing Myte identity"))?;
            let mut ai = sts2_content::monster_dispatch::build_ai_for_version(
                MonsterKind::Myte,
                Default::default(),
                Default::default(),
                rm.ascension_level,
                model::BUILD,
            );
            if !ai.force_current_state_by_name_unlogged(string(row, "current_move")?) {
                return Err(fail("native_current_intent", "Unknown Myte move"));
            }
            enemy.intent = ai
                .current_move_opt()
                .and_then(|m| m.intents.first().copied());
            enemy.ai = Some(ai);
            // check_telegraphs below must still match every icon and hit.
            continue;
        }
        if !awaiting_test_subject_respawn(row) {
            continue;
        }
        let enemy = fight
            .creatures
            .iter_mut()
            .find(|creature| creature.id == uid.0)
            .ok_or_else(|| fail("native_current_intent", "Missing the downed Test Subject"))?;
        let ai = enemy.ai.as_mut().ok_or_else(|| {
            fail(
                "native_current_intent",
                "Missing Test Subject's original move graph",
            )
        })?;
        if !ai.force_current_state_by_name_unlogged("RESPAWN") {
            return Err(fail(
                "native_current_intent",
                "Missing the native respawn move",
            ));
        }
        // The live frame identifies the currently displayed move. Keep all
        // restored counters and take both icons from the original move table.
        enemy.intent = ai
            .current_move_opt()
            .and_then(|current| current.intents.first().copied());
    }
    if fight.player.character != Some(rm.character_id) {
        return Err(fail(
            "native_current_character",
            "The reconstructed character differs from the run",
        ));
    }
    verify_character_state(board, &fight, rm.character_id)?;
    // Regent.Forge changes the blade instance, while the seedless importer
    // rebuilds its printed single-target spec. Never replay Forge here.
    if fight.player_power_amount(sts2_core::PowerKind::SeekingEdge) > 0 {
        for (row, uid) in list(board, "hand", 32)?.iter().zip(&fight.player.hand) {
            if instinct_screens::registry_id(&row["id"]) != "SOVEREIGN_BLADE" {
                continue;
            }
            let blade = fight
                .cards
                .iter_mut()
                .find(|c| c.uid == *uid)
                .ok_or_else(|| schema("missing Sovereign Blade instance"))?;
            if blade.card_id != sts2_core::cards::CardId::SovereignBlade
                || row["target_type"] != "AllEnemies"
                || !list(row, "valid_target_indices", 32)?.is_empty()
            {
                return Err(schema("Seeking Edge and Sovereign Blade targets disagree"));
            }
            blade.target_type = sts2_core::cards::TargetType::AllEnemies;
        }
    }
    if let Some((hp, counter)) = paels_legion {
        if !fight
            .relics
            .iter()
            .any(|r| r.kind == RelicKind::PaelsLegion && r.counter == counter && !r.is_melted)
        {
            return Err(fail(
                "native_current_pet",
                "The native relic cooldown did not survive translation",
            ));
        }
        fight.summon_pet(MonsterKind::PaelsLegion, hp);
        fight
            .assert_invariants()
            .map_err(|why| fail("native_current_pet", why))?;
        current["pets"] = board["pets"].clone();
    }
    restore_potion_slots(board, &mut fight)?;
    // Older sanitized archives lack these fields and preserve their legacy
    // interpretation. Session admission requires them for live observations.
    if !board["player"][ENERGY_SPENT].is_null() {
        fight.combat_log.energy_spent_this_turn =
            number(&board["player"], ENERGY_SPENT, i32::MAX as u64)? as i32;
    }
    if !board["player"][FINISHED_PLAYS].is_null() {
        fight.combat_log.player_card_plays_this_combat =
            number(&board["player"], FINISHED_PLAYS, i32::MAX as u64)? as u32;
    }
    fight.run_rng = rm.run_state.rng.clone();
    fight.enemy_side_capture = None;
    fight.enemy_side_replay = None;
    fight.player.pinned_top.clear();
    fight.player.pinned_bottom.clear();
    sts2_core::blindfold::belief_root(&mut fight, 0);
    if let Some(reason) = instinct_combat::enter_live_combat(
        rm,
        fight,
        &current,
        instinct_combat::room_kind(&current),
    ) {
        return Err(fail("native_current_encounter", reason));
    }
    restore_swipes(board, rm)?;
    engine::check_telegraphs(board, rm, false)
}
