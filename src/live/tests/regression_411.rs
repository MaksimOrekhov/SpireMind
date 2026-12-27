use super::*;
use std::{collections::BTreeSet, fs, path::PathBuf};
use sts2_e2e::{
    build::Scope,
    env::{Driver, Next},
    net::PolicyRow,
    tokens::{TokCache, encode_for},
};

pub(super) fn session() -> PathBuf {
    std::env::var_os("SPIREMIND_A6_SESSION")
        .expect("point at a local A6 session")
        .into()
}
pub(super) fn capture(id: u64) -> Value {
    let path = fs::read_dir(session().join("captures"))
        .unwrap()
        .flatten()
        .find(|f| {
            f.file_name()
                .to_string_lossy()
                .ends_with(&format!("-{id}.json"))
        })
        .unwrap();
    serde_json::from_slice(&fs::read(path.path()).unwrap()).unwrap()
}
fn permutations(xs: &mut [Value], offset: usize, out: &mut Vec<Vec<Value>>) {
    if offset == xs.len() {
        out.push(xs.to_vec());
        return;
    }
    for i in offset..xs.len() {
        xs.swap(offset, i);
        permutations(xs, offset + 1, out);
        xs.swap(offset, i);
    }
}

#[test]
#[ignore = "local Defect A6 session and original AllChar weights"]
fn a6_reward_permutations() {
    let _scope = Scope::enter(model::BUILD);
    let pin = model::Checkpoint::AllChar;
    let net = model::load_checkpoint(pin, &pin.default_weights()).unwrap();
    let mut seen = BTreeSet::new();
    for i in [
        22, 37, 131, 165, 199, 238, 309, 339, 369, 402, 474, 549, 593, 632, 702, 743, 774, 821,
        833, 840, 936, 988,
    ] {
        let mut raw = capture(i);
        let mut cards = raw["cards"].as_array().unwrap().clone();
        let mut variants = vec![];
        permutations(&mut cards, 0, &mut variants);
        let mut first = None;
        let mut winners = BTreeSet::new();
        let mut fields = BTreeSet::new();
        let mut bag = std::collections::BTreeMap::<String, f64>::new();
        let count = variants.len() as f64;
        for mut offer in variants {
            for (index, c) in offer.iter_mut().enumerate() {
                c["index"] = json!(index);
            }
            raw["cards"] = json!(offer);
            let obs = super::super::sanitize_capture(&raw).unwrap();
            let mut rm = engine::reconstruct(&obs).unwrap();
            let (rows, actions) = engine::checked_actions(&obs, &rm).unwrap();
            let Next::Decision(d) = Driver::new(0).peek(&mut rm) else {
                panic!()
            };
            assert_eq!(json!(d.actions), rows);
            let row: PolicyRow = encode_for(&net, &d, &rm, &mut TokCache::new())
                .unwrap()
                .into();
            assert!(
                row == model::policy_tokens(&net, &d, &rm, &mut TokCache::new())
                    .unwrap()
                    .into()
            );
            let logits = net.try_logits(&row).unwrap();
            let ranked = json!(crate::contract::rank(&d.classes, &d.members, &logits).unwrap());
            let live = engine::advise(&net, &obs).unwrap();
            assert_eq!(ranked, live["recommendations"]);
            assert_eq!(live["legal_actions"], json!(actions));
            let mut details = vec![];
            for (rank, r) in ranked.as_array().unwrap().iter().enumerate() {
                let n = r["representative_action_id"].as_u64().unwrap() as usize;
                let a = &actions[n]["action"];
                if let Some(idx) = a["offer_index"].as_u64() {
                    assert_eq!(rows[n]["idx"], idx);
                    assert_eq!(a["id"], offer[idx as usize]["id"]);
                    assert_eq!(a["upgrade_level"], offer[idx as usize]["upgrade_level"]);
                } else {
                    assert_eq!(a["kind"], "skip");
                }
                let id = a["id"].as_str().unwrap_or("skip").to_owned();
                if rank == 0 {
                    winners.insert(id.clone());
                }
                *bag.entry(id.clone()).or_default() += r["policy_probability"].as_f64().unwrap();
                details.push(json!([id, r["policy_logit"], r["policy_probability"]]));
            }
            fields.extend(super::super::compatibility::different_token_fields(
                first.get_or_insert(row.clone()),
                &row,
            ));
            seen.insert((i, raw["cards"].to_string()));
            eprintln!("ORDER {i} {}", json!(details));
        }
        for weight in bag.values_mut() {
            *weight /= count;
        }
        assert!((bag.values().sum::<f64>() - 1.0).abs() < 1e-5);
        eprintln!("SET {i} {winners:?} {fields:?} mean={bag:?}");
    }
    assert_eq!(seen.len(), 276);
}
