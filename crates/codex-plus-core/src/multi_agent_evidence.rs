//! Multi-Agent 日用试验的本地元数据。正文只在计数时借用，不进入记录。

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use uuid::Uuid;

use crate::gateway::key_pool::FailureClass;
use crate::protocol_proxy::agent_message_has_confirmed_plaintext_shape;

const LOG_FILE: &str = "multi-agent-evidence.jsonl";
const LOCK_FILE: &str = "multi-agent-evidence.lock";
const TRIM_MARKER: &str = "multi-agent-evidence.trimmed";
const MAX_BYTES: u64 = 20 * 1024 * 1024;
const RETAIN_BYTES: usize = 10 * 1024 * 1024;
const SCHEMA: u8 = 1;
const NEWLINE: u8 = b'\n';

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EvidenceWire {
    Responses,
    Chat,
    Anthropic,
    Gemini,
    Xai,
    Other,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentItemCounts {
    pub plaintext: usize,
    pub opaque: usize,
    pub top_encrypted: usize,
}

impl AgentItemCounts {
    pub fn from_responses_body(body: &Value) -> Self {
        let mut counts = Self::default();
        let Some(items) = body.get("input").and_then(Value::as_array) else {
            return counts;
        };
        for item in items {
            if item.get("type").and_then(Value::as_str) != Some("agent_message") {
                continue;
            }
            if item.get("encrypted_content").is_some() {
                counts.top_encrypted += 1;
            } else if item
                .get("content")
                .is_some_and(agent_message_has_confirmed_plaintext_shape)
            {
                counts.plaintext += 1;
            } else {
                counts.opaque += 1;
            }
        }
        counts
    }

    pub fn total(self) -> usize {
        self.plaintext
            .saturating_add(self.opaque)
            .saturating_add(self.top_encrypted)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentItemActions {
    pub rewritten_to_user: usize,
    pub placeholders: usize,
    pub passed_through: usize,
    pub dropped: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubagentCompatSource {
    Manual,
    Auto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiAgentEvidence {
    pub v: u8,
    pub ts_ms: u64,
    pub app_version: String,
    pub request_id: String,
    pub attempt: usize,
    pub agent: String,
    pub wire: EvidenceWire,
    pub provider_id: String,
    pub model: String,
    pub is_subagent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_agent_version: Option<String>,
    pub subagent_compat: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_compat_source: Option<SubagentCompatSource>,
    pub items: AgentItemCounts,
    pub actions: AgentItemActions,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_end: Option<String>,
    /// 父子往返验证的探针流量（不是用户的真实使用）。旧记录没有这一项，按 false 读。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub probe: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_run: Option<String>,
}

impl MultiAgentEvidence {
    pub fn append(&self) -> io::Result<()> {
        EvidenceStore::new(&crate::paths::default_app_state_dir()).append(self)
    }

    fn is_eligible(&self) -> bool {
        // 探针的每个请求都记：往返验证要用父代理不带 agent_message 的请求当对照。
        self.probe
            || self.items.total() != 0
            || self.is_subagent
            || self.failure_class.as_deref()
                == Some(FailureClass::AgentRecoveryOwnerConflict.label())
    }
    fn sanitize(&mut self) {
        if !matches!(self.agent.as_str(), "codex" | "claude" | "grok")
            && crate::gateway::agents::spec(&self.agent).is_none()
        {
            self.agent = "other".into();
        }
        if !self
            .app_version
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_digit)
            || !is_identifier(&self.app_version)
        {
            self.app_version = crate::version::VERSION.into();
        }
        for id in [&mut self.provider_id, &mut self.model, &mut self.request_id] {
            if !is_identifier(id) {
                *id = "[redacted]".into();
            }
        }
        self.parent_thread_id = self.parent_thread_id.take().filter(|id| is_identifier(id));
        self.probe_run = self.probe_run.take().filter(|id| self.probe && is_identifier(id));
        self.multi_agent_version = self
            .multi_agent_version
            .take()
            .filter(|version| matches!(version.as_str(), "disabled" | "v1" | "v2"));
        self.failure_class = self.failure_class.take().filter(|class| {
            matches!(
                class.as_str(),
                "rate_limited"
                    | "quota_exhausted"
                    | "auth_invalid"
                    | "server_error"
                    | "failover"
                    | "client_error"
            ) || class == FailureClass::AgentRecoveryOwnerConflict.label()
        });
        self.stream_end = self.stream_end.take().filter(|end| {
            matches!(
                end.as_str(),
                "completed" | "failed" | "incomplete" | "eof" | "error" | "cancelled"
            )
        });
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceRange {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceSummary {
    pub record_count: usize,
    pub first_ts_ms: Option<u64>,
    pub last_ts_ms: Option<u64>,
    pub earliest_available_ts_ms: Option<u64>,
    pub truncated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportHeader<'a> {
    schema: u8,
    exported_at_ms: u64,
    app_version: &'a str,
    range: EvidenceRange,
    truncated: bool,
}

pub struct EvidenceStore {
    state_dir: PathBuf,
}

impl EvidenceStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
        }
    }

    fn lock(&self) -> io::Result<File> {
        fs::create_dir_all(&self.state_dir)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        let file = open_private(options, &self.state_dir.join(LOCK_FILE))?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(file)
    }

    pub fn append(&self, evidence: &MultiAgentEvidence) -> io::Result<()> {
        if evidence.v != SCHEMA || !evidence.is_eligible() {
            return Ok(());
        }
        let mut evidence = evidence.clone();
        evidence.sanitize();
        let mut line = Vec::new();
        write_jsonl(&mut line, &evidence)?;

        let _lock = self.lock()?;
        let path = self.state_dir.join(LOG_FILE);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        let mut file = open_private(options, &path)?;
        let end = complete_tail(&mut file)?;
        if end + line.len() as u64 <= MAX_BYTES {
            return file.write_all(&line);
        }

        let retain = RETAIN_BYTES - line.len();
        let offset = end - retain as u64;
        file.seek(SeekFrom::Start(offset - 1))?;
        let mut tail = Vec::with_capacity(retain + 1);
        (&mut file)
            .take((retain + 1) as u64)
            .read_to_end(&mut tail)?;
        let keep_at = tail
            .iter()
            .position(|&byte| byte == NEWLINE)
            .map_or(tail.len(), |i| i + 1);
        let trim_at = offset - 1 + keep_at as u64;
        file.seek(SeekFrom::Start(0))?;
        let mut marker = self.trimmed_through()?;
        for line in BufReader::new((&mut file).take(trim_at)).split(NEWLINE) {
            if let Some(row) = parse_row(&line?) {
                marker = marker.max(Some(row.ts_ms));
            }
        }
        drop(file);
        // 先落标记再替换日志。中断最多过度报告裁剪，不会把不完整范围误报为完整。
        if let Some(ts) = marker {
            replace_private(&self.state_dir.join(TRIM_MARKER), |file| {
                write!(file, "{ts}")
            })?;
        }
        replace_private(&path, |file| {
            file.write_all(&tail[keep_at..])?;
            file.write_all(&line)
        })
    }

    fn trimmed_through(&self) -> io::Result<Option<u64>> {
        let file = match open_read(&self.state_dir.join(TRIM_MARKER)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = String::new();
        file.take(21).read_to_string(&mut bytes)?;
        bytes
            .parse()
            .map(Some)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "裁剪标记无效"))
    }

    pub fn preview(
        &self,
        range: EvidenceRange,
        provider_id: Option<&str>,
    ) -> io::Result<EvidenceSummary> {
        self.snapshot(range, provider_id, false, |_| {})
    }

    /// 时段内某个供应商的记录（原样，不打码）：往返验证读自己的探针记录用。
    pub fn rows(&self, range: EvidenceRange, provider_id: &str) -> io::Result<Vec<MultiAgentEvidence>> {
        let mut rows = Vec::new();
        self.snapshot(range, Some(provider_id), true, |row| rows.push(row))?;
        Ok(rows)
    }

    pub fn export(
        &self,
        range: EvidenceRange,
        provider_id: Option<&str>,
        path: &Path,
    ) -> io::Result<EvidenceSummary> {
        let mut rows = Vec::new();
        let summary = self.snapshot(range, provider_id, false, |row| rows.push(row))?;
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "缺少导出文件名"))?;
        if !path.is_absolute() || (cfg!(windows) && name.to_string_lossy().contains(":")) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "导出路径无效"));
        }
        let parent = fs::canonicalize(path.parent().expect("absolute file path has a parent"))?;
        let state = fs::canonicalize(&self.state_dir)?;
        if inside_state_dir(&parent, &state) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "不能导出到应用状态目录",
            ));
        }
        let destination = parent.join(name);
        let salt = Uuid::new_v4().into_bytes();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = private_options(options).open(&destination)?;
        let result = (|| {
            let mut writer = io::BufWriter::new(&mut file);
            write_jsonl(
                &mut writer,
                &ExportHeader {
                    schema: SCHEMA,
                    exported_at_ms: crate::launcher::current_time_ms(),
                    app_version: crate::version::VERSION,
                    range,
                    truncated: summary.truncated,
                },
            )?;
            for mut row in rows {
                row.sanitize();
                for (domain, id) in [
                    ("provider", &mut row.provider_id),
                    ("model", &mut row.model),
                    ("request", &mut row.request_id),
                ] {
                    *id = pseudonym(&salt, domain, id);
                }
                row.parent_thread_id = row
                    .parent_thread_id
                    .map(|id| pseudonym(&salt, "thread", &id));
                write_jsonl(&mut writer, &row)?;
            }
            writer.flush()?;
            drop(writer);
            file.sync_all()
        })();
        drop(file);
        if result.is_err() {
            let _ = fs::remove_file(&destination);
        }
        result?;
        Ok(summary)
    }

    fn snapshot(
        &self,
        range: EvidenceRange,
        provider_id: Option<&str>,
        include_probes: bool,
        mut visit: impl FnMut(MultiAgentEvidence),
    ) -> io::Result<EvidenceSummary> {
        if range.start_ms > range.end_ms {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "起止时间范围无效",
            ));
        }
        let _lock = self.lock()?;
        let mut summary = EvidenceSummary {
            truncated: self
                .trimmed_through()?
                .is_some_and(|ts| ts >= range.start_ms),
            ..Default::default()
        };
        let file = match open_read(&self.state_dir.join(LOG_FILE)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(summary),
            Err(error) => return Err(error),
        };
        let mut reader = BufReader::new(file.take(MAX_BYTES));
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(NEWLINE, &mut line)? == 0 || line.last() != Some(&NEWLINE) {
                break;
            }
            let Some(row) = parse_row(&line) else {
                continue;
            };
            if row.probe && !include_probes {
                continue;
            }
            let ts = row.ts_ms;
            summary.earliest_available_ts_ms = Some(
                summary
                    .earliest_available_ts_ms
                    .map_or(ts, |earliest| earliest.min(ts)),
            );
            if !(range.start_ms..=range.end_ms).contains(&ts)
                || provider_id.is_some_and(|provider| row.provider_id != provider)
            {
                continue;
            }
            summary.record_count += 1;
            summary.first_ts_ms = Some(summary.first_ts_ms.map_or(ts, |first| first.min(ts)));
            summary.last_ts_ms = Some(summary.last_ts_ms.map_or(ts, |last| last.max(ts)));
            visit(row);
        }
        Ok(summary)
    }
}

fn parse_row(line: &[u8]) -> Option<MultiAgentEvidence> {
    serde_json::from_slice::<MultiAgentEvidence>(line)
        .ok()
        .filter(|row| row.v == SCHEMA && row.is_eligible())
}

fn complete_tail(file: &mut File) -> io::Result<u64> {
    let length = file.seek(SeekFrom::End(0))?;
    let mut cursor = length;
    let mut bytes = [0; 4096];
    while cursor > 0 {
        let size = cursor.min(bytes.len() as u64) as usize;
        cursor -= size as u64;
        file.seek(SeekFrom::Start(cursor))?;
        file.read_exact(&mut bytes[..size])?;
        if let Some(i) = bytes[..size].iter().rposition(|&byte| byte == NEWLINE) {
            cursor += (i + 1) as u64;
            break;
        }
    }
    if cursor < length {
        // 上次进程退出时若只写了半行，不让它吞掉下一次完整追加。
        file.set_len(cursor)?;
        file.seek(SeekFrom::Start(cursor))?;
    }
    Ok(cursor)
}

fn inside_state_dir(directory: &Path, state_dir: &Path) -> bool {
    #[cfg(windows)]
    {
        directory.ancestors().any(|parent| {
            parent.to_string_lossy().to_lowercase() == state_dir.to_string_lossy().to_lowercase()
        })
    }
    #[cfg(not(windows))]
    directory.starts_with(state_dir)
}

fn is_identifier(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    !value.is_empty()
        && value.len() <= 512
        && !value.contains("://")
        && ![
            "sk-",
            "sk_",
            "gsk_",
            "aiza",
            "ghp_",
            "gho_",
            "github_pat_",
            "cpx-gw-",
            "eyj",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        && value
            .chars()
            .all(|ch| ch.is_alphanumeric() || "/:-_.@+[]".contains(ch))
}

fn pseudonym(salt: &[u8], domain: &str, value: &str) -> String {
    let mut hmac = Hmac::<Sha256>::new_from_slice(salt).expect("HMAC accepts any key length");
    hmac.update(domain.as_bytes());
    hmac.update(&[0]);
    hmac.update(value.as_bytes());
    hmac.finalize().into_bytes()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn write_jsonl(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(&[NEWLINE])
}

fn open_read(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    open_private(options, path)
}

fn private_options(options: OpenOptions) -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = options;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        options
    }
    #[cfg(not(unix))]
    options
}

fn open_private(options: OpenOptions, path: &Path) -> io::Result<File> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "不是普通文件"));
    }
    private_options(options).open(path)
}

fn replace_private(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    crate::settings::atomic_write_with(path, |file| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        write(file)
    })
    .map_err(io::Error::other)
}
