use serde_json::{Value, json};

use super::session::Position;

pub(super) const VERSION: u8 = 1;

/// Stopwatch in the Windows producer reads the same system-wide QPC clock.
/// This timestamp is display telemetry and never enters an observation.
#[cfg(windows)]
pub(super) fn render_clock() -> Option<i64> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(value: *mut i64) -> i32;
    }
    let mut counter = 0;
    // SAFETY: QueryPerformanceCounter writes one LARGE_INTEGER to this live out-pointer.
    (unsafe { QueryPerformanceCounter(&mut counter) } != 0 && counter > 0).then_some(counter)
}

#[cfg(not(windows))]
pub(super) fn render_clock() -> Option<i64> {
    None
}

pub(super) fn frame(position: Position, status: &str) -> Value {
    json!({
        "action": "spiremind_hud", "version": VERSION,
        "request_id": format!("a{}", position.request_id),
        "state_id": position.state_id, "status": status
    })
}

pub(super) fn clear(position: Position) -> Value {
    frame(position, "clear")
}

pub(super) fn result(position: Position, result: &Value) -> Option<Value> {
    let status = result["status"].as_str()?;
    let mut message = frame(position, status);
    message["context"] = result["context"].clone();
    message["receive_to_result_ms"] = result["receive_to_result_ms"].clone();
    message["forward_ms"] = result["forward_ms"].clone();
    let find = |id: &Value| {
        result["legal_actions"]
            .as_array()?
            .iter()
            .find(|row| row.get("action_id") == Some(id))
            .and_then(|row| row.get("action"))
    };
    let items = match status {
        "ok" => result["recommendations"]
            .as_array()?
            .iter()
            .take(3)
            .map(|class| {
                suggestion(
                    find(&class["representative_action_id"])?,
                    &class["policy_probability"],
                )
            })
            .collect::<Option<Vec<_>>>()?,
        "forced" => vec![suggestion(
            find(&result["forced_action_id"])?,
            &Value::Null,
        )?],
        "blocked" => {
            message["reason"] = result["error"]["code"].clone();
            Vec::new()
        }
        _ => return None,
    };
    message["suggestions"] = json!(items);
    if status != "blocked"
        && let Some(view) = result.get("strategy")
    {
        message["strategy"] = view.clone();
    }
    Some(message)
}

pub(super) fn suggestion(action: &Value, probability: &Value) -> Option<Value> {
    let kind = action["kind"].as_str()?;
    let mut out = match kind {
        "play" => json!({
            "hand_index":action["card"]["hand_index"], "instance_id":action["card"]["instance_id"],
            "card_id":action["card"]["id"]
        }),
        "potion" => json!({"slot":action["slot"], "potion_id":action["id"]}),
        "reward_card" => json!({"offer_index":action["offer_index"],"card_id":action["id"]}),
        "move" => json!({"row":action["row"],"col":action["col"]}),
        "shop_offer" => {
            let mut item = json!({
                "offer_index":action["offer_index"],"instance_id":action["instance_id"],
                "shop_kind":action["shop_kind"],"price":action["price"],
            });
            if action["shop_kind"] == "remove_card" {
                item["deck_instance_id"] = action["removal_card"]["instance_id"].clone();
            } else {
                item["item_id"] = action["id"].clone();
            }
            item
        }
        "shop_remove_pick" => json!({
            "offer_index":action["offer_index"],"instance_id":action["instance_id"],
            "card_id":action["id"],"price":action["price"]
        }),
        "rest_option" | "event_option" => json!({"offer_index":action["offer_index"],
            "instance_id":action["instance_id"],"item_id":action["id"]}),
        "run_offer" => json!({"offer_index":action["offer_index"],
            "instance_id":action["instance_id"],"item_id":action["id"],"slot":action["slot"]}),
        "rest_upgrade_pick" | "combat_choice_pick" => json!({"offer_index":action["offer_index"],
            "instance_id":action["instance_id"],"card_id":action["id"]}),
        "skip" | "end_turn" | "shop_leave" | "rest_leave" | "combat_choice_confirm" => json!({}),
        _ => return None,
    };
    out["display_kind"] = json!(if kind == "play" { "card" } else { kind });
    if !action["target"].is_null() {
        out["enemy_index"] = action["target"]["enemy_index"].clone();
        out["combat_id"] = action["target"]["combat_id"].clone();
    }
    if !probability.is_null() {
        out["policy_probability"] = probability.clone();
    }
    Some(out)
}
