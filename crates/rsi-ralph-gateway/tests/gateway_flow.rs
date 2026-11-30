//! End to end: a real gateway in front of a mock upstream on loopback.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use rsi_ralph_gateway::{
    CallMark, Error, GLM_FLASH, Gateway, GatewayConfig, Refusal, UpstreamCalls,
};
use serde_json::{Value, json};

const KEY: &str = "sk-or-test-SECRET-7f3a9c";

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// Lets a `hold` call answer; until set, it waits however long it takes.
static RELEASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn mock_chat(
    State(seen): State<Seen>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    seen.lock().unwrap().push((auth.clone(), body.clone()));
    let text = body["messages"][0]["content"].as_str().unwrap_or("");
    match text {
        "reject" => (StatusCode::BAD_REQUEST, Json(json!({"error": "bad"}))).into_response(),
        "crash" => (StatusCode::INTERNAL_SERVER_ERROR, "oops").into_response(),
        // OpenRouter's shape for a key over its spending limit.
        "limit" => (
            StatusCode::FORBIDDEN,
            Json(json!({"error": {"message": "Key limit exceeded (daily limit).", "code": 403}})),
        )
            .into_response(),
        // A misbehaving upstream that echoes the credential it was sent.
        "echo" => (
            StatusCode::UNAUTHORIZED,
            format!("invalid credential: {auth}"),
        )
            .into_response(),
        // Waits for the test to release it, then refuses.
        "hold" => {
            while !RELEASE.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            (
                StatusCode::FORBIDDEN,
                Json(json!({"error": {"message": "late refusal", "code": 403}})),
            )
                .into_response()
        }
        "overcost" => Json(json!({"choices": [], "usage": {"cost": 10.0}})).into_response(),
        "slow" => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Json(json!({"choices": [], "usage": {"cost": 0.003}})).into_response()
        }
        "tokens" => Json(
            json!({"choices": [], "usage": {"prompt_tokens": 1000, "completion_tokens": 1000}}),
        )
        .into_response(),
        // Surplus Intelligence's usage shape, with prompt-cache and reasoning
        // details, on the final event of a stream.
        "cached" => {
            let usage = json!({
                "prompt_tokens": 28831, "completion_tokens": 4, "total_tokens": 28835,
                "prompt_tokens_details": {"cached_tokens": 28800},
                "completion_tokens_details": {"reasoning_tokens": 0},
                "buyer_cost_micro": 11,
            });
            let sse = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"hi\"}}}}]}}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({"choices": [], "usage": usage})
            );
            ([("content-type", "text/event-stream")], sse).into_response()
        }
        // Success headers, one event, then the connection drops mid-body.
        "cut" => {
            use futures_util::StreamExt as _;
            let first = futures_util::stream::once(async {
                Ok::<_, std::io::Error>("data: {\"choices\":[]}\n\n")
            });
            // The drop comes after the headers and first event have gone out.
            let dropped = futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Err(std::io::Error::other("upstream dropped"))
            });
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from_stream(first.chain(dropped)))
                .unwrap()
        }
        // An upstream that echoes the credential in its response headers.
        "routed-echo" => (
            [
                ("x-request-id", format!("id {auth}")),
                ("x-si-provider-family", format!("zai {auth}")),
            ],
            Json(json!({"choices": [], "usage": {"cost": 0.002, "prompt_tokens": 5, "completion_tokens": 1}})),
        )
            .into_response(),
        // Surplus Intelligence names the call and the route it took.
        "routed" => {
            let ids = [
                ("x-request-id", "01REQ"),
                ("x-si-provider-family", "zai"),
            ];
            if body["stream"] == json!(true) {
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"cost\":0.001,\"prompt_tokens\":5,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
                (ids, [("content-type", "text/event-stream")], sse).into_response()
            } else {
                (ids, Json(json!({"choices": [], "usage": {"cost": 0.002, "prompt_tokens": 5, "completion_tokens": 1}}))).into_response()
            }
        }
        _ if body["stream"] == json!(true) => {
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"cost\":0.001,\"prompt_tokens\":5,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
            ([("content-type", "text/event-stream")], sse).into_response()
        }
        _ => Json(json!({"choices": [{"message": {"content": "ok"}}], "usage": {"cost": 0.002, "prompt_tokens": 5, "completion_tokens": 1}})).into_response(),
    }
}

/// Anthropic's Messages API: records the call with its auth, version and
/// `x-api-key` headers, and answers a stream split as Anthropic splits its usage, or a
/// whole message.
async fn mock_messages(
    State(seen): State<Seen>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    };
    let tag = format!(
        "{} | {} | {}",
        header("authorization"),
        header("anthropic-version"),
        header("x-api-key")
    );
    seen.lock().unwrap().push((tag, body.clone()));
    if body["stream"] == json!(true) {
        let events = [
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 1000, "output_tokens": 1}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}),
            json!({"type": "message_delta", "usage": {"output_tokens": 1000}}),
        ];
        let mut sse = String::new();
        for event in &events {
            let kind = event["type"].as_str().unwrap();
            std::fmt::Write::write_fmt(&mut sse, format_args!("event: {kind}\ndata: {event}\n\n"))
                .unwrap();
        }
        return ([("content-type", "text/event-stream")], sse).into_response();
    }
    Json(
        json!({"type": "message", "content": [{"type": "text", "text": "ok"}],
        "usage": {"input_tokens": 1000, "output_tokens": 1000}}),
    )
    .into_response()
}

/// `OpenAI`'s Responses API: records the call and calls the first tool it
/// was offered, whole or streamed.
async fn mock_responses(State(seen): State<Seen>, Json(body): Json<Value>) -> Response {
    seen.lock().unwrap().push((String::new(), body.clone()));
    let tool = body["tools"][0]["name"]
        .as_str()
        .unwrap_or("none")
        .to_owned();
    let call = json!({"type": "function_call", "name": tool, "arguments": "{}", "call_id": "c1"});
    let usage = json!({"input_tokens": 1000, "output_tokens": 1000, "cost": 0.0042});
    if body["stream"] == json!(true) {
        let events = [
            json!({"type": "response.function_call_arguments.delta", "delta": "{}"}),
            json!({"type": "response.output_item.done", "item": call}),
            json!({"type": "response.completed", "response": {"output": [call], "usage": usage}}),
        ];
        let mut sse = String::new();
        for event in &events {
            std::fmt::Write::write_fmt(&mut sse, format_args!("data: {event}\n\n")).unwrap();
        }
        return ([("content-type", "text/event-stream")], sse).into_response();
    }
    Json(json!({"object": "response", "output": [call], "usage": usage})).into_response()
}

async fn mock_embeddings(Json(_body): Json<Value>) -> Response {
    Json(json!({"data": [{"embedding": [0.0]}], "usage": {"cost": 0.00001, "prompt_tokens": 2}}))
        .into_response()
}

/// An upstream model listing, as an OpenAI-compatible router serves it: the
/// gateway's allowed model with its window and price, and one it does not
/// allow.
async fn mock_models() -> Json<Value> {
    Json(json!({"object": "list", "data": [
        {"id": GLM_FLASH, "object": "model", "context_length": 262_144, "pricing": {"prompt": "9"}},
        {"id": "not-allowed/model", "object": "model", "context_length": 8},
    ]}))
}

/// A mock upstream on its own thread and runtime, so a test blocking on
/// the gateway's shutdown never starves it.
struct Upstream {
    addr: SocketAddr,
    seen: Seen,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Upstream {
    fn start() -> Self {
        let seen: Seen = Arc::default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new()
            .route("/v1/chat/completions", post(mock_chat))
            .route("/v1/embeddings", post(mock_embeddings))
            .route("/v1/messages", post(mock_messages))
            .route("/v1/responses", post(mock_responses))
            .route("/v1/models", axum::routing::get(mock_models))
            .with_state(seen.clone());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    axum::serve(listener, app)
                        .with_graceful_shutdown(async {
                            let _ = stopped.await;
                        })
                        .await
                        .unwrap();
                });
        });
        Self {
            addr,
            seen,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Harness {
    // Field order is drop order: the gateway stops before its upstream.
    gateway: Gateway,
    upstream: Upstream,
    dir: tempfile::TempDir,
    client: reqwest::Client,
}

impl Harness {
    fn start(run_limit: f64, total_limit: f64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let upstream = Upstream::start();
        let mut config = GatewayConfig::new(
            KEY,
            dir.path().join("run-1"),
            dir.path().join("ledger-total.json"),
            run_limit,
            total_limit,
        );
        config.upstream = upstream.url();
        config.capture = true;
        let gateway = Gateway::start(config).unwrap();
        Self {
            gateway,
            upstream,
            dir,
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        }
    }

    fn base(&self) -> String {
        self.gateway.base_url()
    }

    async fn chat(&self, path: &str, content: &str, extra: Value) -> (u16, String) {
        let mut body = json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": content}], "max_tokens": 100});
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let response = self
            .client
            .post(format!("{}{path}", self.base()))
            .bearer_auth("dummy")
            .header("x-tinyrsi-candidate", "c1")
            .json(&body)
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    async fn status(&self) -> Value {
        self.client
            .get(format!("{}/status", self.base()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    fn meter(&self) -> Vec<Value> {
        let text =
            std::fs::read_to_string(self.dir.path().join("run-1/meter.jsonl")).unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    async fn wait_for_meter_rows(&self, rows: usize) {
        for _ in 0..100 {
            if self.meter().len() >= rows {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("meter never reached {rows} rows: {:?}", self.meter());
    }
}

/// Every file under `dir`, recursively.
fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn forwards_with_the_real_key_and_charges_reported_cost() {
    let h = Harness::start(5.0, 50.0);
    let tagged = h.gateway.tagged_url("score", "judge");
    let path = tagged.strip_prefix(&h.base()).unwrap();
    let (status, _) = h
        .chat(&format!("{path}/chat/completions"), "hello", json!({}))
        .await;
    assert_eq!(status, 200);
    let seen = h.upstream.seen.lock().unwrap().clone();
    assert_eq!(seen[0].0, format!("Bearer {KEY}"));
    assert_eq!(seen[0].1["provider"]["only"], json!(["z-ai"]));
    assert_eq!(seen[0].1["reasoning"], json!({"effort": "low"}));
    assert_eq!(seen[0].1["reasoning_effort"], json!("low"));
    let ledgers = h.status().await;
    assert!((ledgers["run"]["settled_usd"].as_f64().unwrap() - 0.002).abs() < 1e-12);
    assert!((ledgers["total"]["settled_usd"].as_f64().unwrap() - 0.002).abs() < 1e-12);
    let spend = h.gateway.spend();
    assert!((spend.run_usd - 0.002).abs() < 1e-12);
    assert!((spend.total_usd - 0.002).abs() < 1e-12);
    assert!((spend.remaining_usd() - 4.998).abs() < 1e-12);
    let rows = h.meter();
    assert_eq!(rows[0]["phase"], "score");
    assert_eq!(rows[0]["seat"], "judge");
    assert_eq!(rows[0]["candidate"], "c1");
    let captured = std::fs::read_dir(h.dir.path().join("run-1/captures"))
        .unwrap()
        .count();
    assert_eq!(captured, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_through_and_settles_from_the_usage_event() {
    let h = Harness::start(5.0, 50.0);
    let (status, text) = h
        .chat("/v1/chat/completions", "hello", json!({"stream": true}))
        .await;
    assert_eq!(status, 200);
    assert!(text.contains("[DONE]"));
    // Settlement happens after the last byte.
    h.wait_for_meter_rows(1).await;
    let ledgers = h.status().await;
    assert!((ledgers["run"]["settled_usd"].as_f64().unwrap() - 0.001).abs() < 1e-12);
    let row = &h.meter()[0];
    assert_eq!(row["stream"], true);
    let ttft = row["ttft_ms"]
        .as_u64()
        .expect("a stream with a token has a ttft");
    assert!(ttft <= row["wall_ms"].as_u64().unwrap(), "{row}");
}

#[tokio::test(flavor = "multi_thread")]
async fn meters_the_prompt_cache_hits_and_reasoning_tokens_a_stream_reports() {
    let h = Harness::start(5.0, 50.0);
    let (status, _) = h
        .chat("/v1/chat/completions", "cached", json!({"stream": true}))
        .await;
    assert_eq!(status, 200);
    h.wait_for_meter_rows(1).await;
    let row = &h.meter()[0];
    assert_eq!(row["prompt_tokens"], 28831, "{row}");
    assert_eq!(row["cached_tokens"], 28800, "{row}");
    assert_eq!(row["reasoning_tokens"], 0, "{row}");
}

#[tokio::test(flavor = "multi_thread")]
async fn meters_unreported_cache_hits_as_null() {
    let h = Harness::start(5.0, 50.0);
    h.chat("/v1/chat/completions", "hello", json!({})).await;
    h.wait_for_meter_rows(1).await;
    let row = &h.meter()[0];
    assert_eq!(row.get("cached_tokens"), Some(&Value::Null), "{row}");
    assert_eq!(row.get("reasoning_tokens"), Some(&Value::Null), "{row}");
}

#[tokio::test(flavor = "multi_thread")]
async fn meters_the_upstream_request_id_and_route() {
    let h = Harness::start(5.0, 50.0);
    h.chat("/v1/chat/completions", "routed", json!({})).await;
    h.chat("/v1/chat/completions", "routed", json!({"stream": true}))
        .await;
    h.chat("/v1/chat/completions", "hello", json!({})).await;
    h.wait_for_meter_rows(3).await;
    // The stream settles after its last byte, so rows may land in any order.
    let rows = h.meter();
    let (named, unnamed): (Vec<_>, Vec<_>) = rows
        .iter()
        .partition(|row| !row["upstream_request_id"].is_null());
    assert_eq!(named.len(), 2, "{rows:?}");
    assert!(named.iter().any(|row| row["stream"] == true));
    for row in named {
        assert_eq!(row["upstream_request_id"], "01REQ", "{row}");
        assert_eq!(row["upstream_route"], "zai", "{row}");
    }
    // An upstream that names nothing leaves both unknown.
    assert_eq!(unnamed.len(), 1, "{rows:?}");
    assert!(unnamed[0]["upstream_route"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn meters_upstream_headers_with_the_key_redacted() {
    let h = Harness::start(5.0, 50.0);
    h.chat("/v1/chat/completions", "routed-echo", json!({}))
        .await;
    h.wait_for_meter_rows(1).await;
    let row = &h.meter()[0];
    assert!(!row.to_string().contains(KEY), "{row}");
    assert!(
        row["upstream_request_id"]
            .as_str()
            .unwrap()
            .contains("[redacted]"),
        "{row}"
    );
    assert!(
        row["upstream_route"].as_str().unwrap().starts_with("zai "),
        "{row}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn buffered_calls_have_no_ttft() {
    let h = Harness::start(5.0, 50.0);
    h.chat("/v1/chat/completions", "hello", json!({})).await;
    h.wait_for_meter_rows(1).await;
    assert!(h.meter()[0]["ttft_ms"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_calls_beyond_the_run_cap_with_402() {
    let h = Harness::start(0.01, 50.0);
    let (status, text) = h
        .chat(
            "/v1/chat/completions",
            "hello",
            json!({"max_tokens": 16000}),
        )
        .await;
    assert_eq!(status, 402, "{text}");
    assert!(text.contains("run budget exhausted"));
    assert!(
        h.upstream.seen.lock().unwrap().is_empty(),
        "nothing reached the upstream"
    );
    assert_eq!(h.status().await["run"]["denied"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_calls_beyond_the_total_cap_with_402() {
    let h = Harness::start(5.0, 0.01);
    let (status, text) = h
        .chat(
            "/v1/chat/completions",
            "hello",
            json!({"max_tokens": 16000}),
        )
        .await;
    assert_eq!(status, 402);
    assert!(text.contains("total budget exhausted"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_breach_halts_later_calls() {
    let h = Harness::start(5.0, 50.0);
    let (status, _) = h.chat("/v1/chat/completions", "overcost", json!({})).await;
    assert_eq!(status, 200);
    let (status, _) = h.chat("/v1/chat/completions", "hello", json!({})).await;
    assert_eq!(status, 402);
}

#[tokio::test(flavor = "multi_thread")]
async fn upstream_rejections_cost_nothing_and_crashes_keep_the_reservation() {
    let h = Harness::start(5.0, 50.0);
    assert_eq!(
        h.chat("/v1/chat/completions", "reject", json!({})).await.0,
        400
    );
    let ledgers = h.status().await;
    assert!(ledgers["run"]["uncertain_usd"].as_f64().unwrap().abs() < 1e-12);
    assert!(ledgers["run"]["settled_usd"].as_f64().unwrap().abs() < 1e-12);
    assert_eq!(
        h.chat("/v1/chat/completions", "crash", json!({})).await.0,
        500
    );
    assert!(h.status().await["run"]["uncertain_usd"].as_f64().unwrap() > 0.0);
    let rows = h.meter();
    assert!(rows[1]["error"].as_str().unwrap().contains("oops"));
}

#[tokio::test(flavor = "multi_thread")]
async fn counts_upstream_refusals_with_their_status_and_message() {
    let h = Harness::start(5.0, 50.0);
    assert_eq!(h.gateway.upstream_calls(), UpstreamCalls::default());
    assert_eq!(
        h.chat("/v1/chat/completions", "hello", json!({})).await.0,
        200
    );
    assert_eq!(
        h.chat("/v1/chat/completions", "crash", json!({})).await.0,
        500
    );
    let mark = h.gateway.call_mark();
    let before = h.gateway.upstream_calls();
    assert_eq!((before.sent, before.refused), (2, 1));
    assert_eq!(
        before.last_refusal,
        Some(Refusal {
            status: 500,
            message: "oops".into()
        })
    );
    assert_eq!(
        h.chat("/v1/chat/completions", "limit", json!({})).await.0,
        403
    );
    assert_eq!(
        h.chat("/v1/chat/completions", "echo", json!({})).await.0,
        401
    );
    let after = h.gateway.upstream_calls();
    assert_eq!((after.sent, after.refused), (4, 3));
    let echoed = after.last_refusal.clone().unwrap();
    assert_eq!(echoed.status, 401);
    assert!(!echoed.message.contains(KEY), "{}", echoed.message);
    let delta = h.gateway.upstream_calls_since(mark);
    assert_eq!((delta.sent, delta.refused), (2, 2));
    assert_eq!(
        h.chat("/v1/chat/completions", "limit", json!({})).await.0,
        403
    );
    assert_eq!(
        h.gateway.upstream_calls().last_refusal,
        Some(Refusal {
            status: 403,
            message: "Key limit exceeded (daily limit).".into()
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_body_breaks_off_counts_as_refused() {
    let h = Harness::start(5.0, 50.0);
    for stream in [true, false] {
        let body = json!({"model": GLM_FLASH, "stream": stream, "max_tokens": 100,
            "messages": [{"role": "user", "content": "cut"}]});
        let response = h
            .client
            .post(format!("{}/v1/chat/completions", h.base()))
            .json(&body)
            .send()
            .await
            .unwrap();
        // Whatever reaches the client, the body never completes cleanly.
        let _ = response.bytes().await;
    }
    h.wait_for_meter_rows(2).await;
    let calls = h.gateway.upstream_calls();
    assert_eq!((calls.sent, calls.refused), (2, 2), "{calls:?}");
    assert_eq!(calls.last_refusal.unwrap().status, 502);
    // Neither produced a token, so neither has a time to first token.
    assert!(h.meter().iter().all(|row| row["ttft_ms"].is_null()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_refusal_counts_against_the_calls_sent_before_it() {
    let h = Arc::new(Harness::start(5.0, 50.0));
    let start = h.gateway.call_mark();
    let waiting = Arc::clone(&h);
    let held = tokio::spawn(async move {
        waiting
            .chat("/v1/chat/completions", "hold", json!({}))
            .await
    });
    // The held call cannot answer until released, however slow the host.
    while h.upstream.seen.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let calls = h.gateway.upstream_calls();
    assert_eq!((calls.sent, calls.refused), (1, 0), "sent while in flight");
    let mark = h.gateway.call_mark();
    assert_eq!(
        h.chat("/v1/chat/completions", "hello", json!({})).await.0,
        200
    );
    RELEASE.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(held.await.unwrap().0, 403);
    // The late refusal belongs to the call sent before `mark`.
    assert_eq!(
        h.gateway.upstream_calls_since(mark),
        UpstreamCalls {
            sent: 1,
            refused: 0,
            last_refusal: None
        }
    );
    let all = h.gateway.upstream_calls_since(start);
    assert_eq!((all.sent, all.refused), (2, 1));
    assert_eq!(all, h.gateway.upstream_calls());
    assert_eq!(start, CallMark::default());
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_the_gateway_refuses_itself_are_not_upstream_calls() {
    let h = Harness::start(0.01, 50.0);
    let (status, _) = h
        .chat(
            "/v1/chat/completions",
            "hello",
            json!({"max_tokens": 16000}),
        )
        .await;
    assert_eq!(status, 402);
    assert_eq!(h.gateway.upstream_calls(), UpstreamCalls::default());
}

#[tokio::test(flavor = "multi_thread")]
async fn prices_token_counts_when_cost_is_missing() {
    let h = Harness::start(5.0, 50.0);
    assert_eq!(
        h.chat("/v1/chat/completions", "tokens", json!({})).await.0,
        200
    );
    let settled = h.status().await["run"]["settled_usd"].as_f64().unwrap();
    assert!((settled - (1000.0 * 0.30e-6 + 1000.0 * 1.0e-6)).abs() < 1e-12);
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_unknown_models_and_bad_json() {
    let h = Harness::start(5.0, 50.0);
    let (status, _) = h
        .chat(
            "/v1/chat/completions",
            "hello",
            json!({"model": "openai/gpt-5.2"}),
        )
        .await;
    assert_eq!(status, 403);
    let response = h
        .client
        .post(format!("{}/v1/chat/completions", h.base()))
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(h.meter().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn serves_embeddings_and_lists_models() {
    let h = Harness::start(5.0, 50.0);
    let tagged = h.gateway.tagged_url("ingest", "memory");
    let response = h
        .client
        .post(format!("{tagged}/embeddings"))
        .json(&json!({"model": "openai/text-embedding-3-small", "input": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let response = h
        .client
        .post(format!("{}/v1/embeddings", h.base()))
        .json(&json!({"model": "openai/text-embedding-3-small", "input": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    for models_url in [
        format!("{}/v1/models", h.base()),
        format!("{tagged}/models"),
    ] {
        let models: Value = h
            .client
            .get(models_url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(models["data"].as_array().unwrap().len(), 2);
    }
    assert_eq!(h.meter()[0]["phase"], "ingest");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_gateway_cannot_share_the_total_ledger() {
    let h = Harness::start(5.0, 50.0);
    let config = GatewayConfig::new(
        "k",
        h.dir.path().join("run-2"),
        h.dir.path().join("ledger-total.json"),
        5.0,
        50.0,
    );
    let error = Gateway::start(config).unwrap_err();
    assert!(matches!(error, Error::Locked(_)), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_upstreams_return_502_and_keep_the_reservation() {
    let dir = tempfile::tempdir().unwrap();
    // Bind and release a port so nothing listens on it.
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut config = GatewayConfig::new(
        KEY,
        dir.path().join("run"),
        dir.path().join("total.json"),
        5.0,
        50.0,
    );
    config.upstream = format!("http://{dead}/v1");
    let gateway = Gateway::start(config).unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .post(format!("{}/v1/chat/completions", gateway.base_url()))
        .json(&json!({"model": GLM_FLASH, "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 502);
    assert!(!response.text().await.unwrap().contains(KEY));
    let ledgers: Value = client
        .get(format!("{}/status", gateway.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ledgers["run"]["uncertain_usd"].as_f64().unwrap() > 0.0);
    assert!(gateway.spend().run_usd > 0.0);
    let calls = gateway.upstream_calls();
    assert_eq!((calls.sent, calls.refused), (1, 1));
    let refusal = calls.last_refusal.unwrap();
    assert_eq!(refusal.status, 502);
    assert!(!refusal.message.contains(KEY), "{}", refusal.message);
    gateway.shutdown().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_disconnects_mid_call_still_settles() {
    let h = Harness::start(5.0, 50.0);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(50))
        .build()
        .unwrap();
    let body = json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": "slow"}]});
    let result = client
        .post(format!("{}/v1/chat/completions", h.base()))
        .json(&body)
        .send()
        .await;
    assert!(
        result.is_err(),
        "the client gives up before the upstream answers"
    );
    for _ in 0..100 {
        let run = h.status().await["run"].clone();
        if run["in_flight_usd"].as_f64().unwrap() < 1e-12 {
            assert!(
                (run["settled_usd"].as_f64().unwrap() - 0.003).abs() < 1e-12,
                "{run}"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("reservation never settled: {}", h.status().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_waits_for_a_call_still_settling() {
    let h = Harness::start(5.0, 50.0);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(50))
        .build()
        .unwrap();
    let body = json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": "slow"}]});
    let _ = client
        .post(format!("{}/v1/chat/completions", h.base()))
        .json(&body)
        .send()
        .await;
    let Harness {
        gateway,
        upstream,
        dir,
        ..
    } = h;
    tokio::task::spawn_blocking(move || gateway.shutdown())
        .await
        .unwrap()
        .unwrap();
    drop(upstream);
    let run: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("run-1/budget.json")).unwrap())
            .unwrap();
    assert!(
        run["in_flight_usd"].as_f64().unwrap().abs() < 1e-12,
        "{run}"
    );
    assert!((run["settled_usd"].as_f64().unwrap() - 0.003).abs() < 1e-12);
    assert!(
        !dir.path().join("ledger-total.lock").exists(),
        "shutdown releases the ledger lock"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_key_never_reaches_any_file_or_client() {
    let h = Harness::start(5.0, 50.0);
    for content in ["hello", "reject", "crash", "echo"] {
        let (_, text) = h.chat("/v1/chat/completions", content, json!({})).await;
        assert!(!text.contains(KEY), "{content}: {text}");
    }
    let (_, text) = h
        .chat("/v1/chat/completions", "hello", json!({"stream": true}))
        .await;
    assert!(!text.contains(KEY));
    h.wait_for_meter_rows(5).await;
    assert!(
        h.upstream
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|(auth, _)| auth == &format!("Bearer {KEY}")),
        "the upstream does receive the key"
    );
    let echo_row = &h.meter()[3];
    assert!(
        echo_row["error"].as_str().unwrap().contains("[redacted]"),
        "{echo_row}"
    );
    let files = files_under(h.dir.path());
    assert!(files.iter().any(|f| f.ends_with("budget.json")));
    assert!(files.iter().any(|f| f.ends_with("meter.jsonl")));
    assert!(files.iter().any(|f| f.ends_with("ledger-total.json")));
    assert!(
        files
            .iter()
            .any(|f| f.to_string_lossy().contains("captures"))
    );
    for file in files {
        let bytes = std::fs::read(&file).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(KEY),
            "{} contains the key",
            file.display()
        );
    }
    assert!(!format!("{:?}", h.gateway).contains(KEY));
}

/// A synchronous caller with no async runtime can start, query and stop a
/// gateway.
#[test]
fn works_from_a_caller_without_a_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = GatewayConfig::new(
        KEY,
        dir.path().join("run"),
        dir.path().join("total.json"),
        2.0,
        3.0,
    );
    config.upstream = "http://127.0.0.1:9/v1".into();
    let gateway = Gateway::start(config).unwrap();
    assert_eq!(gateway.base_url(), format!("http://{}", gateway.addr()));
    assert_eq!(
        gateway.tagged_url("a b", "seat/1"),
        format!("{}/__tag/a%20b/seat%2F1/v1", gateway.base_url())
    );
    let mut stream = std::net::TcpStream::connect(gateway.addr()).unwrap();
    stream
        .write_all(b"GET /status HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("\"limit_usd\":2.0"), "{response}");
    let spend = gateway.spend();
    assert!((spend.run_limit_usd - 2.0).abs() < 1e-12);
    assert!((spend.total_limit_usd - 3.0).abs() < 1e-12);
    assert!((spend.remaining_usd() - 2.0).abs() < 1e-12);
    gateway.shutdown().unwrap();
    assert!(!dir.path().join("total.lock").exists());
}

/// Dropping the handle stops the gateway and frees the ledger for the next
/// run, which carries the spend forward.
#[test]
fn drop_stops_the_gateway_and_releases_the_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let config = || {
        let mut config = GatewayConfig::new(
            KEY,
            dir.path().join("run"),
            dir.path().join("total.json"),
            2.0,
            3.0,
        );
        config.upstream = "http://127.0.0.1:9/v1".into();
        config
    };
    let addr = {
        let gateway = Gateway::start(config()).unwrap();
        gateway.addr()
    };
    assert!(std::net::TcpStream::connect(addr).is_err());
    let again = Gateway::start(config()).unwrap();
    assert!((again.spend().total_limit_usd - 3.0).abs() < 1e-12);
}

/// A fully delivered POST must not be replayed when response headers never arrive.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivered_post_without_a_response_is_not_retried() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let received = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let server_received = received.clone();
    let server_stop = stop.clone();
    let server = std::thread::spawn(move || {
        while !server_stop.load(Ordering::SeqCst) {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("accept failed: {error}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let read = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request);
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                if read == 0 {
                    break;
                }
            }
            server_received.fetch_add(1, Ordering::SeqCst);
            // Processing could have incurred a charge; close without headers.
            drop(stream);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let mut config = GatewayConfig::new(
        KEY,
        dir.path().join("run"),
        dir.path().join("total.json"),
        5.0,
        50.0,
    );
    config.upstream = format!("http://{addr}/v1");
    let gateway = Gateway::start(config).unwrap();
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("{}/v1/chat/completions", gateway.base_url()))
        .json(&json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    assert_eq!(response.status().as_u16(), 502);
    assert_eq!(
        received.load(Ordering::SeqCst),
        1,
        "delivered POST was replayed"
    );
    let calls = gateway.upstream_calls();
    assert_eq!((calls.sent, calls.refused), (1, 1));
    let status: Value = reqwest::get(format!("{}/status", gateway.base_url()))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status["run"]["uncertain_usd"].as_f64().unwrap() > 0.0);
    gateway.shutdown().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_model_listing_carries_the_upstreams_context_window() {
    let h = Harness::start(5.0, 50.0);
    let tagged = format!("{}/__tag/evolve/builder/v1", h.base());
    for models_url in [
        format!("{}/v1/models", h.base()),
        format!("{tagged}/models"),
    ] {
        let models: Value = h
            .client
            .get(models_url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let entries = models["data"].as_array().unwrap();
        // Still only what the price table allows...
        assert!(entries.iter().all(|m| m["id"] != "not-allowed/model"));
        // ...but now sized, so a harness can tell how much history fits.
        let flash = entries.iter().find(|m| m["id"] == GLM_FLASH).unwrap();
        assert_eq!(flash["context_length"], 262_144);
        assert!(flash.get("pricing").is_none());
    }
}

/// Posts `body` to the tagged `api` path of seat `seat` with `headers`.
async fn post_api(
    h: &Harness,
    seat: &str,
    api: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, String) {
    let tagged = h.gateway.tagged_url("swarm", seat);
    let mut request = h
        .client
        .post(format!("{tagged}/{api}"))
        .bearer_auth("thm-no-key");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.json(body).send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn meters_a_messages_stream_and_passes_the_anthropic_version() {
    let h = Harness::start(5.0, 50.0);
    let body = json!({"model": GLM_FLASH, "max_tokens": 100, "stream": true,
        "messages": [{"role": "user", "content": "hi"}]});
    let headers = [
        ("anthropic-version", "2023-06-01"),
        ("x-api-key", "client-secret"),
    ];
    let (status, text) = post_api(&h, "claude", "messages", &headers, &body).await;
    assert_eq!(status, 200);
    assert!(text.contains("message_delta"), "{text}");
    let seen = h.upstream.seen.lock().unwrap().clone();
    // The real key and the API version go upstream; the client's key, in
    // neither header, does not.
    assert_eq!(seen[0].0, format!("Bearer {KEY} | 2023-06-01 | "));
    assert!(!seen[0].0.contains("client-secret"), "{}", seen[0].0);
    assert_eq!(seen[0].1["max_tokens"], json!(100));
    h.wait_for_meter_rows(1).await;
    let row = &h.meter()[0];
    assert_eq!(row["endpoint"], "messages");
    assert_eq!(row["seat"], "claude");
    assert_eq!(
        (
            row["prompt_tokens"].as_u64(),
            row["completion_tokens"].as_u64()
        ),
        (Some(1000), Some(1000))
    );
    // No cost reported: the tokens are priced at the ceiling, 0.30 + 1.00 per M.
    assert!(
        (row["cost_usd"].as_f64().unwrap() - 0.0013).abs() < 1e-9,
        "{row}"
    );
    assert!(row["ttft_ms"].is_u64(), "{row}");
}

#[tokio::test(flavor = "multi_thread")]
async fn settles_a_whole_messages_call() {
    let h = Harness::start(5.0, 50.0);
    let body = json!({"model": GLM_FLASH, "max_tokens": 50, "messages": [{"role": "user", "content": "hi"}]});
    let (status, text) = post_api(&h, "claude", "messages", &[], &body).await;
    assert_eq!(status, 200, "{text}");
    let seen = h.upstream.seen.lock().unwrap().clone();
    assert_eq!(seen[0].0, format!("Bearer {KEY} |  | "));
    h.wait_for_meter_rows(1).await;
    assert_eq!(h.meter()[0]["completion_tokens"], json!(1000));
}

#[tokio::test(flavor = "multi_thread")]
async fn round_trips_codex_namespace_tools_whole_and_streamed() {
    let h = Harness::start(5.0, 50.0);
    let mut body = json!({"model": GLM_FLASH, "input": [{"role": "user", "content": "go"}],
        "tools": [{"type": "namespace", "name": "mcp__hive",
                   "tools": [{"type": "function", "name": "read_file", "parameters": {}}]}]});
    let (status, text) = post_api(&h, "codex", "responses", &[], &body).await;
    assert_eq!(status, 200, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer["output"][0]["name"], "read_file");
    assert_eq!(answer["output"][0]["namespace"], "mcp__hive");
    body["stream"] = json!(true);
    let (status, text) = post_api(&h, "codex", "responses", &[], &body).await;
    assert_eq!(status, 200);
    assert!(!text.contains("mcp__hive__read_file"), "{text}");
    assert_eq!(
        text.matches(r#""namespace":"mcp__hive""#).count(),
        2,
        "{text}"
    );
    let seen = h.upstream.seen.lock().unwrap().clone();
    // Upstream saw plain functions and a stateless call.
    for (_, sent) in &seen {
        assert_eq!(sent["tools"][0]["type"], "function");
        assert_eq!(sent["tools"][0]["name"], "mcp__hive__read_file");
        assert_eq!(sent["store"], json!(false));
    }
    h.wait_for_meter_rows(2).await;
    for row in h.meter() {
        assert_eq!(row["endpoint"], "responses");
        assert_eq!(row["cost_usd"], json!(0.0042));
        assert_eq!(row["completion_tokens"], json!(1000));
    }
}
