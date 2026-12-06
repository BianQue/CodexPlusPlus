//! 父子往返验证在网关这一侧：探针请求头把一次请求钉到指定供应商 + 模型，
//! 并只对这次请求强制开关「子代理兼容」改写（见 [`crate::multi_agent_roundtrip`]）。
//!
//! 请求头只在经过网关 token 校验的 Codex HTTP `/responses` 请求上生效（WebSocket 上带了直接拒绝），
//! 不在透传白名单里，不会发给上游。钉住的请求不走 Agent 绑定的路由，不做子代理模型继承登记
//! （不读用户真实的 `~/.codex`，不写 `gateway-subagent-models.sqlite`），成败也不记进 Key 健康状态。

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use super::key_pool::{KeyLimits, KeyRef};
use super::route::{GatewayCandidate, RoutePlan};
use super::store::GatewaySettings;
use crate::tools::ToolId;

/// 探针请求头。Codex 的 `http_headers` 会带在父、子代理的每个请求上。
pub const PROBE_HEADER: &str = "x-codex-plus-probe";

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRoute {
    pub run: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub mode: ProbeMode,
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

    /// 只发给这一家这一个模型的路由计划：一个候选、不换候选，「子代理兼容」按模式强制开关。
    /// 冷却中的 Key 也照发（验证要看它现在能不能用）；成败都不记进 Key 健康状态（见 `pipeline`）。
    pub(crate) fn plan(
        &self,
        gateway: &GatewaySettings,
        agent: &ToolId,
    ) -> anyhow::Result<RoutePlan> {
        let provider = gateway
            .provider(&self.provider)
            .with_context(|| format!("往返验证的供应商不存在：{}", self.provider))?;
        let mut relay = provider.relay.clone();
        let key_id = super::probe::select_key(&mut relay, self.key.as_deref())?;
        relay.subagent_compat = self.mode.subagent_compat();
        Ok(RoutePlan {
            agent: agent.clone(),
            source_model: self.model.clone(),
            model: self.model.clone(),
            group_id: None,
            conversation: None,
            sticky_ttl: None,
            preferred: None,
            hold_on_switch: false,
            candidates: vec![GatewayCandidate {
                key: KeyRef {
                    relay_id: relay.id.clone(),
                    key_id,
                    fingerprint: 0,
                },
                relay,
                upstream_model: self.model.clone(),
                window: provider.window_for(&self.model),
                limits: KeyLimits::default(),
            }],
            cooling: None,
            waiting: Vec::new(),
            disable_on_auth_error: false,
            probe: Some(self.mode),
        })
    }
}
