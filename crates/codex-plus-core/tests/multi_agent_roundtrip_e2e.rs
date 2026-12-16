//! 父子往返验证端到端：真实 helper（网关）+ 模拟 Responses 上游。
//!
//! 1. 探针请求头：钉住供应商 + 模型、按模式强制开关「子代理兼容」、不发给上游、证据记 `probe`、
//!    不做子代理模型继承登记；
//! 2. 真实 Codex CLI 经网关跑完整验证：原生上游 → 原生通过；吞任务的中转、拒收 agent_message 的中转 → 改写后通过。
//!    本机找不到 Codex CLI 时跳过这部分并打印原因（可用 `CODEX_E2E_CODEX_BIN` 指定）。
//!
//! 常驻 helper 是进程级单例、状态目录靠进程级环境变量覆盖，所以全部放在一个测试里顺序执行。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use codex_plus_core::gateway::roundtrip::{PROBE_HEADER, ProbeMode, ProbeRoute, register_probe};
use codex_plus_core::gateway::store::{
    AgentBinding, GatewayProvider, GatewaySettings, GatewayStore,
};
use codex_plus_core::multi_agent_evidence::{EvidenceRange, EvidenceStore};
use codex_plus_core::multi_agent_roundtrip::{
    self as roundtrip, AttemptVerdict, Reason, RoundtripEnv, RoundtripProgress, RoundtripRequest,
    RoundtripStore, RoundtripVerdict,
};
use codex_plus_core::settings::RelayProtocol;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TOKEN: &str = "cpx-gw-roundtrip-e2e";
const CHALLENGE: &str = "K7Q2M9X4T8P3";

/// 模拟上游的脾气：能读 agent_message、回 200 却忽略它（吞任务）、见到它就 400（拒收）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Personality {
    Native,
    Swallow,
    Strict,
    /// 每个请求都回这个状态码。
    Status(u16),
}

struct Seen {
    head: String,
    body: Value,
}

/// 按请求内容扮演父代理和子代理的 Responses 上游（移植自原型的 mock-upstream.mjs）。
#[derive(Clone)]
struct Upstream {
    base: String,
    personality: Arc<Mutex<Personality>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Upstream {
    async fn start(personality: Personality) -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream = Self {
            base: format!("http://{}/v1", listener.local_addr().unwrap()),
            personality: Arc::new(Mutex::new(personality)),
            seen: Arc::default(),
        };
        let serving = upstream.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let serving = serving.clone();
                tokio::spawn(async move {
                    let Some((head, body)) = read_request(&mut stream).await else {
                        return;
                    };
                    let personality = *serving.personality.lock().unwrap();
                    let (status, content_type, text) = answer(&head, &body, personality);
                    serving.seen.lock().unwrap().push(Seen { head, body });
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        upstream
    }

    fn set(&self, personality: Personality) {
        *self.personality.lock().unwrap() = personality;
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<(String, Value)> {
    let mut buffer = Vec::new();
    let mut chunk = [0; 16384];
    let (header_end, length) = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..end]).to_string();
        let length = header(&head, "content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        break (end + 4, length);
    };
    while buffer.len() < header_end + length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let body =
        serde_json::from_slice(&buffer[header_end..header_end + length]).unwrap_or(Value::Null);
    Some((head, body))
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

fn is_child(head: &str) -> bool {
    let metadata: Value = header(head, "x-codex-turn-metadata")
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or(Value::Null);
    header(head, "x-openai-subagent").as_deref() == Some("collab_spawn")
        || header(head, "x-codex-parent-thread-id").is_some_and(|value| !value.is_empty())
        || metadata["subagent_kind"] == "thread_spawn"
}

/// 上游「模型」看得见的文字：`read_agent` 为 false 时看不见 agent_message（吞任务的中转）。
fn visible(items: &[Value], read_agent: bool) -> String {
    let mut out = Vec::new();
    for item in items {
        let parts = || item["content"].as_array().cloned().unwrap_or_default();
        match item["type"].as_str() {
            Some("message") => out.extend(
                parts()
                    .iter()
                    .filter_map(|part| part["text"].as_str().map(str::to_string)),
            ),
            Some("agent_message") if read_agent => out.extend(parts().iter().filter_map(|part| {
                part["text"]
                    .as_str()
                    .or_else(|| part["encrypted_content"].as_str())
                    .map(str::to_string)
            })),
            Some("function_call_output") => out.push(match &item["output"] {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            }),
            _ => {}
        }
    }
    out.join("\n")
}

/// `prefix` 后面紧跟的 12 位挑战串。
fn code_after(text: &str, prefix: &str) -> Option<String> {
    text.match_indices(prefix).find_map(|(index, _)| {
        let code: String = text[index + prefix.len()..].chars().take(12).collect();
        (code.len() == 12
            && code
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit()))
        .then_some(code)
    })
}

fn find_tool(tools: &Value, names: &[&str]) -> Option<(Option<String>, String)> {
    for tool in tools.as_array().into_iter().flatten() {
        if tool["type"] == "namespace" {
            for inner in tool["tools"].as_array().into_iter().flatten() {
                if let Some(name) = inner["name"].as_str().filter(|name| names.contains(name)) {
                    return Some((tool["name"].as_str().map(str::to_string), name.to_string()));
                }
            }
        }
        if let Some(name) = tool["name"].as_str().filter(|name| names.contains(name)) {
            return Some((None, name.to_string()));
        }
    }
    None
}

/// 请求里能用的工具：直接给的，或客户端 tool_search 找出来的。
fn surfaced(body: &Value, names: &[&str]) -> Option<(Option<String>, String)> {
    find_tool(&body["tools"], names).or_else(|| {
        body["input"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "tool_search_output")
            .find_map(|item| find_tool(&item["tools"], names))
    })
}

static SEQ: AtomicU64 = AtomicU64::new(0);

fn next_id() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

fn say(text: &str) -> Value {
    json!({ "type": "message", "role": "assistant", "id": format!("msg_{}", next_id()), "status": "completed",
        "content": [{ "type": "output_text", "text": text, "annotations": [] }] })
}

fn call((namespace, name): (Option<String>, String), arguments: Value) -> Value {
    let id = next_id();
    let mut item = json!({ "type": "function_call", "id": format!("fc_{id}"), "call_id": format!("call_{id}"),
        "name": name, "arguments": arguments.to_string(), "status": "completed" });
    if let Some(namespace) = namespace {
        item["namespace"] = Value::String(namespace);
    }
    item
}

fn sse(items: Vec<Value>) -> String {
    let id = format!("resp_{}", next_id());
    let mut events = vec![json!({ "type": "response.created", "response": { "id": id } })];
    for (index, item) in items.into_iter().enumerate() {
        events.push(
            json!({ "type": "response.output_item.added", "output_index": index, "item": item }),
        );
        events.push(
            json!({ "type": "response.output_item.done", "output_index": index, "item": item }),
        );
    }
    events.push(
        json!({ "type": "response.completed", "response": { "id": id,
        "usage": { "input_tokens": 10, "output_tokens": 5, "total_tokens": 15 } } }),
    );
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn answer(head: &str, body: &Value, personality: Personality) -> (u16, &'static str, String) {
    let input = body["input"].as_array().cloned().unwrap_or_default();
    if let Personality::Status(status) = personality {
        let error = json!({ "error": { "message": format!("mock {status}"), "type": "mock", "code": status.to_string() } });
        return (status, "application/json", error.to_string());
    }
    if personality == Personality::Strict
        && input.iter().any(|item| item["type"] == "agent_message")
    {
        let error = json!({ "error": { "message": "Invalid value: 'agent_message'. Supported values are: 'message', 'function_call', ...",
            "type": "invalid_request_error", "param": "input", "code": "invalid_value" } });
        return (400, "application/json", error.to_string());
    }
    let read_agent = personality != Personality::Swallow;
    let items = if is_child(head) {
        let reply = code_after(&visible(&input, read_agent), "TASK-SEEN ").map_or_else(
            || "NO-TASK-SEEN".to_string(),
            |code| format!("TASK-SEEN {code}"),
        );
        vec![say(&reply)]
    } else {
        parent_turn(body, &input, read_agent)
    };
    (200, "text/event-stream", sse(items))
}

fn parent_turn(body: &Value, input: &[Value], read_agent: bool) -> Vec<Value> {
    let Some(challenge) = code_after(&visible(input, true), "CHALLENGE=") else {
        return vec![say("no challenge in prompt")];
    };
    let is_call = |item: &Value, names: &[&str]| {
        item["type"] == "function_call"
            && item["name"]
                .as_str()
                .is_some_and(|name| names.contains(&name))
    };
    if let Some(spawned) = input
        .iter()
        .position(|item| is_call(item, &["spawn_agent"]))
    {
        if visible(&input[spawned + 1..], read_agent).contains(&format!("TASK-SEEN {challenge}")) {
            return vec![say(&format!("FINAL TASK-SEEN {challenge}"))];
        }
        let waits = input
            .iter()
            .filter(|item| is_call(item, &["wait_agent", "wait"]))
            .count();
        if waits < 2
            && let Some(tool) = surfaced(body, &["wait_agent", "wait"])
        {
            let arguments = if tool.0.as_deref() == Some("collaboration") {
                json!({ "timeout_ms": 2000 })
            } else {
                let output: Value = input
                    .iter()
                    .find(|item| item["type"] == "function_call_output")
                    .and_then(|item| item["output"].as_str())
                    .and_then(|text| serde_json::from_str(text).ok())
                    .unwrap_or(Value::Null);
                let id = output["agent_id"]
                    .as_str()
                    .or_else(|| output["id"].as_str())
                    .unwrap_or_default();
                json!({ "targets": [id], "timeout_ms": 2000 })
            };
            return vec![call(tool, arguments)];
        }
        return vec![say("FINAL NO-RECEIPT")];
    }
    if let Some(tool) = surfaced(body, &["spawn_agent"]) {
        let message =
            format!("Reply with exactly this line and nothing else: TASK-SEEN {challenge}");
        let v2 = tool
            .0
            .as_deref()
            .is_some_and(|namespace| namespace == "collaboration" || namespace.contains("v2"));
        let arguments = if v2 {
            json!({ "task_name": "probe", "message": message, "fork_turns": "none" })
        } else {
            json!({ "message": message, "fork_context": false })
        };
        return vec![call(tool, arguments)];
    }
    let searched = input.iter().any(|item| item["type"] == "tool_search_call");
    let can_search = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|tool| tool["type"] == "tool_search");
    if !searched && can_search {
        let id = next_id();
        return vec![
            json!({ "type": "tool_search_call", "id": format!("tsc_{id}"), "call_id": format!("ts_{id}"),
            "execution": "client", "status": "completed", "arguments": { "query": "spawn agent subagent", "limit": 8 } }),
        ];
    }
    vec![say("FINAL NO-SPAWN-TOOL")]
}

fn provider(id: &str, base_url: &str, model: &str, subagent_compat: bool) -> GatewayProvider {
    let mut relay = codex_plus_core::provider_import::pool_relay_profile(
        id,
        base_url,
        &format!("sk-{id}"),
        RelayProtocol::Responses,
        model,
        model,
        &[],
    )
    .unwrap();
    relay.id = id.to_string();
    relay.subagent_compat = subagent_compat;
    let mut provider: GatewayProvider =
        serde_json::from_value(json!({ "relay": relay.clone(), "enabled": true })).unwrap();
    // Key 原文不随 JSON 序列化，补回去。
    provider.relay.api_key = relay.api_key;
    provider
}

fn agent_message_body() -> Value {
    json!({
        "model": "whatever-the-client-says",
        "stream": true,
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] },
            { "type": "agent_message", "author": "/root", "recipient": "/root/probe", "content": [{ "type": "input_text",
              "text": format!("Message Type: NEW_TASK\nTask name: /root/probe\nSender: /root\nPayload:\nReply with exactly this line and nothing else: TASK-SEEN {CHALLENGE}") }] }
        ]
    })
}

async fn post_responses(port: u16, headers: &[(&str, String)], body: &Value) -> (u16, String) {
    let mut request = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/gw/codex/v1/responses"))
        .bearer_auth(TOKEN)
        .json(body);
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

fn probe(provider: &str, mode: ProbeMode) -> ProbeRoute {
    ProbeRoute {
        run: format!("rt-{}", uuid::Uuid::new_v4().simple()),
        provider: provider.to_string(),
        model: "m-target".to_string(),
        key: None,
        mode,
    }
}

async fn post_probe(port: u16, route: &ProbeRoute, headers: &[(&str, String)]) -> (u16, String) {
    let mut headers = headers.to_vec();
    headers.push((PROBE_HEADER, route.header_value()));
    post_responses(port, &headers, &agent_message_body()).await
}

fn input_types(body: &Value) -> Vec<String> {
    body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            format!(
                "{}{}",
                item["type"].as_str().unwrap_or(""),
                item["role"]
                    .as_str()
                    .map(|role| format!(":{role}"))
                    .unwrap_or_default()
            )
        })
        .collect()
}

fn evidence(
    state_dir: &Path,
    provider: &str,
) -> Vec<codex_plus_core::multi_agent_evidence::MultiAgentEvidence> {
    EvidenceStore::new(state_dir)
        .rows(
            EvidenceRange {
                start_ms: 0,
                end_ms: u64::MAX,
            },
            provider,
        )
        .unwrap()
}

/// 等后台线程把证据追加完。
async fn evidence_settles() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

async fn unregistered_probe_is_rejected_without_upstream(port: u16, target: &Upstream, decoy: &Upstream) {
    let route = probe("target-on", ProbeMode::Native);
    let verify = |status| assert_eq!((status, target.take().len(), decoy.take().len()), (400, 0, 0));
    verify(post_probe(port, &route, &[]).await.0);
    let expired = register_probe(&route, Duration::ZERO).unwrap();
    verify(post_probe(port, &route, &[]).await.0);
    drop(expired);
    let mut changed = route.clone();
    changed.mode = ProbeMode::Rewrite;
    let registration = register_probe(&route, Duration::from_secs(5)).unwrap();
    verify(post_probe(port, &changed, &[]).await.0);
    drop(registration);
    verify(post_probe(port, &route, &[]).await.0);

    for provider in ["disabled", "claude-only"] {
        let route = probe(provider, ProbeMode::Native);
        let _registration = register_probe(&route, Duration::from_secs(5)).unwrap();
        verify(post_probe(port, &route, &[]).await.0);
    }
    let mut route = probe("target-on", ProbeMode::Native);
    route.model = "not-listed".into();
    let _registration = register_probe(&route, Duration::from_secs(5)).unwrap();
    verify(post_probe(port, &route, &[]).await.0);
}

async fn probe_header_routes_requests(
    port: u16,
    state_dir: &Path,
    target: &Upstream,
    decoy: &Upstream,
) {
    let log_ids = || {
        codex_plus_core::request_log::read_request_logs(100)
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>()
    };
    let before_control = log_ids();
    // 对照：不带探针头，按 Codex 的绑定发给 decoy。
    let (status, text) = post_responses(port, &[], &agent_message_body()).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(decoy.take().len(), 1, "不带探针头时走绑定的默认模型");
    assert!(target.take().is_empty());

    // 客户端读完响应时，网关可能还没有写完对照请求的日志。
    let live_log_ids = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ids = log_ids();
            if ids != before_control {
                break ids;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("对照请求应在发送探针前写入请求日志");
    assert_eq!(live_log_ids.len(), before_control.len() + 1);
    let live_activity = codex_plus_core::gateway::activity::snapshot();
    // 原生：钉到 target-on。它的设置里开着「子代理兼容」，探针按原生模式强制关掉，agent_message 原样透传。
    let native = probe("target-on", ProbeMode::Native);
    let _native_registration = register_probe(&native, Duration::from_secs(15)).unwrap();
    let (status, text) = post_probe(port, &native, &[]).await;
    assert_eq!(status, 200, "{text}");
    let seen = target.take();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body["model"], "m-target", "上游收到的是钉住的模型");
    assert_eq!(
        input_types(&seen[0].body),
        ["message:user", "agent_message"]
    );
    assert!(
        header(&seen[0].head, PROBE_HEADER).is_none(),
        "探针头不发给上游：{}",
        seen[0].head
    );
    assert!(decoy.take().is_empty(), "钉住的请求不走绑定");

    // 改写：钉到 target-off。它的设置里关着「子代理兼容」，探针按改写模式强制打开。
    let rewrite = probe("target-off", ProbeMode::Rewrite);
    let _rewrite_registration = register_probe(&rewrite, Duration::from_secs(15)).unwrap();
    let (status, text) = post_probe(port, &rewrite, &[]).await;
    assert_eq!(status, 200, "{text}");
    let seen = target.take();
    assert_eq!(seen.len(), 1);
    assert_eq!(input_types(&seen[0].body), ["message:user", "message:user"]);
    assert!(
        visible(seen[0].body["input"].as_array().unwrap(), false)
            .contains(&format!("TASK-SEEN {CHALLENGE}"))
    );
    assert!(header(&seen[0].head, PROBE_HEADER).is_none());

    // 子代理请求同样钉住，也不做子代理模型继承登记（不读 CODEX_HOME 的会话库、不写登记库）：
    // 不是探针时这个身份找不到父回合，网关会拒绝，见下面的对照。
    let child_identity = [
        ("thread-id", "child-thread".to_string()),
        ("x-openai-subagent", "collab_spawn".to_string()),
        ("x-codex-parent-thread-id", "parent-thread".to_string()),
        ("x-codex-turn-metadata", json!({ "thread_id": "child-thread", "turn_id": "t2", "parent_thread_id": "parent-thread",
            "parent_turn_id": "t1", "subagent_kind": "thread_spawn" }).to_string()),
    ];
    let (status, text) = post_probe(port, &native, &child_identity).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(target.take().len(), 1);
    let registry = state_dir.join("gateway-subagent-models.sqlite");
    assert!(
        !registry.exists() && !registry.with_extension("unreliable").exists(),
        "探针不写子代理模型登记"
    );
    assert_eq!(codex_plus_core::gateway::activity::snapshot(), live_activity);
    assert_eq!(log_ids(), live_log_ids);
    let (status, _) = post_responses(port, &child_identity, &agent_message_body()).await;
    assert_ne!(
        status, 200,
        "对照：同样的子代理身份不带探针头时，网关按继承规则处理并拒绝"
    );
    assert!(decoy.take().is_empty());

    // 无效的探针头直接拒绝，不落到正常路由。
    let (status, text) = post_responses(
        port,
        &[(PROBE_HEADER, "{\"run\":\"bad id\"}".to_string())],
        &agent_message_body(),
    )
    .await;
    assert_eq!(status, 400, "{text}");
    assert!(target.take().is_empty() && decoy.take().is_empty());

    evidence_settles().await;
    let on = evidence(state_dir, "target-on");
    assert_eq!(on.len(), 2, "{on:?}");
    assert!(on.iter().all(|row| row.probe
        && row.probe_run.as_deref() == Some(native.run.as_str())
        && !row.subagent_compat
        && row.multi_agent_version.as_deref() == Some("v2")));
    assert_eq!(
        on.iter().map(|row| row.is_subagent).collect::<Vec<_>>(),
        [false, true]
    );
    let off = evidence(state_dir, "target-off");
    assert_eq!(off.len(), 1);
    assert!(off[0].probe && off[0].subagent_compat);
    assert_eq!(off[0].probe_run.as_deref(), Some(rewrite.run.as_str()));
    assert!(
        evidence(state_dir, "decoy").iter().all(|row| !row.probe && row.probe_run.is_none()),
        "真实流量不标 probe"
    );
}

/// 探针打出来的 429 / 5xx 只算这次验证的证据：不让用户真实流量里的这个 Key 冷却、不计入供应商熔断。
async fn probe_failures_leave_live_key_health_alone(port: u16, target: &Upstream) {
    use codex_plus_core::gateway::key_pool;
    let touched = || {
        let snapshot = key_pool::snapshot(std::time::Instant::now());
        let keys: Vec<_> = snapshot
            .keys
            .into_iter()
            .filter(|key| key.relay_id == "target-on")
            .collect();
        let providers: Vec<_> = snapshot
            .providers
            .into_iter()
            .filter(|provider| provider.relay_id == "target-on")
            .collect();
        format!("{keys:?} {providers:?}")
    };
    let before = touched();
    for status in [500, 500, 500, 429] {
        target.set(Personality::Status(status));
        let route = probe("target-on", ProbeMode::Native);
        let _registration = register_probe(&route, Duration::from_secs(15)).unwrap();
        let (got, text) = post_probe(port, &route, &[]).await;
        assert_eq!(got, status, "{text}");
    }
    assert!(!target.take().is_empty());
    assert!(
        !key_pool::breaker_open("target-on", std::time::Instant::now()),
        "探针的 5xx 不计入熔断"
    );
    assert_eq!(touched(), before, "探针不改 Key 健康状态");
    target.set(Personality::Native);
}

/// 照 Codex++ 生成的网关目录放一份，验证器从 config.toml 的指针找到它。
fn write_gateway_catalog(codex_home: &Path) {
    let mut entry: Value = serde_json::from_str(include_str!(
        "fixtures/multi-agent-roundtrip/catalog-entry.json"
    ))
    .unwrap();
    entry["slug"] = json!("target-on/m-target");
    entry["codex_plus_group"] = json!("target-on");
    let catalog = codex_home
        .join("model-catalogs")
        .join("codex-plus-gateway.json");
    std::fs::create_dir_all(catalog.parent().unwrap()).unwrap();
    std::fs::write(&catalog, json!({ "models": [entry] }).to_string()).unwrap();
    let pointer = toml::Value::String(catalog.to_string_lossy().into_owned());
    std::fs::write(
        codex_home.join("config.toml"),
        format!("model_catalog_json = {pointer}\n"),
    )
    .unwrap();
}

async fn real_cli_roundtrips(
    port: u16,
    state_dir: &Path,
    codex_home: &Path,
    gateway: &GatewaySettings,
    target: &Upstream,
    decoy: &Upstream,
) {
    let Some(cli) = std::env::var_os("CODEX_E2E_CODEX_BIN")
        .map(PathBuf::from)
        .or_else(roundtrip::resolve_cli)
    else {
        eprintln!(
            "跳过真实 Codex CLI 部分：本机找不到 Codex CLI（可用 CODEX_E2E_CODEX_BIN 指定 codex 可执行文件）"
        );
        return;
    };
    let cli_version = roundtrip::cli_version(&cli).unwrap();
    eprintln!("真实 Codex CLI：{} ({cli_version})", cli.display());
    write_gateway_catalog(codex_home);
    let template = roundtrip::catalog_template(codex_home, "target-on", "m-target").unwrap();
    assert_eq!(
        template["slug"], "target-on/m-target",
        "先找「供应商/模型」那一条"
    );
    let env = RoundtripEnv {
        codex_cli: cli,
        cli_version: cli_version.clone(),
        gateway_root: format!("http://127.0.0.1:{port}/gw/codex"),
        gateway_token: TOKEN.to_string(),
        catalog_template: template,
        state_dir: state_dir.to_path_buf(),
        soft_timeout: roundtrip::SOFT_TIMEOUT,
        hard_timeout: roundtrip::HARD_TIMEOUT,
    };
    let request = RoundtripRequest {
        provider_id: "target-on".into(),
        model: "m-target".into(),
        key_id: None,
    };
    use AttemptVerdict::{NativeFail, Pass};
    use ProbeMode::{Native, Rewrite};
    let scenarios = [
        (
            Personality::Native,
            RoundtripVerdict::PassNative,
            vec![(Native, Pass, Reason::RoundTrip)],
        ),
        (
            Personality::Swallow,
            RoundtripVerdict::PassRewrite,
            vec![
                (Native, NativeFail, Reason::ChildMissedTask),
                (Rewrite, Pass, Reason::RoundTrip),
            ],
        ),
        (
            Personality::Strict,
            RoundtripVerdict::PassRewrite,
            vec![
                (Native, NativeFail, Reason::AgentMessageRejected),
                (Rewrite, Pass, Reason::RoundTrip),
            ],
        ),
    ];
    for (personality, verdict, attempts) in scenarios {
        target.set(personality);
        let mut events = Vec::new();
        let record = roundtrip::run(&env, gateway, &request, |event| events.push(event))
            .await
            .unwrap();
        let got: Vec<_> = record
            .details
            .attempts
            .iter()
            .map(|attempt| (attempt.mode, attempt.verdict, attempt.reason.clone()))
            .collect();
        assert_eq!(
            (record.verdict, got),
            (verdict, attempts.clone()),
            "{personality:?}: {record:#?}"
        );
        assert_eq!(record.mode, verdict.mode());
        let started: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                RoundtripProgress::Started { mode } => Some(*mode),
                _ => None,
            })
            .collect();
        let finished = events
            .iter()
            .filter(|event| matches!(event, RoundtripProgress::Finished { .. }))
            .count();
        assert_eq!(
            started,
            attempts
                .iter()
                .map(|(mode, _, _)| *mode)
                .collect::<Vec<_>>(),
            "{personality:?}"
        );
        assert_eq!(finished, attempts.len());
        assert!(
            target.take().len() >= 3,
            "父、子代理的请求都发给了钉住的上游"
        );
        assert!(decoy.take().is_empty(), "{personality:?}: 探针流量不走绑定");
        let stored = RoundtripStore::new(state_dir)
            .lookup("target-on", "m-target", &record.fingerprint)
            .unwrap()
            .expect("结论存档");
        assert!(stored.is_fresh());
        assert_eq!(stored.record, record);
    }
    let stored = roundtrip::stored_results(state_dir, gateway, "target-on", &cli_version).unwrap();
    assert_eq!(stored.len(), 1);
    assert!(stored[0].is_fresh(), "{stored:?}");
    let upgraded = roundtrip::stored_results(state_dir, gateway, "target-on", "999.0.0").unwrap();
    assert_eq!(
        upgraded[0].changed,
        [roundtrip::FingerprintPart::CliVersion]
    );
}

async fn verified_rewrite_applies_to_live_codex_responses(
    port: u16,
    state_dir: &Path,
    gateway: &GatewaySettings,
    decoy: &Upstream,
) {
    let cli = state_dir.join("fixture-codex.exe");
    std::fs::write(&cli, b"fixture").unwrap();
    std::fs::write(state_dir.join("codex-package.json"), r#"{"version":"0.174.0"}"#).unwrap();
    let previous_cli = std::env::var_os("CODEX_CLI_PATH");
    unsafe { std::env::set_var("CODEX_CLI_PATH", &cli) };
    let mut opted_in = gateway.clone();
    opted_in.auto_subagent_compat = true;
    GatewayStore::default().save(&opted_in).unwrap();

    let store = GatewayStore::default();
    let effective = store.load().unwrap();
    assert!(effective.auto_subagent_compat);
    let model = "decoy-model";
    let version = "0.174.0";
    let verdict = RoundtripVerdict::PassRewrite;
    let results = RoundtripStore::new(state_dir);
    let record = roundtrip::RoundtripRecord {
        provider_id: "decoy".into(),
        model: model.into(),
        fingerprint: roundtrip::current_fingerprint(&effective, "decoy", None, version).unwrap(),
        verdict,
        mode: verdict.mode(),
        ts_ms: std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64,
        details: Default::default(),
    };
    results.save(&record).unwrap();
    let auto_status = |gateway: &GatewaySettings, version: &str| {
        roundtrip::stored_results(state_dir, gateway, "decoy", version).unwrap()[0].auto_compat_applied
    };
    let sent = |rewrite: bool| async move {
        let (status, text) = post_responses(port, &[], &agent_message_body()).await;
        assert_eq!(status, 200, "{text}");
        let seen = decoy.take();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].body["model"], model);
        assert_eq!(input_types(&seen[0].body), ["message:user", if rewrite { "message:user" } else { "agent_message" }]);
    };
    assert!(auto_status(&effective, version));
    sent(true).await;
    evidence_settles().await;
    use codex_plus_core::multi_agent_evidence::SubagentCompatSource::{Auto, Manual};
    assert!(evidence(state_dir, "decoy").iter().any(|row| {
        row.model == model && row.subagent_compat && row.subagent_compat_source == Some(Auto)
            && row.actions.rewritten_to_user == 1 && !row.probe
    }));

    for verdict in [RoundtripVerdict::PassNative, RoundtripVerdict::PassV1, RoundtripVerdict::Unknown] {
        results.save(&roundtrip::RoundtripRecord { verdict, mode: verdict.mode(), ..record.clone() }).unwrap();
        assert!(!auto_status(&effective, version));
        sent(false).await;
    }
    for part in [roundtrip::FingerprintPart::Endpoint, roundtrip::FingerprintPart::Credential, roundtrip::FingerprintPart::CliVersion] {
        let mut stale = record.clone();
        match part {
            roundtrip::FingerprintPart::Endpoint => stale.fingerprint.endpoint.push_str("old"),
            roundtrip::FingerprintPart::Credential => stale.fingerprint.key_digest.push_str("old"),
            roundtrip::FingerprintPart::CliVersion => stale.fingerprint.cli_version = "0.173.0".into(),
        }
        results.save(&stale).unwrap();
        assert!(!auto_status(&effective, version));
        sent(false).await;
    }
    results.save(&record).unwrap();
    sent(true).await;
    // 绕过 save 的进程内失效，模拟另一个进程把存档换掉。
    let mut external: Value = serde_json::from_slice(&std::fs::read(results.path()).unwrap()).unwrap();
    external["results"][0]["verdict"] = json!("unknown");
    external["results"][0]["mode"] = Value::Null;
    std::fs::write(results.path(), external.to_string()).unwrap();
    sent(false).await;
    results.save(&record).unwrap();
    sent(true).await;

    let mut native = probe("decoy", ProbeMode::Native);
    native.model = model.into();
    let _registration = register_probe(&native, Duration::from_secs(10)).unwrap();
    assert_eq!(post_probe(port, &native, &[]).await.0, 200);
    assert_eq!(input_types(&decoy.take()[0].body), ["message:user", "agent_message"]);

    let mut manual = effective.clone();
    manual.providers.iter_mut().find(|provider| provider.relay.id == "decoy").unwrap().relay.subagent_compat = true;
    store.save(&manual).unwrap();
    assert!(!auto_status(&manual, version));
    sent(true).await;
    evidence_settles().await;
    assert!(evidence(state_dir, "decoy").iter().any(|row| row.subagent_compat_source == Some(Manual)));
    assert!(evidence(state_dir, "decoy").iter().any(|row| {
        row.probe_run.as_deref() == Some(native.run.as_str()) && row.subagent_compat_source.is_none()
    }));
    store.save(gateway).unwrap();
    assert!(!auto_status(gateway, version));
    sent(false).await;

    unsafe {
        if let Some(value) = previous_cli {
            std::env::set_var("CODEX_CLI_PATH", value);
        } else {
            std::env::remove_var("CODEX_CLI_PATH");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn roundtrip_probe_end_to_end() {
    let state = tempfile::tempdir().unwrap();
    let state_dir = state.path().to_path_buf();
    let codex_home = state_dir.join("codex-home");
    std::fs::create_dir_all(&codex_home).unwrap();
    unsafe {
        std::env::set_var(codex_plus_core::paths::STATE_DIR_ENV, &state_dir);
        std::env::set_var("CODEX_HOME", &codex_home);
        std::env::set_var("CODEX_SQLITE_HOME", &codex_home);
    }
    let target = Upstream::start(Personality::Native).await;
    let decoy = Upstream::start(Personality::Native).await;
    let mut gateway = GatewaySettings {
        providers: vec![
            provider("decoy", &decoy.base, "decoy-model", false),
            provider("target-on", &target.base, "m-target", true),
            provider("target-off", &target.base, "m-target", false),
            GatewayProvider { enabled: false, ..provider("disabled", &target.base, "m-target", false) },
            provider("claude-only", &target.base, "m-target", false),
        ],
        auto_models: false,
        ..GatewaySettings::default()
    };
    gateway.bindings.insert(
        "codex".into(),
        AgentBinding {
            enabled: true,
            model: "decoy-model".into(),
            token: TOKEN.into(),
            pool_exclude: vec!["claude-only".into()],
            ..AgentBinding::default()
        },
    );
    GatewayStore::default().save(&gateway).unwrap();
    let port = {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    codex_plus_core::resident_helper::ensure_resident_helper(port).unwrap();

    unregistered_probe_is_rejected_without_upstream(port, &target, &decoy).await;
    probe_header_routes_requests(port, &state_dir, &target, &decoy).await;
    probe_failures_leave_live_key_health_alone(port, &target).await;
    verified_rewrite_applies_to_live_codex_responses(port, &state_dir, &gateway, &decoy).await;
    real_cli_roundtrips(port, &state_dir, &codex_home, &gateway, &target, &decoy).await;

    codex_plus_core::resident_helper::stop_resident_helper();
}

/// 测试不许碰用户的真实目录：main 之前进家目录沙箱（见 `codex_plus_core::test_sandbox`）。
#[ctor::ctor]
fn enter_test_sandbox() {
    codex_plus_core::test_sandbox::enter();
}
