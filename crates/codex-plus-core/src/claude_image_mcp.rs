//! Claude Code 的生图工具。选模型和转发仍由本地网关负责。

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Cursor, Read, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::computer_use::{
    claude_code_config_path, parse_json_object, read_text, write_with_backup,
};
use crate::gateway::{apply::gateway_base_url, images::IMAGE_OFF, store::GatewayStore};
use crate::protocol_proxy::protocol_proxy_port_at;
use crate::tools::ToolId;

pub const MCP_FLAG: &str = "--codex-plus-image-mcp";
pub const SERVER_ID: &str = "codex-plus-image";
const TOOL_NAME: &str = "generate_image";
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

pub fn installed() -> anyhow::Result<bool> {
    installed_at(&claude_code_config_path())
}

pub fn installed_at(path: &Path) -> anyhow::Result<bool> {
    let root = parse_json_object(read_text(path)?.as_deref().unwrap_or("{}"), path)?;
    Ok(root
        .get("mcpServers")
        .and_then(|servers| servers.get(SERVER_ID))
        .is_some_and(owned_entry))
}

pub fn set_installed(enabled: bool, command: &Path, state_dir: &Path) -> anyhow::Result<bool> {
    set_installed_at(&claude_code_config_path(), enabled, command, state_dir)
}

/// 只修改 Claude Code 用户级配置。返回值表示配置文件是否改变。
pub fn set_installed_at(
    path: &Path,
    enabled: bool,
    command: &Path,
    state_dir: &Path,
) -> anyhow::Result<bool> {
    let before = read_text(path)?;
    let mut root = parse_json_object(before.as_deref().unwrap_or("{}"), path)?;
    if !enabled && !root.contains_key("mcpServers") {
        return Ok(false);
    }
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| format!("{} 的 mcpServers 不是对象，未修改", path.display()))?;
    if let Some(entry) = servers.get(SERVER_ID) {
        ensure!(
            owned_entry(entry),
            "Claude Code 的 MCP 名称 {SERVER_ID} 已被占用，未修改"
        );
    }
    if enabled {
        let command = command.to_str().context("Codex++ 程序路径不是 UTF-8")?;
        let state_dir = state_dir.to_str().context("Codex++ 状态目录不是 UTF-8")?;
        let entry = json!({"type": "stdio", "command": command, "args": [MCP_FLAG, "--state-dir", state_dir]});
        if servers.get(SERVER_ID) == Some(&entry) {
            return Ok(false);
        }
        servers.insert(SERVER_ID.into(), entry);
    } else if servers.remove(SERVER_ID).is_none() {
        return Ok(false);
    }
    let rendered = format!("{}\n", serde_json::to_string_pretty(&root)?);
    write_with_backup(path, before.as_deref(), &rendered)?;
    Ok(true)
}

fn owned_entry(entry: &Value) -> bool {
    entry["type"].as_str() == Some("stdio") && entry["args"][0].as_str() == Some(MCP_FLAG)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageArgs {
    prompt: String,
    size: Option<String>,
    #[serde(default)]
    transparent_background: bool,
    output_path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct ImageResponse {
    data: Vec<ImageItem>,
}

#[derive(Deserialize)]
struct ImageItem {
    b64_json: Option<String>,
    url: Option<String>,
}

pub fn run_cli(args: &[OsString]) -> anyhow::Result<()> {
    let [flag, state_dir] = args else {
        bail!("用法：{MCP_FLAG} --state-dir <目录>")
    };
    ensure!(flag == "--state-dir", "用法：{MCP_FLAG} --state-dir <目录>");
    let state_dir = Path::new(state_dir);
    let cwd = std::env::current_dir().context("无法读取 Claude Code 的工作目录")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    loop {
        const MAX_LINE: u64 = 1024 * 1024;
        let mut line = Vec::new();
        if input
            .by_ref()
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        ensure!(line.len() as u64 <= MAX_LINE, "MCP 请求超过 1 MiB");
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let response = match serde_json::from_slice(&line) {
            Ok(request) => runtime.block_on(handle_request(state_dir, &cwd, request)),
            Err(_) => Some(rpc_error(Value::Null, -32700, "JSON 解析失败")),
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

pub async fn handle_request(state_dir: &Path, cwd: &Path, request: Value) -> Option<Value> {
    if request["jsonrpc"].as_str() != Some("2.0") || !request["method"].is_string() {
        return Some(rpc_error(
            request["id"].clone(),
            -32600,
            "JSON-RPC 请求格式无效",
        ));
    }
    let id = request.get("id")?.clone();
    let params = &request["params"];
    let result = match request["method"].as_str()? {
        "initialize" => {
            let version = match params["protocolVersion"].as_str() {
                Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) => {
                    version
                }
                _ => "2025-06-18",
            };
            json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": SERVER_ID, "version": env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": [{
            "name": TOOL_NAME,
            "description": "Generate images using the Claude agent's image model in Codex++. Returns absolute PNG paths for Read.",
            "inputSchema": {
                "type": "object",
                "required": ["prompt"],
                "additionalProperties": false,
                "properties": {
                    "prompt": {"type": "string", "minLength": 1, "description": "Describe the image or the edits to make."},
                    "size": {"type": "string", "minLength": 1, "description": "Optional size supported by the selected model, e.g. 1024x1024."},
                    "transparent_background": {"type": "boolean", "description": "Request a transparent background when supported."},
                    "output_path": {"type": "string", "minLength": 1, "description": "Optional .png path inside the working directory. Existing files are never overwritten. Defaults to output/imagegen."},
                },
            },
        }]}),
        "tools/call" if params["name"].as_str() == Some(TOOL_NAME) => {
            match generate_image(state_dir, cwd, params["arguments"].clone()).await {
                Ok(paths) => {
                    json!({"content": [{"type": "text", "text": json!({"paths": paths}).to_string()}]})
                }
                Err(error) => {
                    json!({"isError": true, "content": [{"type": "text", "text": format!("{error:#}")}]})
                }
            }
        }
        "tools/call" => return Some(rpc_error(id, -32602, "未知的 MCP 工具")),
        _ => return Some(rpc_error(id, -32601, "未知的 MCP 方法")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

async fn generate_image(state_dir: &Path, cwd: &Path, args: Value) -> anyhow::Result<Vec<PathBuf>> {
    let args: ImageArgs = serde_json::from_value(args).context("生图参数无效")?;
    ensure!(!args.prompt.trim().is_empty(), "prompt 不能为空");
    ensure!(
        args.size
            .as_ref()
            .is_none_or(|size| !size.trim().is_empty()),
        "size 不能为空"
    );
    let cwd = canonicalize(cwd).context("无法读取 Claude Code 的工作目录")?;
    let output = args.output_path.as_ref().map(|path| cwd.join(path));
    if let Some(path) = &output {
        ensure!(
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("png")),
            "output_path 必须以 .png 结尾"
        );
        output_relative(&cwd, path)?;
        ensure!(
            !path.exists(),
            "输出文件已存在，不会覆盖：{}",
            path.display()
        );
    }

    let gateway = GatewayStore::at_state_dir(state_dir).load_config()?;
    let agent = ToolId::Claude;
    ensure!(
        !gateway
            .image_model_for(&agent)
            .trim()
            .eq_ignore_ascii_case(IMAGE_OFF),
        "Claude Code 的生图模型已关闭。请在 Codex++ 的「Agent 接入」为 Claude Code 选择生图模型。"
    );
    let binding = gateway
        .active_binding(&agent)
        .filter(|binding| !binding.token.trim().is_empty())
        .context("Claude Code 尚未接入 Codex++ 本地网关。请先在「Agent 接入」连接 Claude Code。")?;
    let port = protocol_proxy_port_at(state_dir);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(300))
        .build()?;
    let base = gateway_base_url(port, &agent);
    let mut body = json!({"prompt": args.prompt, "output_format": "png"});
    if let Some(size) = args.size {
        body["size"] = json!(size);
    }
    if args.transparent_background {
        body["background"] = json!("transparent");
    }
    let request = client
        .post(format!("{base}/v1/images/generations"))
        .json(&body);
    let token = binding.token.trim();
    let response = request.bearer_auth(token).send().await.map_err(|error| {
        if error.is_connect() {
            anyhow::anyhow!(
                "无法连接 Codex++ 本地网关（端口 {port}）。请确认 Codex++ 本地网关正在运行。"
            )
        } else if error.is_timeout() {
            anyhow::anyhow!("Codex++ 本地网关生图请求超时。请查看网关的请求日志。")
        } else {
            anyhow::anyhow!("发送 Codex++ 本地网关生图请求失败。请查看网关的请求日志。")
        }
    })?;
    let status = response.status();
    if !status.is_success() {
        let bytes = limited_body(response, 64 * 1024).await.unwrap_or_default();
        let error: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let message: String = error["error"]["message"]
            .as_str()
            .unwrap_or("请查看网关的请求日志")
            .replace(token, "[已隐藏]")
            .chars()
            .take(500)
            .collect();
        bail!("Codex++ 本地网关生图失败（HTTP {status}）：{message}");
    }
    let response: ImageResponse =
        serde_json::from_slice(&limited_body(response, MAX_RESPONSE_BYTES).await?)
            .context("Codex++ 本地网关返回的生图结果格式无效")?;
    ensure!(
        (1..=8).contains(&response.data.len()),
        "Codex++ 本地网关返回的图片数量不在 1 到 8 张之间"
    );
    let mut images = Vec::with_capacity(response.data.len());
    for item in response.data {
        let bytes = image_bytes(item).await?;
        images.push(to_png(&bytes)?);
    }
    save_images(&cwd, output.as_deref(), images)
}

fn to_png(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let format = image::guess_format(bytes).context("不是支持的图片")?;
    ensure!(
        matches!(format, ImageFormat::Png | ImageFormat::Jpeg),
        "只支持 PNG 或 JPEG 图片"
    );
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().context("无法解码图片")?;
    if format == ImageFormat::Png {
        return Ok(bytes.to_vec());
    }
    let mut png = Cursor::new(Vec::new());
    image
        .write_to(&mut png, ImageFormat::Png)
        .context("无法转成 PNG")?;
    Ok(png.into_inner())
}

async fn limited_body(mut response: reqwest::Response, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("读取生图响应失败"))?
    {
        ensure!(
            chunk.len() <= limit.saturating_sub(bytes.len()),
            "生图响应超过大小上限"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn image_bytes(item: ImageItem) -> anyhow::Result<Vec<u8>> {
    let url = item.url.as_deref().unwrap_or_default();
    let base64 = item
        .b64_json
        .as_deref()
        .filter(|data| !data.is_empty())
        .or_else(|| {
            url.strip_prefix("data:image/")
                .and_then(|rest| rest.split_once(";base64,"))
                .map(|(_, data)| data)
        });
    if let Some(data) = base64 {
        ensure!(
            data.len() <= MAX_IMAGE_BYTES.div_ceil(3) * 4,
            "图片数据超过大小上限"
        );
        return STANDARD.decode(data).context("网关返回的 b64_json 无效");
    }
    let url = reqwest::Url::parse(url)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
        })
        .context("网关没有返回图片数据或有效的 HTTP(S) 图片链接")?;
    let host = url.host_str().context("图片链接缺少主机名")?;
    let port = url.port_or_known_default().context("图片链接缺少端口")?;
    let ip_host = host.trim_start_matches('[').trim_end_matches(']');
    let addresses: Vec<_> = if let Ok(ip) = ip_host.parse::<IpAddr>() {
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .context("无法解析生图链接的主机名")?
        .collect()
    };
    // 上游控制 URL。只连接校验过的公网地址，不跟随重定向，也不携带网关凭据。
    let addresses: Vec<_> = addresses
        .into_iter()
        .filter(|addr| public_ip(addr.ip()))
        .collect();
    ensure!(!addresses.is_empty(), "生图链接没有可用的公网地址");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &addresses)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(120))
        .build()?;
    let response = client.get(url).send().await.map_err(|_| {
        anyhow::anyhow!("无法下载生图链接。请检查供应商的图片链接或开启网关的图片链接转码。")
    })?;
    ensure!(
        response.status().is_success(),
        "下载生图链接失败（HTTP {}）",
        response.status()
    );
    limited_body(response, MAX_IMAGE_BYTES).await
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (18..=19).contains(&b))
                || ip == Ipv4Addr::BROADCAST)
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..0x4000).contains(&a)
                && a != 0x2002
                && a != 0x3fff
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
        }
    }
}

fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    path.canonicalize()
        .map(|path| crate::paths::strip_verbatim_prefix(&path))
}

fn output_relative<'a>(cwd: &Path, path: &'a Path) -> anyhow::Result<&'a Path> {
    let relative = path
        .strip_prefix(cwd)
        .context("output_path 必须位于当前项目内")?;
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_))),
        "output_path 不能包含上级目录"
    );
    let mut existing_parent = path.parent().context("输出路径缺少目录")?;
    while !existing_parent.exists() && existing_parent != cwd {
        existing_parent = existing_parent.parent().context("输出路径缺少目录")?;
    }
    ensure!(
        canonicalize(existing_parent).ok().as_deref() == Some(existing_parent),
        "输出目录不能经由链接"
    );
    Ok(relative)
}

fn save_images(
    cwd: &Path,
    output: Option<&Path>,
    images: Vec<Vec<u8>>,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut paths = Vec::with_capacity(images.len());
    for (index, bytes) in images.into_iter().enumerate() {
        let path = match output {
            Some(path) if index == 0 => path.to_path_buf(),
            Some(path) => {
                let mut name = path
                    .file_stem()
                    .context("无效的 PNG 文件名")?
                    .to_os_string();
                name.push(format!("-{}.png", index + 1));
                path.with_file_name(name)
            }
            None => cwd
                .join("output/imagegen")
                .join(format!("{}.png", Uuid::new_v4())),
        };
        output_relative(cwd, &path)?;
        let parent = path.parent().context("输出路径缺少目录")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("无法创建输出目录 {}", parent.display()))?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("无法新建输出文件（不会覆盖已有文件）：{}", path.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("无法写入图片 {}", path.display()))?;
        paths.push(path);
    }
    Ok(paths)
}
