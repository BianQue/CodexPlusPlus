//! 「测试供应商」里的父子往返验证（见 `codex_plus_core::multi_agent_roundtrip`）：只给建议，不改设置。

use codex_plus_core::gateway::store::GatewayStore;
use codex_plus_core::multi_agent_roundtrip::{
    self as roundtrip, RoundtripEnv, RoundtripLookup, RoundtripProgress, RoundtripRecord,
    RoundtripRequest,
};
use serde::Serialize;
use tauri::Emitter;

use crate::commands::{CommandResult, failed, ok};

/// 进度事件：`run` 是这次验证的序号，界面只认自己发起的那次。
const PROGRESS_EVENT: &str = "multi-agent-roundtrip-progress";
const CANCELLED: &str = "验证已取消。";

/// 进行中的验证：(序号, 中止函数)。同一时间只跑一个，开始新的时中止上一个。
static TASK: std::sync::Mutex<Option<(u64, Box<dyn FnOnce() + Send>)>> = std::sync::Mutex::new(None);
static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn slot() -> std::sync::MutexGuard<'static, Option<(u64, Box<dyn FnOnce() + Send>)>> {
    TASK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressEvent {
    run: u64,
    #[serde(flatten)]
    progress: RoundtripProgress,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunPayload {
    run: u64,
    record: Option<RoundtripRecord>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultsPayload {
    results: Vec<RoundtripLookup>,
    cli_version: String,
}

/// 验证一家供应商的一个模型：原生 v2 → 改写 v2 → v1，第一个通过或证据不足就停，结论存进状态目录。
/// 进度走 `multi-agent-roundtrip-progress` 事件；可用 [`cancel_multi_agent_roundtrip`] 取消（结束 Codex CLI，不存结论）。
#[tauri::command]
pub async fn run_multi_agent_roundtrip(
    app: tauri::AppHandle,
    id: String,
    model: String,
    key_id: Option<String>,
) -> CommandResult<RunPayload> {
    let run = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let request = RoundtripRequest { provider_id: id, model, key_id };
    let handle = tauri::async_runtime::spawn(async move {
        let gateway = GatewayStore::default().load()?;
        let env = {
            let gateway = gateway.clone();
            let request = request.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let port = crate::commands::sync_resident_helper()
                    .ok_or_else(|| anyhow::anyhow!("往返验证需要管理器自己的本地服务，无法使用其他进程的网关"))?;
                RoundtripEnv::resolve(&gateway, &request, port)
            })
                .await??
        };
        roundtrip::run(&env, &gateway, &request, |progress| {
            let _ = app.emit(PROGRESS_EVENT, ProgressEvent { run, progress });
        })
        .await
    });
    let abort = handle.inner().abort_handle();
    if let Some((_, previous)) = slot().replace((run, Box::new(move || abort.abort()))) {
        previous();
    }
    let joined = handle.await;
    {
        let mut slot = slot();
        if slot.as_ref().is_some_and(|(current, _)| *current == run) {
            *slot = None;
        }
    }
    match joined {
        Ok(Ok(record)) => ok("验证完成。", RunPayload { run, record: Some(record) }),
        Ok(Err(error)) => failed(&format!("验证没能进行：{error:#}"), RunPayload { run, record: None }),
        Err(tauri::Error::JoinError(error)) if error.is_cancelled() => CommandResult {
            status: "cancelled".to_string(),
            message: CANCELLED.to_string(),
            payload: RunPayload { run, record: None },
        },
        Err(error) => failed(&format!("验证任务异常退出：{error}"), RunPayload { run, record: None }),
    }
}

/// 取消进行中的验证（关掉弹窗、点「取消」时调用）。没有进行中的验证时什么也不做。
#[tauri::command]
pub fn cancel_multi_agent_roundtrip() -> CommandResult<()> {
    let cancelled = slot().take().map(|(_, abort)| abort()).is_some();
    ok(if cancelled { CANCELLED } else { "没有进行中的验证。" }, ())
}

/// 某个供应商存过的验证结果，各自标出相对现在的端点、凭据和 Codex CLI 版本是否过期。
#[tauri::command]
pub async fn load_multi_agent_roundtrip_results(id: String) -> CommandResult<ResultsPayload> {
    let loaded = tauri::async_runtime::spawn_blocking(move || {
        let gateway = GatewayStore::default().load()?;
        // 找不到 CLI 时版本为空：存过的结论都会标成「CLI 版本变了」。
        let cli_version = roundtrip::resolve_cli()
            .and_then(|cli| roundtrip::cli_version(&cli).ok())
            .unwrap_or_default();
        let results = roundtrip::stored_results(
            &codex_plus_core::paths::default_app_state_dir(),
            &gateway,
            &id,
            &cli_version,
        )?;
        anyhow::Ok(ResultsPayload { results, cli_version })
    })
    .await;
    match loaded {
        Ok(Ok(payload)) => ok("", payload),
        Ok(Err(error)) => failed(
            &format!("读取验证结果失败：{error:#}"),
            ResultsPayload { results: Vec::new(), cli_version: String::new() },
        ),
        Err(error) => failed(
            &format!("读取验证结果失败：{error}"),
            ResultsPayload { results: Vec::new(), cli_version: String::new() },
        ),
    }
}
