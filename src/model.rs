use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Instant,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sts2_core::{CharacterId, GameVersion, run_manager::RunManager};
use sts2_e2e::{
    env::Decision,
    net::{E2eNet, PolicyRow},
    schema::{N_CAT, N_CONT, sc, sec, slot, xc, xf},
    tokens::{TokCache, TokRow, encode_for, without_row_dump},
};

use crate::{Failure, Result};

pub const BUILD: GameVersion = GameVersion::V0_111_0;
pub const ASCENSION: u8 = 10;
pub const REVISION: &str = env!("SPIRE_MENTOR_REV");
pub const OBSERVATION: &str = "upstream-policy-without-enemy-forecast-v1";
pub const OBSERVED_COMBAT: &str = "upstream-policy-visible-combat-telegraphs-v2";

#[derive(Deserialize, Serialize)]
pub struct ModelPin {
    pub name: String,
    release: String,
    file: String,
    sha256: String,
    bytes: u64,
    format: String,
    game_version: String,
    license: String,
}

pub fn pin() -> ModelPin {
    Checkpoint::Ironclad.pin()
}

pub fn default_weights() -> PathBuf {
    Checkpoint::Ironclad.default_weights()
}

pub fn observed_character(run: &Value) -> Result<CharacterId> {
    let name = run["character"].as_str().unwrap_or_default();
    sts2_e2e::env::parse_character_for(name, BUILD)
        .map_err(|_| Failure::new("unsupported_run", "Unsupported or missing run character"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Checkpoint {
    Ironclad,
    AllChar,
}

impl Checkpoint {
    pub fn for_character(character: CharacterId) -> Self {
        match character {
            CharacterId::Ironclad => Self::Ironclad,
            _ => Self::AllChar,
        }
    }

    pub fn pin(self) -> ModelPin {
        let source = match self {
            Self::Ironclad => include_str!("../pins/instinct.json"),
            Self::AllChar => include_str!("../pins/instinct-allchar.json"),
        };
        serde_json::from_str(source).expect("checked-in model pin")
    }

    pub fn default_weights(self) -> PathBuf {
        Path::new(".local/weights").join(self.pin().file)
    }
}

pub struct LiveModels {
    ironclad: E2eNet,
    allchar_path: PathBuf,
    allchar: Option<Result<E2eNet>>,
}

impl LiveModels {
    pub fn new(ironclad: E2eNet, allchar_path: Option<PathBuf>) -> Self {
        Self {
            ironclad,
            allchar_path: allchar_path.unwrap_or_else(|| Checkpoint::AllChar.default_weights()),
            allchar: None,
        }
    }

    pub fn selected(&mut self, character: CharacterId) -> Result<&E2eNet> {
        match Checkpoint::for_character(character) {
            Checkpoint::Ironclad => Ok(&self.ironclad),
            Checkpoint::AllChar => self
                .allchar
                .get_or_insert_with(|| load_checkpoint(Checkpoint::AllChar, &self.allchar_path))
                .as_ref()
                .map_err(|error| Failure::new(error.code, format!("AllChar: {}", error.message))),
        }
    }
}

pub fn check_build(actual: &str) -> Result<()> {
    if actual == BUILD.as_str() {
        Ok(())
    } else {
        Err(Failure::new(
            "incompatible_game_version",
            format!(
                "Expected {} for this Instinct checkpoint, got {actual}",
                BUILD.as_str()
            ),
        ))
    }
}

pub fn load(path: &Path) -> Result<E2eNet> {
    load_checkpoint(Checkpoint::Ironclad, path)
}

pub fn load_checkpoint(checkpoint: Checkpoint, path: &Path) -> Result<E2eNet> {
    let pin = checkpoint.pin();
    let metadata = fs::metadata(path).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            Failure::new(
                "missing_weights",
                "Run python scripts/setup.py or supply --weights",
            )
        } else {
            Failure::new("weights_io", error.to_string())
        }
    })?;
    if !metadata.is_file() || metadata.len() != pin.bytes {
        return Err(Failure::new(
            "weights_integrity",
            "Unexpected weights file or size",
        ));
    }
    let bytes = fs::read(path).map_err(|e| Failure::new("weights_io", e.to_string()))?;
    if format!("{:x}", Sha256::digest(&bytes)) != pin.sha256 {
        return Err(Failure::new(
            "weights_integrity",
            "SHA-256 does not match the model pin",
        ));
    }
    let net = E2eNet::from_bytes(&bytes).map_err(|e| Failure::new("invalid_weights", e))?;
    let header = net.header();
    check_build(header.game_version.as_deref().unwrap_or("missing"))?;
    if header.format != pin.format
        || pin.game_version != BUILD.as_str()
        || header.schema_sha256.as_deref()
            != Some("7afdc933284d80e400138267d46e51e2625a3ff09671d1028b131300c09f7f79")
        || header.vocab_sha256.as_deref()
            != Some("bac088c69d8e149cd9cb7ac81a07d4a3af360d35b7da37f9cc16537705667aaf")
    {
        return Err(Failure::new(
            "invalid_weights",
            "Model metadata differs from the pin",
        ));
    }
    Ok(net)
}

pub fn policy_tokens(
    net: &E2eNet,
    d: &Decision,
    rm: &RunManager,
    cache: &mut TokCache,
) -> Result<TokRow> {
    let mut tokens = without_row_dump(|| encode_for(net, d, rm, cache))
        .map_err(|e| Failure::new("encoder", e))?;
    if d.is_combat() {
        // The policy encoder also predicts later moves from internal AI state.
        // Use its zero/absent values for those fields, keeping the current telegraph.
        for row in tokens.cat.as_chunks_mut::<N_CAT>().0 {
            row[const { xc("X_FC1") }..=const { xc("X_FC3") }].fill(0);
        }
        for row in tokens.cont.as_chunks_mut::<N_CONT>().0 {
            row[const { xf("E_F1_CERT") }..=const { xf("E_F3_TOT") }].fill(0);
        }
    }
    Ok(tokens)
}

pub fn infer(
    net: &E2eNet,
    d: &Decision,
    rm: &RunManager,
    cache: &mut TokCache,
) -> Result<(Vec<f32>, f64)> {
    let row: PolicyRow = policy_tokens(net, d, rm, cache)?.into();
    forward(net, d, &row)
}

pub fn observed_combat_row(net: &E2eNet, d: &Decision, rm: &RunManager) -> Result<PolicyRow> {
    let mut tokens = policy_tokens(net, d, rm, &mut TokCache::new())?;
    for (i, continuous) in tokens
        .cont
        .as_chunks_mut::<N_CONT>()
        .0
        .iter_mut()
        .enumerate()
    {
        if tokens.sec[i] != const { sec("ENEMY") } {
            continue;
        }
        // The UI shows effective attack damage and hit count. It does
        // not supply the engine's base attack amount or internal numbers
        // attached to non-attack icons.
        continuous[const { sc("E_AMT") }] = 0;
        if continuous[const { sc("E_ALIVE") }] == 0 {
            // A corpse can retain its former engine intent while the
            // player has no current telegraph for it.
            tokens.cat[i * N_CAT + const { slot("intent") }] = 0;
            continuous[const { sc("E_EFF") }..=const { sc("E_TOT") }].fill(0);
        }
    }
    Ok(tokens.into())
}

pub fn forward(net: &E2eNet, d: &Decision, row: &PolicyRow) -> Result<(Vec<f32>, f64)> {
    let start = Instant::now();
    let logits = net
        .try_logits(row)
        .map_err(|e| Failure::new("inference", e))?;
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    validate_logits(d.members.len(), &logits)?;
    Ok((logits, ms))
}

pub fn validate_logits(classes: usize, logits: &[f32]) -> Result<()> {
    if classes < 2 || logits.len() != classes || logits.iter().any(|value| !value.is_finite()) {
        return Err(Failure::new(
            "malformed_upstream_response",
            "Expected one finite logit per policy class",
        ));
    }
    Ok(())
}
