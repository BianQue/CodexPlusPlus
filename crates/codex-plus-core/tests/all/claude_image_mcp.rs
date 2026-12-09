use std::fs;
use std::path::{Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use codex_plus_core::claude_image_mcp::{handle_request, installed_at, set_installed_at};
use codex_plus_core::paths::strip_verbatim_prefix;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const TOKEN: &str = "cpx-test-claude";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGMQMgn7DwAClAGcHVtGXwAAAABJRU5ErkJggg==";

fn gateway_state(dir: &Path, port: u16, image_model: Option<&str>) {
    let mut config = json!({
        "bindings": {"claude": {"enabled": true, "token": TOKEN}, "codex": {"enabled": true, "token": "codex-only"}},
        "imageModels": {"codex": "other/codex-image"},
    });
    if let Some(model) = image_model {
        config["imageModels"]["claude"] = json!(model);
    }
    fs::write(dir.join("gateway.json"), config.to_string()).unwrap();
    fs::write(dir.join("protocol-proxy-port"), port.to_string()).unwrap();
}

async fn stub_gateway(
    response: Value,
    status: &str,
) -> (u16, tokio::task::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let status = status.to_string();
    let request = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        let len: usize = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .unwrap()
            .1
            .trim()
            .parse()
            .unwrap();
        let mut body = vec![0; len];
        reader.read_exact(&mut body).await.unwrap();
        let body = serde_json::from_slice(&body).unwrap();
        let response = response.to_string();
        stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).as_bytes()).await.unwrap();
        (headers, body)
    });
    (port, request)
}

async fn call(dir: &Path, args: Value) -> Value {
    handle_request(dir, dir, json!({
        "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "generate_image", "arguments": args}
    })).await.unwrap()["result"].clone()
}

// 工具按规范化后的 cwd 返回路径；Windows CI 的临时目录是 8.3 短名（RUNNER~1），断言要先规范化
fn canonical(dir: &Path) -> PathBuf {
    strip_verbatim_prefix(&dir.canonicalize().unwrap())
}

fn paths(result: Value) -> Vec<PathBuf> {
    assert_ne!(result["isError"], true, "{result}");
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    serde_json::from_value(text["paths"].clone()).unwrap()
}

#[tokio::test]
async fn lists_one_tool_with_a_prompt_schema_without_loading_the_gateway() {
    let dir = tempdir().unwrap();
    let response = handle_request(
        dir.path(),
        dir.path(),
        json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"}),
    )
    .await
    .unwrap();
    assert_eq!(response["id"], 1);
    let tools = response["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "generate_image");
    let schema = &tools[0]["inputSchema"];
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["required"], json!(["prompt"]));
    assert_eq!(schema["properties"]["prompt"]["type"], "string");
    assert_eq!(
        schema["properties"]["transparent_background"]["type"],
        "boolean"
    );
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(call(dir.path(), json!({})).await["isError"], true);
}

#[tokio::test]
async fn generation_uses_claude_binding_and_saves_a_png_in_the_project() {
    let dir = tempdir().unwrap();
    let (port, request) = stub_gateway(json!({"data":[{"b64_json":PNG}]}), "200 OK").await;
    gateway_state(dir.path(), port, None);
    let result = call(
        dir.path(),
        json!({"prompt":"test a gradient", "size":"1024x1536", "transparent_background":true}),
    )
    .await;
    let paths = paths(result);
    assert_eq!(paths.len(), 1);
    assert!(paths[0].is_absolute());
    assert_eq!(
        paths[0].parent().unwrap(),
        canonical(dir.path()).join("output/imagegen")
    );
    assert_eq!(fs::read(&paths[0]).unwrap(), STANDARD.decode(PNG).unwrap());
    let (headers, body) = request.await.unwrap();
    assert!(
        headers.starts_with("POST /gw/claude/v1/images/generations HTTP/1.1"),
        "{headers}"
    );
    assert!(
        headers
            .lines()
            .any(|line| line == format!("authorization: Bearer {TOKEN}")),
        "{headers}"
    );
    assert_eq!(
        body,
        json!({"prompt":"test a gradient", "size":"1024x1536", "background":"transparent", "output_format":"png"})
    );
}

#[tokio::test]
async fn data_urls_save_to_requested_path_without_overwriting() {
    let dir = tempdir().unwrap();
    let (port, request) = stub_gateway(
        json!({"data":[{"url":format!("data:image/png;base64,{PNG}")},{"b64_json": PNG}]}),
        "200 OK",
    )
    .await;
    gateway_state(dir.path(), port, Some("provider/image-model"));
    let args = json!({"prompt":"test", "output_path":"pictures/image.png"});
    let files = paths(call(dir.path(), args.clone()).await);
    request.await.unwrap();
    assert_eq!(
        files,
        [
            canonical(dir.path()).join("pictures/image.png"),
            canonical(dir.path()).join("pictures/image-2.png")
        ]
    );
    let failure = call(dir.path(), args).await;
    assert_eq!(failure["isError"], true);
    assert!(
        failure["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("不会覆盖")
    );
    assert_eq!(fs::read(&files[0]).unwrap(), STANDARD.decode(PNG).unwrap());
}

#[tokio::test]
async fn reports_gateway_down_and_reloads_image_off() {
    let dir = tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    gateway_state(dir.path(), port, None);
    let args = json!({"prompt":"test"});
    let result = call(dir.path(), args.clone()).await;
    assert_eq!(result["isError"], true);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("无法连接 Codex++ 本地网关")
    );
    gateway_state(dir.path(), port, Some("off"));
    let result = call(dir.path(), args).await;
    assert_eq!(result["isError"], true);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Claude Code 的生图模型已关闭")
    );
    assert!(!dir.path().join("output").exists());
}

#[tokio::test]
async fn does_not_fetch_upstream_urls_from_the_local_network() {
    let dir = tempdir().unwrap();
    let (port, request) = stub_gateway(
        json!({"data": [{"url": "http://127.0.0.1/private"}]}),
        "200 OK",
    )
    .await;
    gateway_state(dir.path(), port, None);
    let result = call(dir.path(), json!({"prompt":"test"})).await;
    request.await.unwrap();
    assert_eq!(result["isError"], true);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("公网地址")
    );
    assert!(!dir.path().join("output").exists());
}

#[test]
fn registration_is_idempotent_and_preserves_other_claude_and_codex_entries() {
    let home = tempdir().unwrap();
    let claude = home.path().join(".claude.json");
    let codex_home = home.path().join(".codex");
    fs::create_dir(&codex_home).unwrap();
    let codex = codex_home.join("config.toml");
    let codex_before = "[mcp_servers.other]\ncommand = 'keep'\n";
    fs::write(&codex, codex_before).unwrap();
    let before = json!({"mcpServers":{"keep":{"type":"http", "url":"https://example.invalid/mcp"}},"otherSetting":true});
    fs::write(&claude, before.to_string()).unwrap();
    let command = home.path().join("Codex Plus.exe");
    let state = home.path().join("test state");
    assert!(!installed_at(&claude).unwrap());
    assert!(set_installed_at(&claude, true, &command, &state).unwrap());
    assert!(installed_at(&claude).unwrap());
    let text = fs::read_to_string(&claude).unwrap();
    let payload: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(payload["mcpServers"]["keep"], before["mcpServers"]["keep"]);
    assert_eq!(payload["otherSetting"], true);
    assert_eq!(
        payload["mcpServers"]["codex-plus-image"],
        json!({
            "type":"stdio", "command":command, "args":["--codex-plus-image-mcp", "--state-dir", state]
        })
    );
    assert!(!set_installed_at(&claude, true, &command, &state).unwrap());
    assert_eq!(fs::read_to_string(&claude).unwrap(), text);
    assert!(set_installed_at(&claude, false, &command, &state).unwrap());
    assert!(!set_installed_at(&claude, false, &command, &state).unwrap());
    assert!(!installed_at(&claude).unwrap());
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(&claude).unwrap()).unwrap(),
        before
    );
    assert_eq!(fs::read_to_string(codex).unwrap(), codex_before);
}

#[test]
fn same_name_registration_is_not_taken_over() {
    let home = tempdir().unwrap();
    let claude = home.path().join(".claude.json");
    let before =
        json!({"mcpServers":{"codex-plus-image":{"type":"stdio","command":"other"}}}).to_string();
    fs::write(&claude, &before).unwrap();
    assert!(!installed_at(&claude).unwrap());
    assert!(set_installed_at(&claude, true, Path::new("new-manager"), home.path()).is_err());
    assert!(set_installed_at(&claude, false, Path::new("new-manager"), home.path()).is_err());
    assert_eq!(fs::read_to_string(&claude).unwrap(), before);
}
