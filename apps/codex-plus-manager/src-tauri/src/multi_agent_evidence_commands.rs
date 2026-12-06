use std::path::Path;

use codex_plus_core::multi_agent_evidence::{EvidenceRange, EvidenceStore, EvidenceSummary};

use crate::commands::{CommandResult, failed, ok};

#[tauri::command]
pub async fn preview_multi_agent_evidence(
    range: EvidenceRange,
    provider_id: Option<String>,
) -> CommandResult<EvidenceSummary> {
    run_evidence_io(move |store| store.preview(range, provider_id.as_deref())).await
}

#[tauri::command]
pub async fn export_multi_agent_evidence(
    range: EvidenceRange,
    provider_id: Option<String>,
    path: String,
) -> CommandResult<EvidenceSummary> {
    run_evidence_io(move |store| store.export(range, provider_id.as_deref(), Path::new(&path)))
        .await
}

async fn run_evidence_io(
    operation: impl FnOnce(EvidenceStore) -> std::io::Result<EvidenceSummary> + Send + 'static,
) -> CommandResult<EvidenceSummary> {
    match tauri::async_runtime::spawn_blocking(move || {
        operation(EvidenceStore::new(
            &codex_plus_core::paths::default_app_state_dir(),
        ))
    })
    .await
    {
        Ok(Ok(summary)) => ok("", summary),
        Ok(Err(error)) => {
            let message = match error.kind() {
                std::io::ErrorKind::AlreadyExists => "导出文件已存在，请选择新的文件名",
                std::io::ErrorKind::PermissionDenied => {
                    "无法访问目标，请选择应用状态目录以外的可写位置"
                }
                std::io::ErrorKind::InvalidInput => "证据时间范围或导出路径无效",
                _ => "无法读取或导出 Multi-Agent 证据",
            };
            failed(message, EvidenceSummary::default())
        }
        Err(_) => failed(
            "无法读取或导出 Multi-Agent 证据",
            EvidenceSummary::default(),
        ),
    }
}
