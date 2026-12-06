//! 父子往返验证：在隔离的 CODEX_HOME 里用真实 Codex CLI 经本地网关跑一次「派生子代理 → 子代理回显
//! 挑战串 → 结果回到父代理」，按供应商 + 模型判断 Multi-Agent v2 原生透传、v2 兼容改写、v1 哪个能用。
//!
//! 只给建议、不改任何设置；结论存进状态目录（[`store`]），供以后按结果自动启用改写。
//!
//! - [`verdict`]：观察 → 结论的有序规则表，和模式顺序；
//! - [`store`]：结果存档与失效；
//! - `launch`：隔离目录、探针配置和 `codex exec`；`observe`：从目录外读证据。

pub(crate) mod auto_compat;
mod launch;
mod observe;
pub mod store;
pub mod verdict;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gateway::roundtrip::{ProbeRoute, register_probe};
use crate::gateway::store::GatewaySettings;
use crate::multi_agent_evidence::{EvidenceRange, EvidenceStore};
use crate::tools::ToolId;
pub use launch::{catalog_template, cli_version, resolve_cli};

pub use crate::gateway::roundtrip::ProbeMode;
pub use store::{
    FingerprintPart, RoundtripDetails, RoundtripFingerprint, RoundtripLookup, RoundtripRecord,
    RoundtripStore,
};
pub use verdict::{
    AttemptVerdict, ChildRun, GatewayHit, Observation, Reason, RoundtripVerdict, SpawnCall, Step,
    classify, next_step,
};

/// 一种模式跑完的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttemptOutcome {
    pub mode: ProbeMode,
    pub verdict: AttemptVerdict,
    pub reason: Reason,
    pub elapsed_ms: u64,
    pub evidence: AttemptEvidence,
}

/// 给界面和存档看的证据摘要（不含正文）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AttemptEvidence {
    pub spawn_edges: usize,
    pub spawn_calls: usize,
    pub children_completed: usize,
    pub child_echoed: bool,
    pub returned_to_parent: bool,
    pub parent_echoed: bool,
    pub gateway_statuses: Vec<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_error: Option<String>,
}

impl AttemptEvidence {
    fn of(observation: &Observation) -> Self {
        let challenge = observation.challenge.as_str();
        let echoes = |text: &str| !challenge.is_empty() && text.contains(challenge);
        Self {
            spawn_edges: observation.spawn_edges,
            spawn_calls: observation.spawn_calls.len(),
            children_completed: observation
                .children
                .iter()
                .filter(|child| child.last_agent_message.is_some())
                .count(),
            child_echoed: observation
                .children
                .iter()
                .any(|child| child.last_agent_message.as_deref().is_some_and(echoes)),
            returned_to_parent: observation.returned_to_parent,
            parent_echoed: observation.final_message.as_deref().is_some_and(echoes),
            gateway_statuses: observation
                .gateway
                .iter()
                .filter_map(|hit| hit.status)
                .collect(),
            client_error: observation
                .client_errors
                .first()
                .map(|message| store::sanitize_diagnostic(message)),
        }
    }
}

/// 验证哪家的哪个模型、用哪个 Key（为空时用当前选中的那个）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoundtripRequest {
    pub provider_id: String,
    pub model: String,
    #[serde(default)]
    pub key_id: Option<String>,
}

/// 跑验证要用的本机环境。正式运行由 [`RoundtripEnv::resolve`] 取，测试可以自己拼。
#[derive(Debug, Clone)]
pub struct RoundtripEnv {
    pub codex_cli: PathBuf,
    pub cli_version: String,
    /// 网关里 Codex 的根地址（不含 `/v1`），如 `http://127.0.0.1:57321/gw/codex`。
    pub gateway_root: String,
    pub gateway_token: String,
    /// Codex++ 生成的网关模型目录里的一条，作探针目录的模板。
    pub catalog_template: Value,
    /// 多 Agent 证据日志和结果存档所在的状态目录。
    pub state_dir: PathBuf,
    pub soft_timeout: Duration,
    pub hard_timeout: Duration,
}

/// 超过这么久界面显示「仍在运行」。
pub const SOFT_TIMEOUT: Duration = Duration::from_secs(60);
/// 超过这么久结束这次 `codex exec`，算超时。
pub const HARD_TIMEOUT: Duration = Duration::from_secs(120);

impl RoundtripEnv {
    /// 本机正在用的环境：Codex 的本地服务绑定（地址、token）、Codex CLI、网关模型目录、状态目录。
    pub fn resolve(
        gateway: &GatewaySettings,
        request: &RoundtripRequest,
        port: u16,
    ) -> anyhow::Result<Self> {
        let binding = gateway
            .active_binding(&ToolId::Codex)
            .context("往返验证经 Codex 的本地服务发请求：请先为 Codex 开启本地服务模式")?;
        let codex_cli =
            resolve_cli().context("找不到可用的 Codex CLI（Codex 桌面版内置的或单独安装的）")?;
        Ok(Self {
            cli_version: cli_version(&codex_cli)?,
            codex_cli,
            gateway_root: crate::gateway::apply::gateway_base_url(port, &ToolId::Codex),
            gateway_token: binding.token.clone(),
            catalog_template: catalog_template(
                &crate::relay_config::default_codex_home_dir(),
                &request.provider_id,
                &request.model,
            )?,
            state_dir: crate::paths::default_app_state_dir(),
            soft_timeout: SOFT_TIMEOUT,
            hard_timeout: HARD_TIMEOUT,
        })
    }
}

/// 验证进度，界面按 `phase` 显示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum RoundtripProgress {
    Started {
        mode: ProbeMode,
    },
    /// 过了软超时还没结束。
    Slow {
        mode: ProbeMode,
        #[serde(rename = "elapsedMs")]
        elapsed_ms: u64,
    },
    Finished {
        attempt: AttemptOutcome,
    },
}

/// 按顺序验证三种模式，第一个通过或证据不足就停；结论存进状态目录并返回。只给建议，不改设置。
pub async fn run(
    env: &RoundtripEnv,
    gateway: &GatewaySettings,
    request: &RoundtripRequest,
    mut progress: impl FnMut(RoundtripProgress),
) -> anyhow::Result<RoundtripRecord> {
    launch::sweep_stale_probe_dirs();
    let fingerprint = current_fingerprint(
        gateway,
        &request.provider_id,
        request.key_id.as_deref(),
        &env.cli_version,
    )?;
    let key_id = fingerprint.key_id.clone();
    let mut attempts: Vec<AttemptOutcome> = Vec::new();
    let verdict = loop {
        let done: Vec<_> = attempts
            .iter()
            .map(|attempt| (attempt.mode, attempt.verdict))
            .collect();
        let mode = match next_step(&done) {
            Step::Done(verdict) => break verdict,
            Step::Run(mode) => mode,
        };
        progress(RoundtripProgress::Started { mode });
        let route = ProbeRoute {
            run: launch::new_run_id(),
            provider: request.provider_id.clone(),
            model: request.model.clone(),
            key: Some(key_id.clone()).filter(|id| !id.is_empty()),
            mode,
        };
        let attempt = attempt(env, &route, |elapsed| {
            progress(RoundtripProgress::Slow {
                mode,
                elapsed_ms: elapsed.as_millis() as u64,
            });
        })
        .await;
        progress(RoundtripProgress::Finished {
            attempt: attempt.clone(),
        });
        attempts.push(attempt);
    };
    let record = RoundtripRecord {
        provider_id: request.provider_id.clone(),
        model: request.model.clone(),
        fingerprint,
        verdict,
        mode: verdict.mode(),
        ts_ms: crate::launcher::current_time_ms(),
        details: RoundtripDetails { attempts },
    };
    RoundtripStore::new(&env.state_dir).save(&record)?;
    Ok(record)
}

async fn attempt(
    env: &RoundtripEnv,
    route: &ProbeRoute,
    on_slow: impl FnMut(Duration),
) -> AttemptOutcome {
    let started = Instant::now();
    let started_ms = crate::launcher::current_time_ms();
    let challenge = launch::new_challenge();
    let launched = async {
        let dir = launch::ProbeDir::create(&route.run)?;
        let registration = register_probe(route, env.hard_timeout)?;
        launch::write_home(&dir, &env.gateway_root, route, &env.catalog_template)?;
        let exited = launch::run_codex(
            &env.codex_cli,
            &dir,
            &launch::prompt(&challenge, route.mode),
            &env.gateway_token,
            &launch::Timeouts {
                soft: env.soft_timeout,
                hard: env.hard_timeout,
            },
            on_slow,
        )
        .await?;
        drop(registration);
        // 网关的证据在后台线程追加：等一下再读。
        tokio::time::sleep(Duration::from_millis(400)).await;
        let mut observation =
            observe::read(&dir.home(), &dir.last_message(), &challenge, &exited.stdout);
        observation.timed_out = exited.timed_out;
        observation.exit_code = exited.exit_code;
        observation.gateway = gateway_hits(env, route, started_ms);
        anyhow::Ok(observation)
    };
    let (verdict, reason, evidence) = match launched.await {
        Ok(observation) => {
            let (verdict, reason) = classify(&observation);
            (verdict, reason, AttemptEvidence::of(&observation))
        }
        Err(error) => (
            AttemptVerdict::Unknown,
            Reason::LaunchFailed {
                message: store::sanitize_diagnostic(&format!("{error:#}")),
            },
            AttemptEvidence::default(),
        ),
    };
    AttemptOutcome {
        mode: route.mode,
        verdict,
        reason,
        elapsed_ms: started.elapsed().as_millis() as u64,
        evidence,
    }
}

/// 只认这次探针的证据，不把时间窗里同模型的其他验证算进来。
fn gateway_hits(env: &RoundtripEnv, route: &ProbeRoute, started_ms: u64) -> Vec<GatewayHit> {
    let range = EvidenceRange {
        start_ms: started_ms.saturating_sub(500),
        end_ms: crate::launcher::current_time_ms() + 1_000,
    };
    EvidenceStore::new(&env.state_dir)
        .rows(range, &route.provider)
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.probe && row.probe_run.as_deref() == Some(route.run.as_str()))
        .map(|row| GatewayHit {
            status: row.status,
            agent_items: row.items.total(),
            subagent: row.is_subagent,
        })
        .collect()
}

/// 某个供应商存过的验证结果，各自对照现在的端点、凭据和 CLI 版本标出是否过期。
pub fn stored_results(
    state_dir: &Path,
    gateway: &GatewaySettings,
    provider_id: &str,
    cli_version: &str,
) -> anyhow::Result<Vec<RoundtripLookup>> {
    let records = RoundtripStore::new(state_dir).list(provider_id)?;
    Ok(records
        .into_iter()
        .map(|record| {
            // 当时用的 Key 不在了、供应商删了：按全都变了算，结论一律过期。
            let stored_key = Some(record.fingerprint.key_id.as_str()).filter(|id| !id.is_empty());
            let selected = selected_relay(gateway, provider_id, stored_key);
            let current = selected.as_ref().map(|(relay, key_id)| {
                RoundtripFingerprint::for_relay(relay, key_id, cli_version)
            }).unwrap_or_else(|_| RoundtripFingerprint {
                cli_version: cli_version.to_string(),
                ..Default::default()
            });
            let changed = record.fingerprint.changed_parts(&current);
            let auto_compat_applied = gateway.auto_subagent_compat
                && !cli_version.is_empty()
                && changed.is_empty()
                && record.verdict == RoundtripVerdict::PassRewrite
                && gateway.active_binding(&ToolId::Codex).is_some_and(|binding| {
                    crate::gateway::route::binding_pool_relays(gateway, binding)
                        .iter().any(|relay| relay.id == provider_id)
                })
                && selected.is_ok_and(|(relay, key_id)| {
                    auto_compat::eligible(&relay)
                        && auto_compat::key_enabled(gateway, &relay, &key_id, &record.model)
                        && crate::gateway::route::relay_models(&relay).contains(&record.model)
                        && crate::protocol_proxy::auto_review_model_rewrite(&relay, &record.model).is_none()
                });
            RoundtripLookup { changed, auto_compat_applied, record }
        })
        .collect())
}

/// 现在验证这家（用这个 Key，为空时用当前选中的）会得到的结果身份。验证和查存档共用，两边才对得上。
pub fn current_fingerprint(
    gateway: &GatewaySettings,
    provider_id: &str,
    key_id: Option<&str>,
    cli_version: &str,
) -> anyhow::Result<RoundtripFingerprint> {
    let (relay, key_id) = selected_relay(gateway, provider_id, key_id)?;
    Ok(RoundtripFingerprint::for_relay(&relay, &key_id, cli_version))
}

fn selected_relay(
    gateway: &GatewaySettings,
    provider_id: &str,
    key_id: Option<&str>,
) -> anyhow::Result<(crate::settings::RelayProfile, String)> {
    let provider = gateway
        .provider(provider_id)
        .with_context(|| format!("供应商不存在：{provider_id}"))?;
    let mut relay = provider.relay.clone();
    let key_id = crate::gateway::probe::select_key(&mut relay, key_id)?;
    Ok((relay, key_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_hits_ignore_previous_runs_in_the_same_time_window() {
        let state = tempfile::tempdir().unwrap();
        let env = RoundtripEnv {
            codex_cli: PathBuf::new(),
            cli_version: String::new(),
            gateway_root: String::new(),
            gateway_token: String::new(),
            catalog_template: Value::Null,
            state_dir: state.path().to_owned(),
            soft_timeout: SOFT_TIMEOUT,
            hard_timeout: HARD_TIMEOUT,
        };
        let now = crate::launcher::current_time_ms();
        let mut lines = Vec::new();
        for (run, status) in [
            (Some("rt-previous"), 429),
            (None, 500),
            (Some("rt-current"), 200),
        ] {
            let mut row = serde_json::json!({
                "v": 1, "tsMs": now, "appVersion": "2.9.7", "requestId": "request",
                "attempt": 1, "agent": "codex", "wire": "responses", "providerId": "provider",
                "model": "model", "isSubagent": false, "subagentCompat": false,
                "items": {"plaintext": 0, "opaque": 0, "topEncrypted": 0},
                "actions": {"passedThrough": 0, "rewrittenToUser": 0, "placeholders": 0, "dropped": 0},
                "status": status, "probe": true,
            });
            if let Some(run) = run {
                row["probeRun"] = run.into();
            }
            lines.push(format!(
                "{row}
"
            ));
        }
        std::fs::write(
            state.path().join("multi-agent-evidence.jsonl"),
            lines.concat(),
        )
        .unwrap();
        let route = ProbeRoute {
            run: "rt-current".into(),
            provider: "provider".into(),
            model: "model".into(),
            key: None,
            mode: ProbeMode::Native,
        };
        let statuses: Vec<_> = gateway_hits(&env, &route, now)
            .into_iter()
            .filter_map(|hit| hit.status)
            .collect();
        assert_eq!(statuses, [200]);
    }
}
