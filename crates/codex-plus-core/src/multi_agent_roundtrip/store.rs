//! 往返验证结果存档：每个（供应商, 模型）只留最新一次，连同当时的端点、凭据、CLI 版本。
//! 读的时候和现在的比，任何一项变了就算过期（第 4 步自动应用只认没过期的）。

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{AttemptOutcome, Reason, RoundtripVerdict};
use crate::diagnostic_redaction::redact_message;
use crate::gateway::roundtrip::ProbeMode;
use crate::settings::RelayProfile;

const FILE: &str = "multi-agent-roundtrip.json";
const SCHEMA: u8 = 1;
/// 同一进程里的读改写串行（同一时间只跑一个验证，这里只防界面读和验证写撞在一起）。
static WRITE: Mutex<()> = Mutex::new(());

/// 结果在什么条件下得出：端点（协议 + 地址的哈希）、凭据（Key 标识 + Key 原文的哈希）、Codex CLI 版本。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoundtripFingerprint {
    pub endpoint: String,
    pub key_id: String,
    pub key_digest: String,
    pub cli_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FingerprintPart {
    Endpoint,
    Credential,
    CliVersion,
}

impl RoundtripFingerprint {
    /// `relay` 已换成这次用的 Key（见 `gateway::probe::select_key`）。
    pub fn for_relay(relay: &RelayProfile, key_id: &str, cli_version: &str) -> Self {
        let base_url = relay.base_url.trim().trim_end_matches('/');
        let secret = crate::relay_config::relay_profile_api_key(relay);
        let secret = secret.trim();
        Self {
            endpoint: short_digest(&format!(
                "{:?}
{base_url}",
                relay.protocol
            )),
            key_id: key_id.to_string(),
            key_digest: if secret.is_empty() {
                String::new()
            } else {
                short_digest(secret)
            },
            cli_version: cli_version.to_string(),
        }
    }

    /// 和 `current` 比有哪些部分变了（按 [`FingerprintPart`] 的顺序，不重复）。
    pub fn changed_parts(&self, current: &Self) -> Vec<FingerprintPart> {
        [
            (FingerprintPart::Endpoint, self.endpoint == current.endpoint),
            (
                FingerprintPart::Credential,
                self.key_id == current.key_id && self.key_digest == current.key_digest,
            ),
            (
                FingerprintPart::CliVersion,
                self.cli_version == current.cli_version,
            ),
        ]
        .into_iter()
        .filter(|(_, same)| !same)
        .map(|(part, _)| part)
        .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoundtripDetails {
    pub attempts: Vec<AttemptOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoundtripRecord {
    pub provider_id: String,
    pub model: String,
    pub fingerprint: RoundtripFingerprint,
    pub verdict: RoundtripVerdict,
    pub mode: Option<ProbeMode>,
    pub ts_ms: u64,
    pub details: RoundtripDetails,
}

/// 查到的存档和它相对现在过期在哪（空 = 仍然有效）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoundtripLookup {
    pub record: RoundtripRecord,
    pub changed: Vec<FingerprintPart>,
}

impl RoundtripLookup {
    pub fn is_fresh(&self) -> bool {
        self.changed.is_empty()
    }
}

pub struct RoundtripStore {
    path: PathBuf,
}

impl RoundtripStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join(FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn save(&self, record: &RoundtripRecord) -> anyhow::Result<()> {
        let _guard = WRITE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut file = self.read()?;
        file.results
            .retain(|kept| !(kept.provider_id == record.provider_id && kept.model == record.model));
        file.results.push(record.clone());
        for attempt in file
            .results
            .iter_mut()
            .flat_map(|record| &mut record.details.attempts)
        {
            if let Some(message) = &mut attempt.evidence.client_error {
                *message = sanitize_diagnostic(message);
            }
            if let Reason::LaunchFailed { message } = &mut attempt.reason {
                *message = sanitize_diagnostic(message);
            }
        }
        crate::settings::atomic_write(&self.path, &serde_json::to_vec_pretty(&file)?)
    }

    pub fn list(&self, provider_id: &str) -> anyhow::Result<Vec<RoundtripRecord>> {
        Ok(self
            .read()?
            .results
            .into_iter()
            .filter(|record| record.provider_id == provider_id)
            .collect())
    }

    pub fn lookup(
        &self,
        provider_id: &str,
        model: &str,
        current: &RoundtripFingerprint,
    ) -> anyhow::Result<Option<RoundtripLookup>> {
        Ok(self
            .list(provider_id)?
            .into_iter()
            .find(|record| record.model == model)
            .map(|record| RoundtripLookup {
                changed: record.fingerprint.changed_parts(current),
                record,
            }))
    }

    fn read(&self) -> anyhow::Result<StoreFile> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(StoreFile::default()),
            Err(error) => return Err(error).context("failed to read roundtrip store"),
        };
        let file: StoreFile = serde_json::from_slice(&bytes).map_err(|error| {
            anyhow::anyhow!(
                "invalid roundtrip store JSON ({:?} at line {}, column {})",
                error.classify(),
                error.line(),
                error.column()
            )
        })?;
        anyhow::ensure!(
            file.v == SCHEMA,
            "unsupported roundtrip store schema version {} (expected {SCHEMA})",
            file.v
        );
        Ok(file)
    }
}

#[derive(Serialize, Deserialize)]
struct StoreFile {
    v: u8,
    results: Vec<RoundtripRecord>,
}

impl Default for StoreFile {
    fn default() -> Self {
        Self {
            v: SCHEMA,
            results: Vec::new(),
        }
    }
}

pub(super) fn sanitize_diagnostic(message: &str) -> String {
    redact_message(message).chars().take(600).collect()
}

fn short_digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
