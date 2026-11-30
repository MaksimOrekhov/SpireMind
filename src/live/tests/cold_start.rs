use std::process::Command;

use super::{Event, Session, Value, engine, json, model, native_board};

const CHILD_MODE: &str = "SPIREMIND_COLD_POTION_TEST";

#[test]
fn cold_targeted_potion_is_order_independent() {
    let Ok(mode) = std::env::var(CHILD_MODE) else {
        let module = module_path!().split_once("::").unwrap().1;
        let name = format!("{module}::cold_targeted_potion_is_order_independent");
        let outcomes: Vec<Value> = ["replay", "replay-forced", "live", "live-forced"]
            .into_iter()
            .map(|mode| {
                let child = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &name, "--nocapture"])
                    .env(CHILD_MODE, mode)
                    .output()
                    .unwrap();
                let stdout = String::from_utf8(child.stdout).unwrap();
                assert!(
                    child.status.success(),
                    "{mode}: {stdout}\n{}",
                    String::from_utf8_lossy(&child.stderr)
                );
                let json = stdout
                    .lines()
                    .find_map(|line| line.strip_prefix("policy: "));
                serde_json::from_str(json.expect("child did not evaluate the battle")).unwrap()
            })
            .collect();
        assert!(outcomes.windows(2).all(|pair| pair[0] == pair[1]));
        return;
    };

    let _scope = sts2_e2e::build::Scope::enter(model::BUILD);
    assert_eq!(
        sts2_core::potion_effects::lookup_target_type(sts2_core::PotionKind::WeakPotion),
        None,
        "the regression must start with a fresh registry"
    );

    let mut session = Session::new(1);
    let mut observe = |raw: &Value| {
        if mode.starts_with("replay") {
            return super::super::sanitize_capture(raw).unwrap();
        }
        let Event::Observation(position) = session.accept(raw).unwrap() else {
            panic!("expected a live observation");
        };
        session.observe_native(raw, position).unwrap()
    };

    let mut raw = native_board();
    if mode.ends_with("-forced") {
        let mut forced = raw.clone();
        forced["state_id"] = json!(10);
        forced["request_id"] = json!("a3");
        forced["hand"] = json!([]);
        let obs = observe(&forced);
        let run = engine::reconstruct(&obs).unwrap();
        let (_, actions) = engine::checked_actions(&obs, &run).unwrap();
        assert_eq!(
            actions,
            vec![json!({"action_id":0,"action":{"kind":"end_turn"}})]
        );
    }

    raw["potions"] = json!([
        {"slot":0,"empty":false,"id":"BLOCK_POTION","name":"Block Potion",
         "usage":"CombatOnly","target_type":"AnyPlayer","requires_target":false,"can_use":true},
        {"slot":1,"empty":true},
        {"slot":2,"empty":false,"id":"WEAK_POTION","name":"Weak Potion",
         "usage":"CombatOnly","target_type":"AnyEnemy","requires_target":true,"can_use":true,
         "valid_target_indices":[0,1]},
        {"slot":3,"empty":true}
    ]);
    raw["run_state"]["potion_slot_count"] = json!(4);
    raw["run_state"]["potions"] = raw["potions"].clone();
    raw["available_actions"] = json!(["PLAY", "END_TURN", "POTION"]);

    let obs = observe(&raw);
    let mut run = engine::reconstruct(&obs).unwrap();
    let (rows, actions) = engine::checked_actions(&obs, &run).unwrap();
    let targets: Vec<_> = actions
        .iter()
        .filter(|row| row["action"]["id"] == "WEAK_POTION")
        .map(|row| {
            let index = row["action_id"].as_u64().unwrap() as usize;
            (
                &rows[index]["slot"],
                &row["action"]["slot"],
                &row["action"]["target"]["combat_id"],
            )
        })
        .collect();
    assert_eq!(
        targets,
        vec![
            (&json!(1), &json!(2), &json!(91)),
            (&json!(1), &json!(2), &json!(93))
        ]
    );
    let decision = engine::checked_decision(&obs, &mut run, &rows).unwrap();
    println!(
        "policy: {}",
        json!({"actions": actions, "classes": decision.classes, "members": decision.members})
    );
}
