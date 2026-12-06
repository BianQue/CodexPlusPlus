//! 父子往返验证：判定表、验证顺序、探针请求头、结果存档与失效。
//!
//! 判定表的输入是原型实测录下来的观察样本（`tests/fixtures/multi-agent-roundtrip/observations.json`），
//! 期望结论按需求写在这里：401/403/429/5xx、超时、没派生、父代理没等都只能算证据不足；
//! 带 agent_message 的请求被 400 且有一个 200 的对照请求，才算原生失败。

use std::collections::BTreeMap;

use codex_plus_core::gateway::roundtrip::{ProbeMode, ProbeRoute};
use codex_plus_core::multi_agent_roundtrip::{
    AttemptEvidence, AttemptOutcome, AttemptVerdict, FingerprintPart, Observation, Reason,
    RoundtripDetails, RoundtripFingerprint, RoundtripRecord, RoundtripStore, RoundtripVerdict,
    Step, classify, next_step,
};
use codex_plus_core::settings::RelayProfile;

fn fixtures() -> BTreeMap<String, Observation> {
    let text = include_str!("../fixtures/multi-agent-roundtrip/observations.json");
    let value: serde_json::Value = serde_json::from_str(text).unwrap();
    serde_json::from_value(value["cases"].clone()).unwrap()
}

#[test]
fn recorded_observations_follow_the_verdict_table() {
    use AttemptVerdict::{NativeFail, Pass, Unknown};
    let expected: Vec<(&str, AttemptVerdict, Reason)> = vec![
        ("native_pass_mock", Pass, Reason::RoundTrip),
        // 真实模型第一次 spawn 传了空的 reasoning_effort 失败、重试成功：只数真实派生边，照样通过。
        ("real_v2_retried_spawn", Pass, Reason::RoundTrip),
        ("v1_pass", Pass, Reason::RoundTrip),
        (
            "swallow_relay_child_missed_task",
            NativeFail,
            Reason::ChildMissedTask,
        ),
        (
            "strict_relay_rejects_agent_message",
            NativeFail,
            Reason::AgentMessageRejected,
        ),
        // 网关在别的进程、看不到网关侧记录时，按客户端报错和已派生的子线程判断。
        (
            "strict_relay_seen_only_by_client",
            NativeFail,
            Reason::AgentMessageRejected,
        ),
        ("return_leg_lost", NativeFail, Reason::ReturnLost),
        (
            "upstream_401",
            Unknown,
            Reason::UpstreamHttp { status: 401 },
        ),
        (
            "upstream_429",
            Unknown,
            Reason::UpstreamHttp { status: 429 },
        ),
        (
            "upstream_500",
            Unknown,
            Reason::UpstreamHttp { status: 500 },
        ),
        (
            "upstream_400_on_first_request",
            Unknown,
            Reason::UpstreamHttp { status: 400 },
        ),
        ("upstream_hang", Unknown, Reason::Timeout),
        (
            "timeout_after_child_returned",
            Unknown,
            Reason::TimeoutAfterReturn,
        ),
        ("parent_did_not_wait", Unknown, Reason::ParentDidNotWait),
        ("parent_never_spawned", Unknown, Reason::NoSpawn),
        ("spawn_call_failed", Unknown, Reason::SpawnFailed),
        // 子代理继承了父代理的上下文（里面本来就有挑战串），回显证明不了任务送达。
        (
            "child_inherited_parent_history",
            Unknown,
            Reason::InheritedHistory,
        ),
    ];
    let cases = fixtures();
    let mut covered: Vec<&str> = expected.iter().map(|(name, _, _)| *name).collect();
    covered.sort_unstable();
    let recorded: Vec<&str> = cases.keys().map(String::as_str).collect();
    assert_eq!(covered, recorded, "每个录下的样本都要在判定表里有期望结论");
    for (name, verdict, reason) in expected {
        assert_eq!(classify(&cases[name]), (verdict, reason), "{name}");
    }
}

#[test]
fn a_pass_needs_this_runs_challenge_in_the_parent_final() {
    let mut observation = fixtures().remove("native_pass_mock").unwrap();
    observation.final_message = Some("FINAL TASK-SEEN AAAAAAAAAAAA".into());
    assert_eq!(
        classify(&observation),
        (AttemptVerdict::NativeFail, Reason::ReturnLost)
    );
    observation.challenge = "AAAAAAAAAAAA".into();
    assert_ne!(
        classify(&observation).0,
        AttemptVerdict::Pass,
        "子代理没回显这次的挑战串，不能算通过"
    );
}

#[test]
fn modes_run_in_order_and_stop_at_the_first_pass_or_unknown() {
    use AttemptVerdict::{NativeFail, Pass, Unknown};
    use ProbeMode::{Native, Rewrite, V1};
    let cases: Vec<(Vec<(ProbeMode, AttemptVerdict)>, Step)> = vec![
        (vec![], Step::Run(Native)),
        (
            vec![(Native, Pass)],
            Step::Done(RoundtripVerdict::PassNative),
        ),
        (vec![(Native, NativeFail)], Step::Run(Rewrite)),
        (
            vec![(Native, NativeFail), (Rewrite, Pass)],
            Step::Done(RoundtripVerdict::PassRewrite),
        ),
        (
            vec![(Native, NativeFail), (Rewrite, NativeFail)],
            Step::Run(V1),
        ),
        (
            vec![(Native, NativeFail), (Rewrite, NativeFail), (V1, Pass)],
            Step::Done(RoundtripVerdict::PassV1),
        ),
        (
            vec![
                (Native, NativeFail),
                (Rewrite, NativeFail),
                (V1, NativeFail),
            ],
            Step::Done(RoundtripVerdict::NativeFail),
        ),
        (
            vec![(Native, Unknown)],
            Step::Done(RoundtripVerdict::Unknown),
        ),
        (
            vec![(Native, NativeFail), (Rewrite, Unknown)],
            Step::Done(RoundtripVerdict::Unknown),
        ),
    ];
    for (attempts, step) in cases {
        assert_eq!(next_step(&attempts), step, "{attempts:?}");
    }
    assert_eq!(RoundtripVerdict::PassNative.mode(), Some(Native));
    assert_eq!(RoundtripVerdict::PassRewrite.mode(), Some(Rewrite));
    assert_eq!(RoundtripVerdict::PassV1.mode(), Some(V1));
    assert_eq!(RoundtripVerdict::NativeFail.mode(), None);
    assert_eq!(RoundtripVerdict::Unknown.mode(), None);
}

#[test]
fn probe_header_carries_the_pinned_route_and_rejects_anything_else() {
    let route = ProbeRoute {
        run: "rt-1a2b".into(),
        provider: "relay-a".into(),
        model: "deepseek-v4-pro[1M]".into(),
        key: Some("work".into()),
        mode: ProbeMode::Rewrite,
    };
    assert_eq!(ProbeRoute::parse(&route.header_value()).unwrap(), route);
    let keyless = ProbeRoute {
        key: None,
        mode: ProbeMode::V1,
        ..route.clone()
    };
    assert_eq!(ProbeRoute::parse(&keyless.header_value()).unwrap(), keyless);

    assert!(ProbeMode::Rewrite.subagent_compat());
    assert!(!ProbeMode::Native.subagent_compat());
    assert!(!ProbeMode::V1.subagent_compat());
    assert_eq!(ProbeMode::Native.multi_agent_version(), "v2");
    assert_eq!(ProbeMode::Rewrite.multi_agent_version(), "v2");
    assert_eq!(ProbeMode::V1.multi_agent_version(), "v1");

    for invalid in [
        "",
        "native",
        r#"{"run":"rt-1","provider":"relay-a","model":"m","mode":"v3"}"#,
        r#"{"run":"rt 1","provider":"relay-a","model":"m","mode":"native"}"#,
        r#"{"run":"rt-1","provider":"","model":"m","mode":"native"}"#,
        r#"{"run":"rt-1","provider":"relay-a","model":"","mode":"native"}"#,
        "{\"run\":\"rt-1\",\"provider\":\"relay-a\",\"model\":\"m\\n\",\"mode\":\"native\"}",
    ] {
        assert!(ProbeRoute::parse(invalid).is_err(), "应拒绝：{invalid}");
    }
}

fn fingerprint() -> RoundtripFingerprint {
    RoundtripFingerprint {
        endpoint: "e1".into(),
        key_id: "work".into(),
        key_digest: "d1".into(),
        cli_version: "0.174.0".into(),
    }
}

fn record(provider: &str, model: &str, verdict: RoundtripVerdict, ts_ms: u64) -> RoundtripRecord {
    RoundtripRecord {
        provider_id: provider.into(),
        model: model.into(),
        fingerprint: fingerprint(),
        verdict,
        mode: verdict.mode(),
        ts_ms,
        details: RoundtripDetails {
            attempts: vec![AttemptOutcome {
                mode: ProbeMode::Native,
                verdict: AttemptVerdict::NativeFail,
                reason: Reason::AgentMessageRejected,
                elapsed_ms: 2_100,
                evidence: AttemptEvidence::default(),
            }],
        },
    }
}

#[test]
fn stored_results_survive_reload_and_expire_when_any_key_part_changes() {
    let dir = tempfile::tempdir().unwrap();
    let saved = record("relay-a", "m", RoundtripVerdict::PassRewrite, 1_000);
    RoundtripStore::new(dir.path()).save(&saved).unwrap();

    let store = RoundtripStore::new(dir.path());
    let found = store
        .lookup("relay-a", "m", &fingerprint())
        .unwrap()
        .expect("存过的结果");
    assert_eq!(found.record, saved);
    assert!(found.is_fresh());

    let changes: Vec<(RoundtripFingerprint, FingerprintPart)> = vec![
        (
            RoundtripFingerprint {
                endpoint: "e2".into(),
                ..fingerprint()
            },
            FingerprintPart::Endpoint,
        ),
        (
            RoundtripFingerprint {
                key_id: "other".into(),
                ..fingerprint()
            },
            FingerprintPart::Credential,
        ),
        (
            RoundtripFingerprint {
                key_digest: "d2".into(),
                ..fingerprint()
            },
            FingerprintPart::Credential,
        ),
        (
            RoundtripFingerprint {
                cli_version: "0.175.0".into(),
                ..fingerprint()
            },
            FingerprintPart::CliVersion,
        ),
    ];
    for (current, part) in changes {
        let stale = store.lookup("relay-a", "m", &current).unwrap().unwrap();
        assert!(!stale.is_fresh());
        assert_eq!(stale.changed, vec![part]);
    }
    assert!(
        store
            .lookup("relay-a", "other-model", &fingerprint())
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .lookup("relay-b", "m", &fingerprint())
            .unwrap()
            .is_none()
    );

    let rerun = record("relay-a", "m", RoundtripVerdict::PassNative, 2_000);
    store.save(&rerun).unwrap();
    store
        .save(&record("relay-a", "n", RoundtripVerdict::Unknown, 3_000))
        .unwrap();
    store
        .save(&record("relay-b", "m", RoundtripVerdict::PassV1, 4_000))
        .unwrap();
    let listed = store.list("relay-a").unwrap();
    assert_eq!(listed.len(), 2, "同一供应商 + 模型只留最新一次：{listed:?}");
    assert!(listed.contains(&rerun));
    assert_eq!(
        store
            .lookup("relay-a", "m", &fingerprint())
            .unwrap()
            .unwrap()
            .record
            .verdict,
        RoundtripVerdict::PassNative
    );
}

#[test]
fn store_missing_file_is_empty_until_first_save() {
    let dir = tempfile::tempdir().unwrap();
    let store = RoundtripStore::new(&dir.path().join("new-state"));
    assert!(store.list("relay-a").unwrap().is_empty());
    assert!(store.lookup("relay-a", "m", &fingerprint()).unwrap().is_none());
    assert!(!store.path().exists());

    let saved = record("relay-a", "m", RoundtripVerdict::PassNative, 1);
    store.save(&saved).unwrap();
    assert_eq!(store.list("relay-a").unwrap(), vec![saved]);
}

#[test]
fn store_rejects_malformed_json_without_overwriting_it() {
    assert_store_rejects_unchanged(b"{ not json");
}

#[test]
fn store_rejects_future_schema_without_overwriting_it() {
    let existing = record("relay-a", "old", RoundtripVerdict::PassNative, 1);
    let bytes = serde_json::to_vec(&serde_json::json!({"v": 2, "results": [existing]})).unwrap();
    assert_store_rejects_unchanged(&bytes);
}

fn assert_store_rejects_unchanged(bytes: &[u8]) {
    let dir = tempfile::tempdir().unwrap();
    let store = RoundtripStore::new(dir.path());
    std::fs::write(store.path(), bytes).unwrap();
    let listed = store.list("relay-a");
    let lookup = store.lookup("relay-a", "m", &fingerprint());
    let saved = store.save(&record("relay-a", "m", RoundtripVerdict::PassNative, 2));
    let unchanged = std::fs::read(store.path()).unwrap() == bytes;
    assert!(
        listed.is_err() && lookup.is_err() && saved.is_err() && unchanged,
        "list={listed:?}; lookup={lookup:?}; save={saved:?}; unchanged={unchanged}"
    );
}

#[test]
fn store_returns_non_missing_read_errors() {
    let dir = tempfile::tempdir().unwrap();
    let store = RoundtripStore::new(dir.path());
    std::fs::create_dir(store.path()).unwrap();
    let sentinel = store.path().join("keep");
    std::fs::write(&sentinel, b"untouched").unwrap();
    let read_error = std::fs::read(store.path()).unwrap_err().kind();
    assert_ne!(read_error, std::io::ErrorKind::NotFound);

    assert!(store.list("relay-a").is_err());
    assert!(store.lookup("relay-a", "m", &fingerprint()).is_err());
    assert!(store.save(&record("relay-a", "m", RoundtripVerdict::PassNative, 1)).is_err());
    assert_eq!(std::fs::read(sentinel).unwrap(), b"untouched");
}

#[test]
fn store_redacts_client_and_launch_diagnostics_before_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let store = RoundtripStore::new(dir.path());
    let client_secret = "sk-fixture-client-only-0001";
    let launch_secret = "abc123";
    let client_path = "/home/client-private-name/codex/config.toml";
    let launch_path = r"C:\Users\Launch Private Name\codex.exe";
    let mut saved = record("relay-a", "m", RoundtripVerdict::Unknown, 1);
    let attempt = &mut saved.details.attempts[0];
    attempt.evidence.client_error = Some(format!(
        "HTTP 401: {client_secret} at {client_path} {}", "测".repeat(650)
    ));
    attempt.reason = Reason::LaunchFailed {
        message: format!(
            "启动失败: \"{launch_path}\" Bearer {launch_secret}, /tmp/{} exit=7",
            "p".repeat(650)
        ),
    };
    store.save(&saved).unwrap();

    let json = std::fs::read_to_string(store.path()).unwrap();
    for private in [client_secret, launch_secret, "client-private-name", "Launch Private Name"] {
        assert!(!json.contains(private), "存档包含未脱敏的内容：{private}");
    }
    let reloaded = store.list("relay-a").unwrap().pop().unwrap();
    let attempt = &reloaded.details.attempts[0];
    let client = attempt.evidence.client_error.as_deref().unwrap();
    assert!(client.contains("HTTP 401"));
    assert_eq!(client.chars().count(), 600);
    let Reason::LaunchFailed { message } = &attempt.reason else {
        panic!("启动失败的原因类型应保留");
    };
    assert!(message.contains("启动失败") && message.contains("exit=7"), "{message}");
}

#[test]
fn store_scrubs_legacy_diagnostics_when_it_rewrites_existing_results() {
    let dir = tempfile::tempdir().unwrap();
    let store = RoundtripStore::new(dir.path());
    let mut legacy = record("relay-a", "old", RoundtripVerdict::Unknown, 1);
    let attempt = &mut legacy.details.attempts[0];
    attempt.evidence.client_error = Some(String::from(
        r#"HTTP 401 {"api_key":"shortKey"} from https://fixture:privatePass@relay.example.test/pathKey?token=queryKey, rejected cpx-gw-codex-privateToken"#,
    ));
    attempt.reason = Reason::LaunchFailed {
        message: String::from(r"启动 Codex CLI 失败：C:\Users\Private Directory\codex.exe: os error 2"),
    };
    let bytes = serde_json::to_vec(&serde_json::json!({"v": 1, "results": [legacy]})).unwrap();
    std::fs::write(store.path(), bytes).unwrap();

    let saved = record("relay-b", "new", RoundtripVerdict::PassNative, 2);
    store.save(&saved).unwrap();
    let disk = std::fs::read_to_string(store.path()).unwrap();
    for private in ["shortKey", "privatePass", "pathKey", "queryKey", "privateToken", "Private Directory"] {
        assert!(!disk.contains(private), "存档包含未脱敏的内容：{private}");
    }
    let listed = store.list("relay-a").unwrap().pop().unwrap();
    assert_eq!((listed.model.as_str(), listed.verdict, listed.ts_ms), ("old", RoundtripVerdict::Unknown, 1));
    assert_eq!(store.list("relay-b").unwrap(), vec![saved]);
    let attempt = &listed.details.attempts[0];
    assert!(attempt.evidence.client_error.as_deref().unwrap().contains("HTTP 401"));
    assert!(matches!(&attempt.reason, Reason::LaunchFailed { message } if message.contains("os error 2")));
}

fn gateway_with(relay: RelayProfile) -> codex_plus_core::gateway::store::GatewaySettings {
    let mut provider: codex_plus_core::gateway::store::GatewayProvider =
        serde_json::from_value(serde_json::json!({ "relay": relay.clone(), "enabled": true }))
            .unwrap();
    // Key 原文不随 JSON 序列化，补回去。
    provider.relay.api_key = relay.api_key;
    codex_plus_core::gateway::store::GatewaySettings {
        providers: vec![provider],
        ..Default::default()
    }
}

#[test]
fn a_result_stays_fresh_for_the_key_it_ran_with_and_expires_when_that_key_changes() {
    use codex_plus_core::multi_agent_roundtrip::{current_fingerprint, stored_results};
    use codex_plus_core::settings::{RelayApiKey, RelayMode, RelayProtocol};
    let single = RelayProfile {
        id: "relay-a".into(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        base_url: "https://relay.example.test/v1".into(),
        api_key: "sk-fixture-single".into(),
        ..RelayProfile::default()
    };
    let named = RelayProfile {
        api_key: "sk-fixture-second".into(),
        api_keys: vec![
            RelayApiKey {
                id: "first".into(),
                name: "一".into(),
                api_key: "sk-fixture-first".into(),
            },
            RelayApiKey {
                id: "second".into(),
                name: "二".into(),
                api_key: "sk-fixture-second".into(),
            },
        ],
        active_api_key_id: "second".into(),
        ..single.clone()
    };
    for (relay, explicit_key) in [
        (single.clone(), None),
        (named.clone(), None),
        (named.clone(), Some("first")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let gateway = gateway_with(relay.clone());
        let fingerprint =
            current_fingerprint(&gateway, "relay-a", explicit_key, "0.174.0").unwrap();
        RoundtripStore::new(dir.path())
            .save(&RoundtripRecord {
                fingerprint: fingerprint.clone(),
                ..record("relay-a", "m", RoundtripVerdict::PassNative, 1)
            })
            .unwrap();
        let stored = stored_results(dir.path(), &gateway, "relay-a", "0.174.0").unwrap();
        assert_eq!(stored.len(), 1);
        assert!(
            stored[0].is_fresh(),
            "{explicit_key:?} {fingerprint:?} → {stored:?}"
        );

        let mut rekeyed = relay.clone();
        rekeyed.api_key = "sk-fixture-rotated".into();
        for entry in &mut rekeyed.api_keys {
            entry.api_key = format!("sk-fixture-rotated-{}", entry.id);
        }
        let stale =
            stored_results(dir.path(), &gateway_with(rekeyed), "relay-a", "0.174.0").unwrap();
        assert_eq!(
            stale[0].changed,
            [FingerprintPart::Credential],
            "{explicit_key:?}"
        );
        assert!(
            stored_results(dir.path(), &Default::default(), "relay-a", "0.174.0").unwrap()[0]
                .changed
                .len()
                > 1,
            "供应商删了，结论过期"
        );
    }
}

#[test]
fn fingerprint_tracks_endpoint_and_credential_without_keeping_the_secret() {
    let relay = RelayProfile {
        id: "relay-a".into(),
        base_url: "https://relay.example.test/v1".into(),
        api_key: "sk-fixture-secret-0001".into(),
        ..RelayProfile::default()
    };
    let base = RoundtripFingerprint::for_relay(&relay, "work", "0.174.0");
    assert_eq!(base.key_id, "work");
    assert_eq!(base.cli_version, "0.174.0");
    let serialized = serde_json::to_string(&base).unwrap();
    assert!(
        !serialized.contains("sk-fixture-secret-0001"),
        "{serialized}"
    );

    let trailing = RelayProfile {
        base_url: "https://relay.example.test/v1/".into(),
        ..relay.clone()
    };
    assert_eq!(
        RoundtripFingerprint::for_relay(&trailing, "work", "0.174.0"),
        base,
        "末尾斜杠不算换端点"
    );
    let moved = RelayProfile {
        base_url: "https://other.example.test/v1".into(),
        ..relay.clone()
    };
    assert_eq!(
        base.changed_parts(&RoundtripFingerprint::for_relay(&moved, "work", "0.174.0")),
        vec![FingerprintPart::Endpoint]
    );
    let rekeyed = RelayProfile {
        api_key: "sk-fixture-secret-0002".into(),
        ..relay.clone()
    };
    assert_eq!(
        base.changed_parts(&RoundtripFingerprint::for_relay(
            &rekeyed, "work", "0.174.0"
        )),
        vec![FingerprintPart::Credential]
    );
}
