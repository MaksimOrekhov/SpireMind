use serde_json::Value;
use sts2_core::RelicId;

use crate::{Failure, Result};

pub(super) fn id(row: &Value) -> Option<RelicId> {
    let name = row["id"].as_str()?;
    sts2_content::names::relic_id_from_str_any_build(name.strip_prefix("RELIC.").unwrap_or(name))
}

pub(super) fn toy_box_related(row: &Value) -> bool {
    row["is_wax"] == true || row["is_melted"] == true || id(row) == Some(RelicId::ToyBox)
}

// Off-combat only. Upstream graft restores the melted set but deliberately
// skips Toy Box's modulo display and does not restore wax membership.
pub(super) fn restore_toy_box(
    rows: &[Value],
    run: &mut sts2_core::runstate::RunState,
) -> Result<()> {
    use sts2_content::relics::shop_event::{TOY_BOX_COMBATS, toy_box_relics};
    use sts2_e2e::snapshot::display_counter;
    if !rows.iter().any(toy_box_related) {
        return Ok(());
    }
    let invalid = || {
        Failure::new(
            "toy_box_state",
            "Incomplete or inconsistent Toy Box relics or counter",
        )
    };
    let mut wax = std::collections::BTreeSet::new();
    let mut melted = std::collections::BTreeSet::new();
    let mut toy = None;
    if rows.len() != run.relics.len() {
        return Err(invalid());
    }
    for (row, &kind) in rows.iter().zip(&run.relics) {
        if id(row) != Some(kind) {
            return Err(invalid());
        }
        let is_wax = row["is_wax"].as_bool().ok_or_else(invalid)?;
        let is_melted = row["is_melted"].as_bool().ok_or_else(invalid)?;
        if kind == RelicId::ToyBox && (is_wax || toy.replace(row).is_some()) {
            return Err(invalid());
        }
        if is_wax
            && (toy.is_none()
                || !wax.insert(kind)
                || run.relics.iter().filter(|&&r| r == kind).count() != 1)
        {
            return Err(invalid());
        }
        if is_melted {
            if !is_wax || wax.len() != melted.len() + 1 {
                return Err(invalid());
            }
            melted.insert(kind);
        }
    }
    let toy = toy.ok_or_else(invalid)?;
    if wax.len() != toy_box_relics(run.game_version) || run.melted_relics != melted {
        return Err(invalid());
    }
    // With every wax relic accounted for, each completed interval is
    // witnessed by exactly one melt. Invert the pinned display function.
    let first = melted.len() as i32 * TOY_BOX_COMBATS;
    let last = (first + TOY_BOX_COMBATS - 1).min(wax.len() as i32 * TOY_BOX_COMBATS);
    let mut matching = (first..=last)
        .filter(|&n| serde_json::json!(display_counter("TOY_BOX", i64::from(n))) == toy["counter"]);
    let counter = matching.next().ok_or_else(invalid)?;
    if matching.next().is_some() {
        return Err(invalid());
    }
    run.wax_relics = wax;
    run.relic_counters.insert(RelicId::ToyBox, counter);
    Ok(())
}

pub(super) fn has_private_latch(relic: RelicId) -> bool {
    use RelicId::*;
    matches!(
        relic,
        Vambrace
            | RuinedHelmet
            | Permafrost
            | CentennialPuzzle
            | UnsettlingLamp
            | ThrowingAxe
            | LizardTail
    )
}

// Settled single-player combat. Active/normal is a per-combat icon on these
// three relics. Lizard Tail's disabled icon survives room transitions.
pub(super) fn status_values(relic: RelicId) -> Option<[(&'static str, i32); 2]> {
    use RelicId::*;
    match relic {
        Vambrace | ThrowingAxe => Some([("active", 0), ("normal", 1)]),
        UnsettlingLamp => Some([("active", 0), ("normal", 2)]),
        LizardTail => Some([("normal", 0), ("disabled", 1)]),
        _ => None,
    }
}

pub(super) fn combat_counter(row: &Value) -> Result<Option<i32>> {
    let Some(relic) = id(row).filter(|&relic| has_private_latch(relic)) else {
        return Ok(None);
    };
    let derived = if let Some(values) = status_values(relic) {
        values.into_iter().find_map(|(status, counter)| {
            (row["observer_relic_status"] == status).then_some(counter)
        })
    } else if matches!(relic, RelicId::Permafrost | RelicId::CentennialPuzzle) {
        row["observer_trigger_seen"].as_bool().map(i32::from)
    } else {
        None
    };
    derived.map(Some).ok_or_else(|| {
        Failure::new(
            "relic_public_state_missing",
            "A combat relic has no verified public spent-state carrier",
        )
    })
}
