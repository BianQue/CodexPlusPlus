//! 从探针的临时 CODEX_HOME 外部读证据：状态库里真实的派生边、父子线程的会话记录、`-o` 文件、
//! `--json` 里的报错。只读这个临时目录里的文件（会话记录路径不在目录里的不读）。
//!
//! `--json` 只有父线程的事件，子线程是否收到任务、答了什么只能看会话记录。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use super::verdict::{ChildRun, Observation, SpawnCall};

struct ThreadRow {
    id: String,
    source: String,
    rollout_path: String,
}

pub(super) fn read(home: &Path, last_message: &Path, challenge: &str, stdout: &str) -> Observation {
    let events: Vec<Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let client_errors = events
        .iter()
        .filter_map(|event| match event["type"].as_str() {
            Some("error") => event["message"].as_str(),
            Some("turn.failed") => event["error"]["message"].as_str(),
            _ => None,
        })
        .map(|message| message.chars().take(600).collect())
        .collect();
    let (threads, edges) = read_state(home);
    let parent = events
        .iter()
        .find(|event| event["type"] == "thread.started")
        .and_then(|event| event["thread_id"].as_str())
        .map(str::to_string)
        .or_else(|| {
            threads
                .iter()
                .find(|thread| thread.source == "exec")
                .map(|thread| thread.id.clone())
        })
        .unwrap_or_default();
    let children: Vec<&String> = edges
        .iter()
        .filter(|(from, _)| *from == parent)
        .map(|(_, to)| to)
        .collect();
    let rollouts = read_rollouts(home, &threads);
    let items = |thread: &str| -> Vec<Value> {
        rollouts
            .get(thread)
            .into_iter()
            .flatten()
            .filter(|line| line["type"] == "response_item")
            .map(|line| line["payload"].clone())
            .collect()
    };

    let parent_items = items(&parent);
    let is_spawn = |item: &Value| {
        item["type"] == "function_call"
            && item["name"]
                .as_str()
                .is_some_and(|name| name.rsplit('.').next() == Some("spawn_agent"))
    };
    let spawn_calls = parent_items
        .iter()
        .filter(|item| is_spawn(item))
        .map(|item| {
            let arguments: Value = item["arguments"]
                .as_str()
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or(Value::Null);
            SpawnCall {
                fork_turns: arguments["fork_turns"].as_str().map(str::to_string),
                fork_context: arguments["fork_context"].as_bool(),
            }
        })
        .collect();
    let returned_to_parent = parent_items.iter().position(is_spawn).is_some_and(|first| {
        parent_items[first + 1..]
            .iter()
            .filter(|item| {
                matches!(
                    item["type"].as_str(),
                    Some("agent_message" | "function_call_output")
                ) || (item["type"] == "message" && item["role"] == "user")
            })
            .any(|item| item_text(item).contains(challenge))
    });

    let inherited_marker = format!("CHALLENGE={challenge}");
    let children = children
        .iter()
        .map(|child| {
            let child_items = items(child);
            ChildRun {
                task_received: child_items.iter().any(|item| {
                    (item["type"] == "agent_message"
                        || (item["type"] == "message" && item["role"] == "user"))
                        && item_text(item).contains(challenge)
                }),
                inherited_prompt: child_items
                    .iter()
                    .any(|item| item_text(item).contains(&inherited_marker)),
                last_agent_message: rollouts
                    .get(child.as_str())
                    .into_iter()
                    .flatten()
                    .filter(|line| {
                        line["type"] == "event_msg" && line["payload"]["type"] == "task_complete"
                    })
                    .filter_map(|line| {
                        line["payload"]["last_agent_message"]
                            .as_str()
                            .map(str::to_string)
                    })
                    .last(),
            }
        })
        .collect::<Vec<_>>();

    Observation {
        challenge: challenge.to_string(),
        spawn_edges: children.len(),
        spawn_calls,
        children,
        returned_to_parent,
        final_message: std::fs::read_to_string(last_message)
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty()),
        client_errors,
        ..Observation::default()
    }
}

/// 状态库里的线程和派生边（`thread_spawn_edges` 只记真正派生出来的子线程）。
fn read_state(home: &Path) -> (Vec<ThreadRow>, Vec<(String, String)>) {
    for path in crate::codex_sqlite::codex_session_db_paths_in_home(home) {
        if !path.is_file() {
            continue;
        }
        let Ok(database) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            continue;
        };
        let _ = database.busy_timeout(Duration::from_secs(2));
        let threads = query(
            &database,
            "SELECT id, source, rollout_path FROM threads",
            |row| {
                Ok(ThreadRow {
                    id: row.get(0)?,
                    source: row.get(1)?,
                    rollout_path: row.get(2)?,
                })
            },
        );
        let edges = query(
            &database,
            "SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges",
            |row| Ok((row.get(0)?, row.get(1)?)),
        );
        if !threads.is_empty() || !edges.is_empty() {
            return (threads, edges);
        }
    }
    (Vec::new(), Vec::new())
}

fn query<T>(
    database: &Connection,
    sql: &str,
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Vec<T> {
    let Ok(mut statement) = database.prepare(sql) else {
        return Vec::new();
    };
    statement
        .query_map([], map)
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

/// 每个线程的会话记录行：状态库里登记的路径（必须在临时目录里），再补上 `sessions/` 下按 `session_meta` 认出来的。
fn read_rollouts(home: &Path, threads: &[ThreadRow]) -> HashMap<String, Vec<Value>> {
    let root = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let mut rollouts = HashMap::new();
    for thread in threads {
        let path = std::fs::canonicalize(&thread.rollout_path).ok();
        if let Some(path) = path.filter(|path| path.starts_with(&root)) {
            rollouts.insert(thread.id.clone(), read_jsonl(&path));
        }
    }
    let mut files = Vec::new();
    collect_rollout_files(&home.join("sessions"), &mut files);
    for file in files {
        let lines = read_jsonl(&file);
        let id = lines
            .iter()
            .find(|line| line["type"] == "session_meta")
            .and_then(|line| line["payload"]["id"].as_str())
            .map(str::to_string);
        if let Some(id) = id {
            rollouts.entry(id).or_insert(lines);
        }
    }
    rollouts
}

fn collect_rollout_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rollout_files(&path, out);
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
        {
            out.push(path);
        }
    }
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn item_text(item: &Value) -> String {
    if item["type"] == "function_call_output" {
        return match &item["output"] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
    }
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            part["text"]
                .as_str()
                .or_else(|| part["encrypted_content"].as_str())
        })
        .collect::<Vec<_>>()
        .join("\n")
}
