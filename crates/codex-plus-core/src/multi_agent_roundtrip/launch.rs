//! 在隔离的 CODEX_HOME 里跑一次 `codex exec`：只写这次探针要的 config.toml 和一条模型目录，
//! 不碰用户的 `~/.codex`。结束（或超时、取消）后删掉整个临时目录。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, bail};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Child;

use crate::gateway::roundtrip::{PROBE_HEADER, ProbeMode, ProbeRoute};

/// 探针目录里的模型名：网关按请求头钉路由，不看它。
const PROBE_SLUG: &str = "codex-plus-roundtrip";
/// 网关 token 经这个环境变量交给 Codex，不写进磁盘上的 config.toml。
const TOKEN_ENV: &str = "CODEX_PLUS_ROUNDTRIP_TOKEN";
const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
/// stdout 最多留这么多（`--json` 事件流；父代理的事件很少）。
const STDOUT_LIMIT: usize = 4 * 1024 * 1024;
const PROBE_DIR_PREFIX: &str = "codex-plus-roundtrip-";
const STALE_PROBE_AGE: Duration = Duration::from_secs(3600);
const EXIT_WAIT: Duration = Duration::from_millis(500);
const REMOVE_RETRIES: usize = 5;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(50);

/// 一次探针的临时目录：`home/`（CODEX_HOME 与 CODEX_SQLITE_HOME）、`work/`（`-C` 的空目录）、`-o` 的结果文件。
pub(super) struct ProbeDir {
    root: PathBuf,
}

impl ProbeDir {
    pub(super) fn create(run: &str) -> anyhow::Result<Self> {
        if !is_probe_run_id(run) {
            bail!("无效的往返探针运行 ID");
        }
        let root = std::env::temp_dir().join(format!("{PROBE_DIR_PREFIX}{run}"));
        std::fs::create_dir(&root)?;
        let dir = Self { root };
        std::fs::create_dir(dir.home())?;
        std::fs::create_dir(dir.work())?;
        Ok(dir)
    }

    pub(super) fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    pub(super) fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    pub(super) fn last_message(&self) -> PathBuf {
        self.root.join("last-message.txt")
    }
}

impl Drop for ProbeDir {
    fn drop(&mut self) {
        // Windows 上进程退出后，文件句柄仍可能短暂占用；重试耗尽后交给下次清扫。
        for attempt in 0..=REMOVE_RETRIES {
            match std::fs::remove_dir_all(&self.root) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) if attempt < REMOVE_RETRIES => std::thread::sleep(REMOVE_RETRY_DELAY),
                Err(_) => break,
            }
        }
    }
}

pub(super) fn sweep_stale_probe_dirs() {
    sweep_stale_probe_dirs_in(&std::env::temp_dir(), SystemTime::now());
}

fn sweep_stale_probe_dirs_in(temp: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .and_then(|name| name.strip_prefix(PROBE_DIR_PREFIX))
            .is_some_and(is_probe_run_id)
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                continue;
            }
        }
        if metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > STALE_PROBE_AGE)
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn is_probe_run_id(run: &str) -> bool {
    run.strip_prefix("rt-").is_some_and(|hex| {
        matches!(hex.len(), 12 | 32)
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub(super) fn new_challenge() -> String {
    uuid::Uuid::new_v4().as_bytes()[..12]
        .iter()
        .map(|byte| ALPHABET[usize::from(*byte) % ALPHABET.len()] as char)
        .collect()
}

pub(super) fn new_run_id() -> String {
    format!("rt-{}", uuid::Uuid::new_v4().simple())
}

/// 父代理收到的提示。子代理只回显 `TASK-SEEN <挑战串>`；`CHALLENGE=` 只出现在这里，
/// 子线程里看到它就说明继承了父代理的历史。真实模型曾给 spawn 传空的 reasoning_effort，所以叮嘱不要传可选参数。
pub(super) fn prompt(challenge: &str, mode: ProbeMode) -> String {
    let spawn = match mode {
        ProbeMode::Native | ProbeMode::Rewrite => {
            "Spawn exactly one sub-agent with task_name \"probe\" and fork_turns \"none\"."
        }
        ProbeMode::V1 => "Spawn exactly one sub-agent with fork_context false.",
    };
    [
        format!("This is an automated connectivity probe. CHALLENGE={challenge}"),
        format!("{spawn} Do not pass any other optional parameters (no model, no reasoning_effort)."),
        format!("Give it this task verbatim: \"Reply with exactly this line and nothing else: TASK-SEEN {challenge}\""),
        "Wait for its final answer. Then reply with exactly: FINAL <the sub-agent's answer>.".to_string(),
        "Do not run commands. Do not answer the task yourself.".to_string(),
    ]
    .join("\n")
}

/// 从 Codex++ 生成的网关模型目录里挑一条当探针目录的模板：先找 `<供应商>/<模型>`，再找裸模型名，
/// 都没有时用第一条可见的。
pub fn catalog_template(
    codex_home: &Path,
    provider_id: &str,
    model: &str,
) -> anyhow::Result<Value> {
    let path = crate::model_catalog::gateway_catalog_path(codex_home).context(
        "Codex 还没接入本地服务：找不到 Codex++ 生成的模型目录，请先为 Codex 开启本地服务模式",
    )?;
    let catalog: Value = serde_json::from_slice(
        &std::fs::read(&path).with_context(|| format!("读取模型目录失败：{}", path.display()))?,
    )
    .context("Codex++ 生成的模型目录不是有效的 JSON")?;
    let models = catalog["models"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let qualified = format!("{provider_id}/{model}");
    let slug = |entry: &&Value| entry["slug"].as_str().map(str::to_string);
    models
        .iter()
        .find(|entry| slug(entry).as_deref() == Some(qualified.as_str()))
        .or_else(|| {
            models
                .iter()
                .find(|entry| slug(entry).as_deref() == Some(model))
        })
        .or_else(|| models.iter().find(|entry| entry["visibility"] == "list"))
        .or_else(|| models.first())
        .cloned()
        .context("Codex++ 生成的模型目录是空的")
}

/// 模板改成探针用的一条：固定模型名、按模式设 Multi-Agent 版本、去掉 Codex++ 自己的标记。
fn catalog_entry(template: &Value, mode: ProbeMode) -> Value {
    let mut entry = template.clone();
    if let Some(fields) = entry.as_object_mut() {
        fields.retain(|key, _| !key.starts_with("codex_plus_"));
        for key in ["slug", "display_name", "description"] {
            fields.insert(key.into(), PROBE_SLUG.into());
        }
        fields.insert(
            "multi_agent_version".into(),
            mode.multi_agent_version().into(),
        );
    }
    entry
}

fn config_toml(gateway_root: &str, route: &ProbeRoute, catalog: &Path) -> String {
    let quoted = |text: &str| toml::Value::String(text.to_string()).to_string();
    let v2 = route.mode != ProbeMode::V1;
    format!(
        "model = {slug}\n\
         model_provider = \"codex_plus_probe\"\n\
         model_catalog_json = {catalog}\n\
         approval_policy = \"never\"\n\
         sandbox_mode = \"read-only\"\n\
         web_search = \"disabled\"\n\
         \n\
         [model_providers.codex_plus_probe]\n\
         name = \"Codex++ roundtrip probe\"\n\
         wire_api = \"responses\"\n\
         base_url = {base}\n\
         env_key = \"{TOKEN_ENV}\"\n\
         requires_openai_auth = false\n\
         request_max_retries = 1\n\
         stream_max_retries = 1\n\
         http_headers = {{ {header} = {value} }}\n\
         \n\
         [features]\n\
         multi_agent_v2 = {v2}\n\
         shell_tool = false\n\
         unified_exec = false\n\
         apps = false\n\
         plugins = false\n\
         goals = false\n",
        slug = quoted(PROBE_SLUG),
        catalog = quoted(&catalog.to_string_lossy()),
        base = quoted(&format!("{}/v1", gateway_root.trim_end_matches('/'))),
        header = quoted(PROBE_HEADER),
        value = quoted(&route.header_value()),
    )
}

pub(super) fn write_home(
    dir: &ProbeDir,
    gateway_root: &str,
    route: &ProbeRoute,
    template: &Value,
) -> anyhow::Result<()> {
    let home = dir.home();
    let catalog = home.join("catalog.json");
    let entry = catalog_entry(template, route.mode);
    std::fs::write(
        &catalog,
        serde_json::to_vec(&serde_json::json!({ "models": [entry] }))?,
    )?;
    std::fs::write(
        home.join("config.toml"),
        config_toml(gateway_root, route, &catalog),
    )?;
    Ok(())
}

/// `codex exec` 跑完的结果。
pub(super) struct Exited {
    pub stdout: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

pub(super) struct Timeouts {
    /// 过了这么久还没完，告诉界面「仍在运行」。
    pub soft: Duration,
    /// 过了这么久直接结束进程。
    pub hard: Duration,
}

/// 启动并等它结束。丢弃 future 时也会终止 CLI；Windows 上由 Job 一并终止后代。
pub(super) async fn run_codex(
    cli: &Path,
    dir: &ProbeDir,
    prompt: &str,
    token: &str,
    timeouts: &Timeouts,
    on_slow: impl FnMut(Duration),
) -> anyhow::Result<Exited> {
    let home = dir.home();
    let work = dir.work();
    let mut command = tokio::process::Command::new(cli);
    #[cfg(windows)]
    command.creation_flags(crate::windows_create_no_window());
    command
        .arg("exec")
        .arg("--skip-git-repo-check")
        .arg("--json")
        .arg("-C")
        .arg(&work)
        .arg("-o")
        .arg(dir.last_message())
        .arg(prompt)
        .current_dir(&work)
        .env("CODEX_HOME", &home)
        .env("CODEX_SQLITE_HOME", &home)
        .env(TOKEN_ENV, token)
        .env("NO_PROXY", no_proxy(std::env::var("NO_PROXY").ok()))
        .env("no_proxy", no_proxy(std::env::var("no_proxy").ok()))
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_API_KEY")
        .env_remove("RUST_LOG")
        .env_remove("RUST_BACKTRACE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    run_probe_command(command, timeouts, on_slow).await
}

async fn run_probe_command(
    mut command: tokio::process::Command,
    timeouts: &Timeouts,
    mut on_slow: impl FnMut(Duration),
) -> anyhow::Result<Exited> {
    let mut child = command.spawn().with_context(|| {
        format!(
            "启动 Codex CLI 失败：{}",
            Path::new(command.as_std().get_program()).display()
        )
    })?;
    #[cfg(windows)]
    let job = Some(attach_probe_job(
        &mut child,
        crate::agent_collaboration::antigravity_windows::OwnedJob::attach,
    )?);
    let mut process = ProbeChild {
        child,
        #[cfg(windows)]
        job,
    };
    let mut stdout = process
        .child
        .stdout
        .take()
        .context("拿不到 Codex CLI 的输出")?;
    let reader = async move {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 8192];
        while let Ok(read) = stdout.read(&mut chunk).await {
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read.min(STDOUT_LIMIT - bytes.len())]);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    };
    tokio::pin!(reader);
    let mut output = None;
    let started = Instant::now();
    let soft = tokio::time::sleep(timeouts.soft);
    let hard = tokio::time::sleep(timeouts.hard);
    tokio::pin!(soft, hard);
    let mut slow_reported = false;
    let (exit_code, timed_out) = loop {
        tokio::select! {
            status = process.child.wait() => break (status?.code(), false),
            read = &mut reader, if output.is_none() => output = Some(read),
            _ = &mut soft, if !slow_reported => {
                slow_reported = true;
                on_slow(started.elapsed());
            }
            _ = &mut hard => break (None, true),
        }
    };
    // 后代也可能持有 stdout；先关闭 Job，再等管道读完。
    drop(process);
    let stdout = match output {
        Some(output) => output,
        None => tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .unwrap_or_default(),
    };
    Ok(Exited {
        stdout,
        exit_code,
        timed_out,
    })
}

struct ProbeChild {
    child: Child,
    #[cfg(windows)]
    job: Option<crate::agent_collaboration::antigravity_windows::OwnedJob>,
}

impl Drop for ProbeChild {
    fn drop(&mut self) {
        #[cfg(windows)]
        drop(self.job.take());
        stop_probe_child(&mut self.child);
    }
}

fn stop_probe_child(child: &mut Child) {
    let _ = child.start_kill();
    // 取消不会再轮询 future；在 ProbeDir 开始删除之前，给 CLI 一个有界的退出窗口。
    let deadline = Instant::now() + EXIT_WAIT;
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(windows)]
fn attach_probe_job<J>(
    child: &mut Child,
    attach: impl FnOnce(&Child) -> std::io::Result<J>,
) -> anyhow::Result<J> {
    attach(child).map_err(|error| {
        stop_probe_child(child);
        anyhow::Error::new(error).context("无法将 Codex CLI 加入 Windows Job，已中止往返探针")
    })
}

fn no_proxy(existing: Option<String>) -> String {
    match existing.filter(|value| !value.trim().is_empty()) {
        Some(value) => format!("{value},127.0.0.1,localhost"),
        None => "127.0.0.1,localhost".to_string(),
    }
}

/// 找一个能跑 `exec` 的 Codex CLI：`CODEX_CLI_PATH` → Codex++ 平时启动的那份（Desktop 内置 / 托管）→
/// 独立安装器 → PATH 里的 `codex`（npm 的 `codex.cmd` 外壳换成它包里的原生程序）。
pub fn resolve_cli() -> Option<PathBuf> {
    let saved = crate::settings::SettingsStore::default()
        .load()
        .map(|settings| settings.codex_app_path)
        .unwrap_or_default();
    resolve_cli_with_saved(&saved)
}

pub(super) fn resolve_cli_with_saved(saved: &str) -> Option<PathBuf> {
    let usable = |path: &Path| {
        path.is_file() && !crate::app_paths::is_windows_store_cli_path(&path.to_string_lossy())
    };
    if let Some(cli) = std::env::var_os("CODEX_CLI_PATH").map(PathBuf::from)
        && usable(&cli)
    {
        return Some(cli);
    }
    let app_dir = crate::app_paths::resolve_codex_app_dir_with_saved(None, Some(saved));
    let mut candidates = Vec::new();
    candidates.extend(crate::remote_control::sidecar::resolve_codex_cli(
        app_dir.as_deref(),
    ));
    if cfg!(windows) {
        candidates.extend(crate::app_paths::find_standalone_codex_cli());
    }
    candidates.extend(path_candidates());
    candidates.into_iter().find(|path| usable(path))
}

fn path_candidates() -> Vec<PathBuf> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for dir in std::env::split_paths(&path) {
        if cfg!(windows) {
            found.push(dir.join("codex.exe"));
            // npm 全局安装：<前缀>/codex.cmd 旁边的 node_modules 里有各平台的原生程序。
            if dir.join("codex.cmd").is_file() {
                found.push(
                    dir.join("node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe"),
                );
                found.push(
                    dir.join("node_modules/@openai/codex/node_modules/@openai/codex-win32-arm64/vendor/aarch64-pc-windows-msvc/bin/codex.exe"),
                );
            }
        } else {
            found.push(dir.join("codex"));
        }
    }
    found
}

/// 某个 CLI 的版本；读不出来时报错（结果存档要靠它判断过期）。
pub fn cli_version(cli: &Path) -> anyhow::Result<String> {
    match crate::codex_cli_version::version_of(cli) {
        Some(version) => Ok(version),
        None => bail!("读不出 Codex CLI 的版本：{}", cli.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_removes_only_expired_probe_directories() {
        let temp = tempfile::tempdir().unwrap();
        let probe = temp.path().join("codex-plus-roundtrip-rt-0123456789ab");
        let lookalike = temp.path().join("codex-plus-roundtrip-keep");
        let file = temp.path().join("codex-plus-roundtrip-rt-0123456789ac");
        std::fs::create_dir(&probe).unwrap();
        std::fs::write(probe.join("rollout.jsonl"), "synthetic probe").unwrap();
        std::fs::create_dir(&lookalike).unwrap();
        std::fs::write(&file, "not a directory").unwrap();
        let modified = std::fs::metadata(&probe).unwrap().modified().unwrap();

        sweep_stale_probe_dirs_in(temp.path(), modified + Duration::from_secs(3600));
        assert!(probe.is_dir(), "保留恰好一小时的探针目录");
        sweep_stale_probe_dirs_in(temp.path(), modified + Duration::from_secs(3601));
        assert!(!probe.exists(), "探针的过期 rollout 应随目录删除");
        assert!(lookalike.is_dir());
        assert!(file.is_file());
    }

    #[cfg(windows)]
    #[test]
    fn probe_drop_retries_a_temporarily_locked_rollout() {
        use std::os::windows::fs::OpenOptionsExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("probe");
        std::fs::create_dir(&root).unwrap();
        let locked = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(root.join("rollout.jsonl"))
            .unwrap();
        let (release, received) = std::sync::mpsc::channel();
        let unlock = std::thread::spawn(move || {
            received.recv().unwrap();
            std::thread::sleep(Duration::from_millis(100));
            drop(locked);
        });
        release.send(()).unwrap();
        drop(ProbeDir { root: root.clone() });
        unlock.join().unwrap();
        assert!(!root.exists(), "重试应删掉刚解除占用的 rollout");
    }

    #[cfg(windows)]
    const FIXTURE_TEST: &str = "multi_agent_roundtrip::launch::tests::probe_process_fixture";

    #[cfg(windows)]
    fn fixture_command(mode: &str) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--ignored", "--exact", FIXTURE_TEST, "--nocapture"])
            .env("CODEX_PLUS_TEST_PROBE_FIXTURE", mode);
        command
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "仅作探针测试的假 CLI"]
    fn probe_process_fixture() {
        match std::env::var("CODEX_PLUS_TEST_PROBE_FIXTURE").as_deref() {
            Ok("parent") => {
                let status = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--ignored", "--exact", FIXTURE_TEST, "--nocapture"])
                    .env("CODEX_PLUS_TEST_PROBE_FIXTURE", "child")
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            Ok("child") => {
                println!("fake probe descendant started");
                std::thread::sleep(Duration::from_secs(10));
            }
            _ => {}
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn hard_timeout_closes_job_before_waiting_for_stdout() {
        let mut command = fixture_command("parent");
        command.stdout(Stdio::piped()).kill_on_drop(true);
        let exited = run_probe_command(
            command,
            &Timeouts {
                soft: Duration::from_secs(2),
                hard: Duration::from_secs(2),
            },
            |_| {},
        )
        .await
        .unwrap();
        assert!(exited.timed_out);
        assert!(
            exited.stdout.contains("fake probe descendant started"),
            "Job 的后代持有 stdout；必须先终止它们，再等输出读完"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn job_attach_failure_aborts_probe() {
        let mut child = fixture_command("child")
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let result = attach_probe_job(&mut child, |_| -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            ))
        });
        let error = result.expect_err("Job 挂载失败后不得继续探针");
        assert!(format!("{error:#}").contains("Job"));
        assert!(child.try_wait().unwrap().is_some(), "启动失败应回收 CLI");
    }
}
