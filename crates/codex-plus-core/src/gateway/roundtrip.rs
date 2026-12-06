//! 父子往返验证在网关这一侧：探针请求头把一次请求钉到指定供应商 + 模型，
//! 并只对这次请求强制开关「子代理兼容」改写（见 [`crate::multi_agent_roundtrip`]）。
//!
//! 请求头只在经过网关 token 校验的 Codex HTTP `/responses` 请求上生效（WebSocket 上带了直接拒绝），
//! 不在透传白名单里，不会发给上游。钉住的请求不走 Agent 绑定的路由，不做子代理模型继承登记
//! （不读用户真实的 `~/.codex`，不写 `gateway-subagent-models.sqlite`），成败也不记进 Key 健康状态。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};

use super::key_pool::{self, WaitReason};
use super::route::{self, GatewayCandidate, RoutePlan, WaitingCandidate};
use super::store::GatewaySettings;
use crate::tools::ToolId;

/// 探针请求头。Codex 的 `http_headers` 会带在父、子代理的每个请求上。
pub const PROBE_HEADER: &str = "x-codex-plus-probe";

// 管理器和它的常驻 helper 同进程；同一次 CLI 启动的父、子请求共用一个短期登记。
static RUNS: LazyLock<Mutex<HashMap<String, (ProbeRoute, Instant)>>> =
    LazyLock::new(Mutex::default);

#[must_use]
pub struct ProbeRegistration(String);

impl Drop for ProbeRegistration {
    fn drop(&mut self) {
        RUNS.lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.0);
    }
}

/// 本机代码在启动 CLI 前登记；没有 HTTP 注册接口。
#[doc(hidden)]
pub fn register_probe(route: &ProbeRoute, ttl: Duration) -> anyhow::Result<ProbeRegistration> {
    let mut runs = RUNS.lock().unwrap_or_else(|error| error.into_inner());
    ensure!(!runs.contains_key(&route.run), "往返验证 run 已登记");
    let expires = Instant::now() + ttl.min(Duration::from_secs(130));
    runs.insert(route.run.clone(), (route.clone(), expires));
    Ok(ProbeRegistration(route.run.clone()))
}

/// 被验证的三种模式，按验证顺序排列。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeMode {
    /// Multi-Agent v2，agent_message 原样透传。
    Native,
    /// Multi-Agent v2，网关把明文 agent_message 改写成 user 消息（subagent_compat）。
    Rewrite,
    /// Multi-Agent v1。
    V1,
}

impl ProbeMode {
    pub fn subagent_compat(self) -> bool {
        self == Self::Rewrite
    }

    pub fn multi_agent_version(self) -> &'static str {
        match self {
            Self::Native | Self::Rewrite => "v2",
            Self::V1 => "v1",
        }
    }

    /// 这个模式确定失败时接着验证哪个。
    pub fn next(self) -> Option<Self> {
        match self {
            Self::Native => Some(Self::Rewrite),
            Self::Rewrite => Some(Self::V1),
            Self::V1 => None,
        }
    }
}

/// 探针请求头的内容：这次请求发给哪家的哪个模型、用哪个 Key、按哪种模式改写。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRoute {
    pub run: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub mode: ProbeMode,
}

impl std::fmt::Debug for ProbeRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeRoute")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl ProbeRoute {
    pub fn header_value(&self) -> String {
        serde_json::to_string(self).expect("探针路由只含字符串和枚举")
    }

    pub fn parse(value: &str) -> anyhow::Result<Self> {
        let route: Self =
            serde_json::from_str(value.trim()).context("往返验证请求头不是有效的 JSON")?;
        let run_ok = (1..=64).contains(&route.run.len())
            && route
                .run
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        if !run_ok {
            bail!("往返验证请求头的 run 无效");
        }
        for (name, value) in [
            ("provider", Some(route.provider.as_str())),
            ("model", Some(route.model.as_str())),
            ("key", route.key.as_deref()),
        ] {
            if value.is_some_and(|value| {
                value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control)
            }) {
                bail!("往返验证请求头的 {name} 无效");
            }
        }
        Ok(route)
    }

    /// 从原始请求头里取探针路由：没带时为 None，带了但无效时报错（不退回正常路由，免得探针流量落到用户的路由和设置上）。
    pub(crate) fn from_headers(raw_headers: &str) -> anyhow::Result<Option<Self>> {
        crate::launcher::header_value_from_headers(raw_headers, PROBE_HEADER)
            .map(|value| Self::parse(&value))
            .transpose()
    }

    pub(super) fn authorize(&self) -> anyhow::Result<()> {
        let runs = RUNS.lock().unwrap_or_else(|error| error.into_inner());
        ensure!(
            runs.get(&self.run)
                .is_some_and(|(route, expires)| route == self && Instant::now() < *expires),
            "往返验证请求未登记、已过期或路由不符"
        );
        Ok(())
    }

    pub(crate) fn plan(
        &self,
        gateway: &GatewaySettings,
        agent: &ToolId,
    ) -> anyhow::Result<RoutePlan> {
        ensure!(
            *agent == ToolId::Codex,
            "只有 Codex 的请求能带往返验证请求头"
        );
        let binding = gateway
            .active_binding(agent)
            .context("Codex 本地服务尚未开启")?;
        let provider = gateway
            .provider(&self.provider)
            .filter(|provider| route::belongs_to_binding_pool(provider, binding))
            .context("往返验证的供应商不在 Codex 的可用池中")?;
        let model = route::relay_models(&provider.relay)
            .into_iter()
            .find(|model| model.eq_ignore_ascii_case(&self.model))
            .context("往返验证的供应商未声明这个模型")?;
        let mut selected = provider.relay.clone();
        let id = super::probe::select_key(&mut selected, self.key.as_deref())?;
        // 单 Key 的界面 id 可为 default 或命名 id，限速一定要用网关实际的 primary id。
        let actual_id = key_pool::expand_keys(&provider.relay)
            .into_iter()
            .find(|candidate| {
                candidate.key.key_id == id
                    || (candidate.key.key_id == key_pool::PRIMARY_KEY_ID
                        && candidate.relay.api_key.trim() == selected.api_key.trim())
                    || (id.is_empty() && candidate.relay.account_id == selected.account_id)
            })
            .context("往返验证找不到对应的网关凭据")?
            .key
            .key_id;
        let order = key_pool::order_credentials(
            &provider.relay,
            &model,
            &provider.credentials,
            gateway.key_policy.mode,
            None,
            Instant::now(),
            false,
        );
        let (mut key, cooling) = if let Some(key) = order
            .available
            .into_iter()
            .find(|key| key.key.key_id == actual_id)
        {
            (key, None)
        } else if let Some(waiting) = order
            .waiting
            .into_iter()
            .find(|key| key.candidate.key.key_id == actual_id)
        {
            (
                waiting.candidate,
                (waiting.reason == WaitReason::Cooling).then_some(waiting.remaining),
            )
        } else {
            bail!("往返验证的网关凭据不可用");
        };
        key.relay.subagent_compat = self.mode.subagent_compat();
        let candidate = GatewayCandidate {
            relay: key.relay,
            key: key.key,
            upstream_model: model.clone(),
            window: provider.window_for(&model),
            limits: provider.key_limits(),
        };
        let (candidates, waiting) = match cooling {
            Some(remaining) => (
                Vec::new(),
                vec![WaitingCandidate {
                    candidate,
                    remaining,
                }],
            ),
            None => (vec![candidate], Vec::new()),
        };
        Ok(RoutePlan {
            agent: agent.clone(),
            source_model: self.model.clone(),
            model,
            group_id: None,
            conversation: None,
            sticky_ttl: None,
            preferred: None,
            hold_on_switch: false,
            candidates,
            cooling,
            waiting,
            disable_on_auth_error: false,
            probe: Some(self.clone()),
            auto_subagent_compat: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::store::{AgentBinding, GatewayProvider};
    use crate::settings::{RelayMode, RelayProfile};

    fn fixture() -> (GatewaySettings, ProbeRoute) {
        let mut gateway = GatewaySettings::default();
        gateway.bindings.insert(
            "codex".into(),
            AgentBinding {
                enabled: true,
                model: "m".into(),
                ..Default::default()
            },
        );
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: "roundtrip-limits".into(),
                model: "m".into(),
                api_key: "sk-test".into(),
                relay_mode: RelayMode::PureApi,
                ..Default::default()
            },
            "test",
        ));
        let probe = ProbeRoute {
            run: "rt-test".into(),
            provider: "roundtrip-limits".into(),
            model: "m".into(),
            key: Some("default".into()),
            mode: ProbeMode::Native,
        };
        (gateway, probe)
    }

    #[test]
    fn probe_candidates_require_codex_pool_membership_and_a_declared_model() {
        let (mut gateway, mut probe) = fixture();
        assert!(probe.plan(&gateway, &ToolId::Codex).is_ok());
        gateway.providers[0].enabled = false;
        assert!(
            probe.plan(&gateway, &ToolId::Codex).is_err(),
            "已关闭的供应商"
        );
        gateway.providers[0].enabled = true;
        let binding = gateway.bindings.get_mut("codex").unwrap();
        binding.pool_exclude.push(probe.provider.clone());
        assert!(
            probe.plan(&gateway, &ToolId::Codex).is_err(),
            "Codex 池外供应商"
        );
        gateway
            .bindings
            .get_mut("codex")
            .unwrap()
            .pool_exclude
            .clear();
        probe.model = "missing".into();
        assert!(
            probe.plan(&gateway, &ToolId::Codex).is_err(),
            "未声明的模型"
        );
    }

    #[test]
    fn probe_uses_existing_live_concurrency_and_rpm_slots() {
        use crate::gateway::key_pool::try_acquire;
        use std::time::{Duration, Instant};
        let (mut gateway, probe) = fixture();
        gateway.providers[0].key_rpm = Some(2);
        gateway.providers[0].key_concurrency = Some(1);
        let live =
            crate::gateway::route::resolve_plan(&gateway, &ToolId::Codex, "m", None).unwrap();
        let pinned = probe.plan(&gateway, &ToolId::Codex).unwrap();
        let live = &live.candidates[0];
        let pinned = &pinned.candidates[0];
        let now = Instant::now();
        let slot = try_acquire(&live.key, live.limits, now).unwrap();
        assert!(
            try_acquire(&pinned.key, pinned.limits, now).is_none(),
            "共用并发名额"
        );
        drop(slot);
        drop(try_acquire(&pinned.key, pinned.limits, now).expect("并发释放后有名额"));
        assert!(
            try_acquire(&live.key, live.limits, now).is_none(),
            "共用 RPM 名额"
        );
        assert!(try_acquire(&pinned.key, pinned.limits, now + Duration::from_secs(61)).is_some());
    }
}
