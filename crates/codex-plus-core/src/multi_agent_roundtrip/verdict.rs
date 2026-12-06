//! 一次往返的观察 → 结论。规则是一张有序表，自上而下第一条命中即结论。

use serde::{Deserialize, Serialize};

use crate::gateway::roundtrip::ProbeMode;

/// 一次 `codex exec` 结束后从外部看到的全部证据（不含正文，只留判定要用的事实）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Observation {
    /// 本次随机挑战串：只有真的收到任务的子代理才能回显它。
    pub challenge: String,
    /// 到了硬超时被杀掉。
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    /// `thread_spawn_edges` 里父线程真实派生出的子线程数；失败的 spawn 工具调用不算。
    pub spawn_edges: usize,
    /// 父线程发出的每次 spawn 调用的参数（含失败的）。
    pub spawn_calls: Vec<SpawnCall>,
    pub children: Vec<ChildRun>,
    /// spawn 之后父线程的输入里出现了挑战串：子代理结果送回了父代理。
    pub returned_to_parent: bool,
    /// `-o` 文件里父代理的最终回答。
    pub final_message: Option<String>,
    /// `--json` 输出里的 `error` / `turn.failed`。
    pub client_errors: Vec<String>,
    /// 网关侧这次探针的每个上游请求（多 Agent 证据日志里 `probe: true` 的行）。
    pub gateway: Vec<GatewayHit>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SpawnCall {
    pub fork_turns: Option<String>,
    pub fork_context: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChildRun {
    /// 子线程的会话记录里有带挑战串的任务（agent_message 或改写后的 user 消息）。
    pub task_received: bool,
    /// 子线程的上下文里有父代理的探针提示（`CHALLENGE=…` 只出现在父代理的提示里）：继承了父代理历史。
    pub inherited_prompt: bool,
    /// 子线程 `task_complete` 的 `last_agent_message`；没跑完时为 None。
    pub last_agent_message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewayHit {
    pub status: Option<u16>,
    /// 请求里 agent_message 的个数（改写前）。
    pub agent_items: usize,
    pub subagent: bool,
}

/// 一种模式的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptVerdict {
    Pass,
    NativeFail,
    Unknown,
}

/// 结论的依据。界面按 `code` 显示说明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Reason {
    /// 子代理回显了挑战串，结果回到父代理，父代理最终回答里也有。
    RoundTrip,
    /// 带 agent_message 的请求被上游 400，同时有一个 200 的对照请求。
    AgentMessageRejected,
    UpstreamHttp {
        status: u16,
    },
    /// 子代理继承了父代理的上下文，回显证明不了任务送达。
    InheritedHistory,
    /// 子代理跑完了但没回显挑战串：任务被上游吞了。
    ChildMissedTask,
    Timeout,
    /// 超时前子代理结果已回到父代理，但没等到父代理的最终回答。
    TimeoutAfterReturn,
    /// 父代理没调用 spawn（模型没按要求做，或没有这个工具）。
    NoSpawn,
    /// 调用了 spawn，但一个子线程都没派生出来。
    SpawnFailed,
    /// 子代理还没跑完父代理就结束了。
    ParentDidNotWait,
    /// 子代理回显了挑战串，父代理的最终回答里却没有：回程丢了。
    ReturnLost,
    /// Codex CLI 没能启动。
    LaunchFailed {
        message: String,
    },
    Inconclusive,
}

/// 三种模式验证完的总结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundtripVerdict {
    PassNative,
    PassRewrite,
    PassV1,
    /// 三种模式都确定失败。
    NativeFail,
    Unknown,
}

impl RoundtripVerdict {
    /// 通过时是哪种模式。
    pub fn mode(self) -> Option<ProbeMode> {
        match self {
            Self::PassNative => Some(ProbeMode::Native),
            Self::PassRewrite => Some(ProbeMode::Rewrite),
            Self::PassV1 => Some(ProbeMode::V1),
            Self::NativeFail | Self::Unknown => None,
        }
    }

    fn passed(mode: ProbeMode) -> Self {
        match mode {
            ProbeMode::Native => Self::PassNative,
            ProbeMode::Rewrite => Self::PassRewrite,
            ProbeMode::V1 => Self::PassV1,
        }
    }
}

/// 验证进行到哪：接着跑哪种模式，或已经有结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Run(ProbeMode),
    Done(RoundtripVerdict),
}

/// 按已跑完的模式和各自结论决定下一步：原生 → 原生确定失败才试改写 → 改写确定失败才试 v1，
/// 第一个通过或证据不足就停。
pub fn next_step(attempts: &[(ProbeMode, AttemptVerdict)]) -> Step {
    let Some(&(mode, verdict)) = attempts.last() else {
        return Step::Run(ProbeMode::Native);
    };
    match verdict {
        AttemptVerdict::Pass => Step::Done(RoundtripVerdict::passed(mode)),
        AttemptVerdict::Unknown => Step::Done(RoundtripVerdict::Unknown),
        AttemptVerdict::NativeFail => mode
            .next()
            .map_or(Step::Done(RoundtripVerdict::NativeFail), Step::Run),
    }
}

/// 从观察里提炼出的、规则要用的事实。
struct Facts<'a> {
    observation: &'a Observation,
    inherited: bool,
    child_echo: bool,
    parent_echo: bool,
    all_children_done: bool,
    no_child_done: bool,
    http_status: Option<u16>,
    agent_rejected: bool,
}

impl<'a> Facts<'a> {
    fn of(observation: &'a Observation) -> Self {
        let challenge = observation.challenge.as_str();
        let echoes = |text: &str| !challenge.is_empty() && text.contains(challenge);
        let children = &observation.children;
        let client_status = observation
            .client_errors
            .iter()
            .find_map(|error| http_status_in(error));
        let gateway_status = observation
            .gateway
            .iter()
            .filter_map(|hit| hit.status)
            .find(|status| !(200..300).contains(status));
        let gateway_rejected = observation
            .gateway
            .iter()
            .any(|hit| hit.status == Some(400) && hit.agent_items > 0);
        let client_rejected = client_status == Some(400)
            && observation
                .client_errors
                .iter()
                .any(|error| error.contains("agent_message"));
        // 对照请求：父代理不带 agent_message 的请求成功了。网关记录看不到时，派生出了子线程也说明它成功了。
        let control = observation.spawn_edges > 0
            || observation.gateway.iter().any(|hit| {
                hit.status
                    .is_some_and(|status| (200..300).contains(&status))
                    && hit.agent_items == 0
                    && !hit.subagent
            });
        Self {
            observation,
            inherited: observation.spawn_calls.iter().any(|call| {
                call.fork_turns
                    .as_deref()
                    .is_some_and(|turns| turns != "none")
                    || call.fork_context == Some(true)
            }) || children.iter().any(|child| child.inherited_prompt),
            child_echo: children
                .iter()
                .any(|child| child.last_agent_message.as_deref().is_some_and(echoes)),
            parent_echo: observation.final_message.as_deref().is_some_and(echoes),
            all_children_done: !children.is_empty()
                && children
                    .iter()
                    .all(|child| child.last_agent_message.is_some()),
            no_child_done: !children.is_empty()
                && children
                    .iter()
                    .all(|child| child.last_agent_message.is_none()),
            http_status: gateway_status.or(client_status),
            agent_rejected: (gateway_rejected || client_rejected) && control,
        }
    }
}

type Rule = fn(&Facts) -> Option<(AttemptVerdict, Reason)>;

/// 判定表，自上而下第一条命中即结论。最后一条兜底。
const RULES: [Rule; 11] = [
    |f| {
        f.inherited
            .then_some((AttemptVerdict::Unknown, Reason::InheritedHistory))
    },
    |f| {
        (f.observation.spawn_edges > 0
            && f.child_echo
            && f.observation.returned_to_parent
            && f.parent_echo)
            .then_some((AttemptVerdict::Pass, Reason::RoundTrip))
    },
    |f| {
        f.agent_rejected
            .then_some((AttemptVerdict::NativeFail, Reason::AgentMessageRejected))
    },
    |f| {
        f.http_status
            .map(|status| (AttemptVerdict::Unknown, Reason::UpstreamHttp { status }))
    },
    |f| {
        (f.observation.spawn_edges > 0 && f.all_children_done && !f.child_echo)
            .then_some((AttemptVerdict::NativeFail, Reason::ChildMissedTask))
    },
    |f| {
        f.observation.timed_out.then(|| {
            let returned = f.child_echo && f.observation.returned_to_parent;
            (
                AttemptVerdict::Unknown,
                if returned {
                    Reason::TimeoutAfterReturn
                } else {
                    Reason::Timeout
                },
            )
        })
    },
    |f| {
        (f.observation.spawn_calls.is_empty() && f.observation.spawn_edges == 0)
            .then_some((AttemptVerdict::Unknown, Reason::NoSpawn))
    },
    |f| (f.observation.spawn_edges == 0).then_some((AttemptVerdict::Unknown, Reason::SpawnFailed)),
    |f| {
        f.no_child_done
            .then_some((AttemptVerdict::Unknown, Reason::ParentDidNotWait))
    },
    |f| {
        (f.child_echo && !f.parent_echo && f.observation.client_errors.is_empty())
            .then_some((AttemptVerdict::NativeFail, Reason::ReturnLost))
    },
    |_| Some((AttemptVerdict::Unknown, Reason::Inconclusive)),
];

pub fn classify(observation: &Observation) -> (AttemptVerdict, Reason) {
    let facts = Facts::of(observation);
    RULES
        .iter()
        .find_map(|rule| rule(&facts))
        .expect("判定表最后一条总会命中")
}

/// 报错文字里的 HTTP 状态码：前后不挨着字母数字的三位数（请求 ID、版本号里的数字不算）。
fn http_status_in(text: &str) -> Option<u16> {
    let bytes = text.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        if !bytes[start].is_ascii_digit() {
            start += 1;
            continue;
        }
        let end = bytes[start..]
            .iter()
            .position(|byte| !byte.is_ascii_digit())
            .map_or(bytes.len(), |offset| start + offset);
        let bounded = |index: Option<usize>| {
            index
                .and_then(|i| bytes.get(i))
                .is_none_or(|byte| !byte.is_ascii_alphanumeric())
        };
        if end - start == 3 && bounded(start.checked_sub(1)) && bounded(Some(end)) {
            let status: u16 = text[start..end].parse().ok()?;
            if matches!(status, 400 | 401 | 403 | 404 | 408 | 409 | 429 | 500..=599) {
                return Some(status);
            }
        }
        start = end;
    }
    None
}
