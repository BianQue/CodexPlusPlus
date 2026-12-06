use codex_plus_core::multi_agent_evidence::{
    AgentItemActions, AgentItemCounts, EvidenceRange, EvidenceStore, EvidenceWire,
    MultiAgentEvidence,
};
use serde_json::json;

fn row(ts_ms: u64) -> MultiAgentEvidence {
    MultiAgentEvidence {
        v: 1,
        ts_ms,
        app_version: env!("CARGO_PKG_VERSION").into(),
        request_id: "local-request".into(),
        attempt: 1,
        agent: "codex".into(),
        wire: EvidenceWire::Responses,
        provider_id: "provider-original".into(),
        model: "models/private-model".into(),
        is_subagent: false,
        parent_thread_id: Some("parent-original".into()),
        multi_agent_version: Some("v2".into()),
        subagent_compat: true,
        subagent_compat_source: None,
        items: AgentItemCounts::default(),
        actions: AgentItemActions::default(),
        status: Some(200),
        failure_class: None,
        stream_end: None,
        probe: false,
        probe_run: None,
    }
}

#[test]
fn probe_rows_are_marked_and_always_kept_while_old_rows_read_as_real_usage() {
    let state = tempfile::tempdir().unwrap();
    let store = EvidenceStore::new(state.path());
    let path = state.path().join("multi-agent-evidence.jsonl");
    // 探针父代理的第一个请求：不带 agent_message、不是子代理，真实流量里不会记，探针要记下当对照。
    let mut control = row(10);
    control.probe = true;
    store.append(&control).unwrap();
    store.append(&row(11)).unwrap();
    let mut real = row(12);
    real.is_subagent = true;
    store.append(&real).unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(lines[0]["probe"], true);
    assert_eq!(lines[0]["v"], 1, "探针标记是 v1 里的可选字段，不升 schema");
    assert!(lines[1].get("probe").is_none(), "真实流量不写这个字段：{text}");

    // 加字段之前写下的记录照常读，算真实流量。
    let mut legacy = lines[1].clone();
    legacy["tsMs"] = json!(13);
    std::fs::write(&path, format!("{text}{legacy}
")).unwrap();
    let rows = store.rows(EvidenceRange { start_ms: 0, end_ms: 100 }, "provider-original").unwrap();
    assert_eq!(rows.iter().map(|row| (row.ts_ms, row.probe)).collect::<Vec<_>>(), [(10, true), (12, false), (13, false)]);
    assert!(store.rows(EvidenceRange { start_ms: 0, end_ms: 100 }, "other").unwrap().is_empty());
}

#[test]
fn records_only_eligible_attempts_without_copying_input_payloads() {
    let state = tempfile::tempdir().unwrap();
    let store = EvidenceStore::new(state.path());
    let path = state.path().join("multi-agent-evidence.jsonl");
    let mut attempt = row(1);
    attempt.items = AgentItemCounts::from_responses_body(&json!({"input":[
        {"type":"reasoning", "encrypted_content":"DO_NOT_STORE_REASONING"},
        {"type":"message", "content":"DO_NOT_STORE_MESSAGE"}
    ]}));
    assert_eq!(attempt.items.total(), 0);
    store.append(&attempt).unwrap();
    assert!(!path.exists());

    attempt.items = AgentItemCounts::from_responses_body(&json!({"input":[
        {"type":"agent_message", "content":[
            {"type":"input_text","text":"DO_NOT_STORE_HEADER Payload: \n"},
            {"type":"encrypted_content","encrypted_content":"DO_NOT_STORE_FRAGMENT"}
        ]},
        {"type":"agent_message", "content":[
            {"type":"encrypted_content","encrypted_content":"DO_NOT_STORE_OPAQUE"}
        ]},
        {"type":"agent_message", "encrypted_content":"DO_NOT_STORE_TOP", "content":[
            {"type":"input_text","text":"Payload:"},
            {"type":"encrypted_content","encrypted_content":"DO_NOT_STORE_FRAGMENT"}
        ]},
        {"type":"reasoning", "encrypted_content":"DO_NOT_STORE_REASONING"}
    ]}));
    store.append(&attempt).unwrap();
    attempt.items = AgentItemCounts::default();
    attempt.is_subagent = true;
    attempt.ts_ms = 2;
    store.append(&attempt).unwrap();
    attempt.is_subagent = false;
    attempt.ts_ms = 3;
    attempt.status = Some(409);
    attempt.failure_class = Some("encrypted_agent_recovery_owner_conflict".into());
    store.append(&attempt).unwrap();

    let text = std::fs::read_to_string(path).unwrap();
    assert!(!text.contains("DO_NOT_STORE"));
    let rows: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0]["items"],
        json!({"plaintext":1,"opaque":1,"topEncrypted":1})
    );
    assert_eq!(rows[1]["isSubagent"], true);
    assert_eq!(
        rows[2]["failureClass"],
        "encrypted_agent_recovery_owner_conflict"
    );
    assert!(rows[0].get("streamEnd").is_none());
    assert_eq!(rows[0]["wire"], "responses");
}

#[test]
fn trim_retains_complete_recent_rows_and_reports_the_persisted_boundary() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multi-agent-evidence.jsonl");
    let mut file = std::fs::File::create(&path).unwrap();
    let count = 30_000;
    for ts in 1..=count {
        let mut entry = row(ts);
        entry.is_subagent = true;
        entry.model = "m".repeat(320);
        serde_json::to_writer(&mut file, &entry).unwrap();
        file.write_all(b"\n").unwrap();
    }
    drop(file);
    assert!(std::fs::metadata(&path).unwrap().len() > 20 * 1024 * 1024);

    let mut entry = row(count + 1);
    entry.is_subagent = true;
    EvidenceStore::new(dir.path()).append(&entry).unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() <= 10 * 1024 * 1024);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines = text
        .lines()
        .map(|line| serde_json::from_str::<MultiAgentEvidence>(line).unwrap());
    let earliest = lines.next().unwrap().ts_ms;
    assert!(earliest > 1);
    assert_eq!(lines.last().unwrap().ts_ms, count + 1);

    let store = EvidenceStore::new(dir.path());
    let older = store
        .preview(
            EvidenceRange {
                start_ms: earliest - 1,
                end_ms: earliest,
            },
            Some("missing-provider"),
        )
        .unwrap();
    assert_eq!(older.record_count, 0);
    assert_eq!(older.earliest_available_ts_ms, Some(earliest));
    assert!(older.truncated);
    let recent = store
        .preview(
            EvidenceRange {
                start_ms: earliest,
                end_ms: count + 1,
            },
            None,
        )
        .unwrap();
    assert!(!recent.truncated);
    assert_eq!(recent.first_ts_ms, Some(earliest));
    assert_eq!(recent.last_ts_ms, Some(count + 1));
}

#[test]
fn export_filters_inclusively_and_pseudonymizes_with_fresh_unpublished_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let store = EvidenceStore::new(dir.path());
    for ts in [20, 10, 30, 15] {
        let mut entry = row(ts);
        entry.is_subagent = true;
        entry.actions.rewritten_to_user = 1;
        if ts == 15 {
            entry.provider_id = "filtered-provider".into();
        }
        store.append(&entry).unwrap();
    }
    let mut entry = row(19);
    entry.is_subagent = true;
    entry.failure_class = Some("DO_NOT_STORE raw upstream error".into());
    entry.stream_end = Some("DO_NOT_STORE token".into());
    entry.multi_agent_version = Some("DO_NOT_STORE unsupported label".into());
    entry.parent_thread_id = Some("https://DO_NOT_STORE.local/private".into());
    store.append(&entry).unwrap();
    assert!(
        !std::fs::read_to_string(dir.path().join("multi-agent-evidence.jsonl"))
            .unwrap()
            .contains("DO_NOT_STORE")
    );
    let range = EvidenceRange {
        start_ms: 10,
        end_ms: 20,
    };
    let filter = Some("provider-original");
    let preview = store.preview(range, filter).unwrap();
    assert_eq!(
        serde_json::to_value(&preview).unwrap(),
        json!({
            "recordCount":3, "firstTsMs":10, "lastTsMs":20, "earliestAvailableTsMs":10, "truncated":false
        })
    );
    let first = destination.path().join("share.jsonl");
    let second = destination.path().join("share-again.jsonl");
    assert_eq!(store.export(range, filter, &first).unwrap(), preview);
    store.export(range, filter, &second).unwrap();
    let read = |path| {
        let text = std::fs::read_to_string(path).unwrap();
        for private in [
            "provider-original",
            "models/private-model",
            "local-request",
            "parent-original",
            "filtered-provider",
            "DO_NOT_STORE",
        ] {
            assert!(!text.contains(private));
        }
        text.lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let a = read(&first);
    let b = read(&second);
    assert_eq!(a.len(), 4);
    assert_eq!(a[0].as_object().unwrap().len(), 5);
    assert_eq!(a[0]["schema"], 1);
    assert_eq!(a[0]["range"], json!({"startMs":10,"endMs":20}));
    assert_eq!(a[0]["truncated"], false);
    for key in ["providerId", "model", "requestId", "parentThreadId"] {
        assert!(a[1][key].is_string());
        assert_eq!(a[1][key], a[2][key]);
        assert_ne!(a[1][key], b[1][key]);
    }
    assert_eq!(a[1]["actions"]["rewrittenToUser"], 1);
    assert_eq!(a[1]["tsMs"], 20);
    assert_eq!(a[2]["tsMs"], 10);
    assert!(a[3].get("parentThreadId").is_none());

    assert!(store.export(range, filter, &first).is_err());
    let in_state = dir.path().join("new-file.jsonl");
    assert!(store.export(range, filter, &in_state).is_err());
    assert!(!in_state.exists());
    assert_eq!(read(&first), a);
}

#[test]
fn preview_and_export_exclude_probes() {
    let state = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let store = EvidenceStore::new(state.path());
    let mut probe = row(10);
    probe.probe = true;
    store.append(&probe).unwrap();
    let mut real = row(20);
    real.is_subagent = true;
    store.append(&real).unwrap();
    let range = EvidenceRange { start_ms: 0, end_ms: 50 };
    let summary = store.preview(range, None).unwrap();
    assert_eq!(summary.record_count, 1);
    assert_eq!(summary.earliest_available_ts_ms, Some(20));
    assert_eq!(summary.first_ts_ms, Some(20));
    let path = destination.path().join("shared.jsonl");
    assert_eq!(store.export(range, None, &path).unwrap(), summary);
    let text = std::fs::read_to_string(path).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(!text.contains("probe"));
    assert_eq!(store.rows(range, "provider-original").unwrap().len(), 2);
}
