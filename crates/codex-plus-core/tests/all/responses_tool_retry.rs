use codex_plus_core::gateway::key_pool::KeyRef;
use codex_plus_core::protocol_proxy::{
    ForcedRelay, GatewayRetryScope, ProxySessionHeaders, open_responses_proxy_request_for_relay,
};
use codex_plus_core::request_log::RequestTrace;
use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const IMAGE_REJECTION: &str = "Invalid Value: 'tools'. Custom tool 'image_gen.imagegen' is configured as a function with the configured schema.";
const DEFER_REJECTION: &str =
    "Invalid Value: 'tools.defer_loading'. Deferred tools require tools.tool_search.";

fn request() -> Value {
    json!({
        "model": "gpt-5.5", "input": "hi", "stream": true,
        "tools": [
            {"type":"namespace","name":"image_gen","tools":[
                {"type":"function","name":"imagegen","parameters":{"type":"object"}}
            ]},
            {"type":"namespace","name":"other","tools":[
                {"type":"function","name":"imagegen","parameters":{"type":"object"}}
            ]},
            {"type":"function","name":"lookup","defer_loading":true,"parameters":{"type":"object"}},
            {"type":"image_generation"},
            {"type":"tool_search"}
        ],
        "tool_choice":{"type":"allowed_tools","mode":"auto","tools":[
            {"type":"function","namespace":"image_gen","name":"imagegen"},
            {"type":"function","namespace":"other","name":"imagegen"},
            {"type":"function","name":"lookup"},
            {"type":"image_generation"}
        ]}
    })
}

fn sse_output(visible: Option<&str>, failure: Option<(&str, &str)>) -> String {
    let mut events = vec![
        json!({"type":"response.created","response":{"id":"resp_fixture","status":"in_progress"}}),
    ];
    if let Some(delta) = visible {
        events.push(json!({"type":"response.output_text.delta","delta":delta}));
    }
    events.push(match failure {
        Some((code, message)) => json!({"type":"response.failed","response":{
            "id":"resp_fixture","status":"failed","error":{"code":code,"message":message}
        }}),
        None => json!({"type":"response.completed","response":{"id":"resp_fixture","status":"completed"}}),
    });
    events
        .into_iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

async fn upstream(responses: Vec<String>) -> MockServer {
    let server = MockServer::start().await;
    let index = AtomicUsize::new(0);
    let success = sse_output(Some("recovered"), None);
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |_: &Request| {
            let attempt = index.fetch_add(1, Ordering::Relaxed);
            ResponseTemplate::new(200).set_body_raw(
                responses.get(attempt).unwrap_or(&success).clone(),
                "text/event-stream",
            )
        })
        .mount(&server)
        .await;
    server
}

async fn send(server: &MockServer, body: &Value, mode: Option<&str>) -> (String, RequestTrace) {
    let mut settings = BackendSettings::default();
    if let Some(mode) = mode {
        settings.protocol_proxy_auto_retry = true;
        settings.protocol_proxy_auto_retry_mode = mode.into();
    }
    let mut response = open_responses_proxy_request_for_relay(
        &body.to_string(),
        settings,
        ForcedRelay {
            relay: RelayProfile {
                id: "responses-tool-retry-fixture".into(),
                name: "Responses tool retry fixture".into(),
                base_url: format!("{}/v1", server.uri()),
                protocol: RelayProtocol::Responses,
                relay_mode: RelayMode::PureApi,
                api_key: "local-fixture-key".into(),
                user_agent: format!("responses-tool-retry-{}", server.address()),
                ..RelayProfile::default()
            },
            upstream_model: None,
            auto_retry: mode.is_some(),
            gateway_retry: Some(GatewayRetryScope {
                key: KeyRef {
                    relay_id: "responses-tool-retry-fixture".into(),
                    key_id: "key-selected-by-gateway".into(),
                    fingerprint: 0,
                },
                has_more_candidates: true,
            }),
        },
        None,
        "/responses",
        ProxySessionHeaders::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(response.status_code, 200);
    assert!(response.is_stream);
    let body = String::from_utf8(response.read_body().await.unwrap()).unwrap();
    (body, response.request_trace.unwrap())
}

fn invalid_request(message: &str) -> String {
    sse_output(None, Some(("invalid_request_error", message)))
}

fn assert_success(body: &str) {
    assert!(body.contains("response.completed"), "{body}");
    assert!(body.contains("recovered"), "{body}");
    assert!(!body.contains("response.failed"), "{body}");
}

fn assert_retries(trace: &RequestTrace, reasons: &[&str]) {
    assert_eq!(trace.attempts as usize, reasons.len() + 1);
    assert_eq!(trace.auto_retries as usize, reasons.len());
    assert_eq!(trace.retry_reasons, reasons);
}

#[tokio::test]
async fn image_namespace_rejection_retries_same_body_and_key() {
    let server = upstream(vec![invalid_request(IMAGE_REJECTION)]).await;
    let (output, trace) = send(&server, &request(), None).await;
    assert_success(&output);
    assert_retries(&trace, &["responses_image_gen_retry"]);
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].body, received[1].body);
    for request in received {
        assert_eq!(request.headers["authorization"], "Bearer local-fixture-key");
    }
}

#[tokio::test]
async fn repeated_image_namespace_rejection_strips_only_image_namespace_for_this_turn() {
    for mode in [None, Some("streaming"), Some("buffered")] {
        let server = upstream(vec![invalid_request(IMAGE_REJECTION); 2]).await;
        let original = request();
        let (output, trace) = send(&server, &original, mode).await;
        assert_success(&output);
        assert_retries(
            &trace,
            &["responses_image_gen_retry", "responses_image_gen_stripped"],
        );
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 3);
        assert_eq!(received[0].body, received[1].body);
        let mut expected = received[0].body_json::<Value>().unwrap();
        assert_eq!(expected["tools"][0]["name"], "image_gen");
        expected["tools"].as_array_mut().unwrap().remove(0);
        expected["tool_choice"]["tools"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        assert_eq!(received[2].body_json::<Value>().unwrap(), expected);

        let (next_output, next_trace) = send(&server, &original, mode).await;
        assert_success(&next_output);
        assert_retries(&next_trace, &[]);
        let next = server.received_requests().await.unwrap();
        assert_eq!(next.len(), 4);
        assert_eq!(next[3].body, received[0].body);
    }
}

#[tokio::test]
async fn repeated_defer_loading_rejection_retries_once_without_stripping() {
    let server = upstream(vec![invalid_request(DEFER_REJECTION); 2]).await;
    let (output, trace) = send(&server, &request(), None).await;
    assert!(output.contains("response.failed"), "{output}");
    assert!(output.contains(DEFER_REJECTION), "{output}");
    assert_retries(&trace, &["responses_defer_loading_retry"]);
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].body, received[1].body);
}

#[tokio::test]
async fn a_different_error_on_image_retry_does_not_strip() {
    let server = upstream(vec![
        invalid_request(IMAGE_REJECTION),
        invalid_request(DEFER_REJECTION),
    ])
    .await;
    let (output, trace) = send(&server, &request(), None).await;
    assert!(output.contains(DEFER_REJECTION), "{output}");
    assert_retries(&trace, &["responses_image_gen_retry"]);
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].body, received[1].body);
}

#[tokio::test]
async fn unrelated_responses_failures_pass_through_unchanged() {
    for (code, message) in [
        (
            "invalid_request_error",
            "Invalid Value: 'tools'. Custom tool 'search.search' is configured as a function with the configured schema.",
        ),
        ("invalid_request_error", "Max tools exceeded in 'tools'."),
        ("other_error", IMAGE_REJECTION),
    ] {
        let failure = sse_output(None, Some((code, message)));
        let server = upstream(vec![failure.clone()]).await;
        let (output, trace) = send(&server, &request(), None).await;
        assert_eq!(output, failure);
        assert_retries(&trace, &[]);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn image_namespace_rejection_after_visible_output_is_not_retried() {
    let failure = sse_output(
        Some("partial text"),
        Some(("invalid_request_error", IMAGE_REJECTION)),
    );
    let server = upstream(vec![failure.clone()]).await;
    let (output, trace) = send(&server, &request(), None).await;
    assert_eq!(output, failure);
    assert_retries(&trace, &[]);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn stripping_image_namespace_removes_a_choice_that_only_refers_to_it() {
    for choice in [
        json!({"type":"function","namespace":"image_gen","name":"imagegen"}),
        json!({"type":"allowed_tools","mode":"required","tools":[
            {"type":"function","name":"image_gen.imagegen"}
        ]}),
    ] {
        let server = upstream(vec![invalid_request(IMAGE_REJECTION); 2]).await;
        let mut original = request();
        original["tool_choice"] = choice;
        let (output, trace) = send(&server, &original, None).await;
        assert_success(&output);
        assert_retries(
            &trace,
            &["responses_image_gen_retry", "responses_image_gen_stripped"],
        );
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 3);
        let stripped = received[2].body_json::<Value>().unwrap();
        assert!(stripped.get("tool_choice").is_none(), "{stripped}");
        assert_eq!(stripped["tools"].as_array().unwrap().len(), 4);
    }
}
