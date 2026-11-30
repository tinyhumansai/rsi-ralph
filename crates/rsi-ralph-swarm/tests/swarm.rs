//! End-to-end swarm runs against a loopback, scripted OpenAI-compatible model.
//!
//! Each seat's model calls go to its own path on one wiremock server, so the
//! script per seat is deterministic: the lead assigns work over a direct
//! message, the implementer writes a file into its candidate checkout. No
//! network, no wall-clock dependence beyond generous bounds.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rsi_ralph_swarm::{
    EVENTS_FILE, HIVE_DB, StopReason, SwarmEvent, SwarmRequest, ToolPhase, editing_seats,
    load_package, run_swarm,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const MODEL_KEY: &str = "sk-fixture-model-key-1234";
/// `OpenHuman` runs one harness per process, so the runs in this file take turns.
static ONE_SWARM_AT_A_TIME: Mutex<()> = Mutex::new(());

fn one_swarm_at_a_time() -> MutexGuard<'static, ()> {
    ONE_SWARM_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const NOTE: &str = "the swarm was here\n";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pair")
}

/// A chat completion carrying `message`.
fn completion(message: &Value) -> Value {
    let finish = if message.get("tool_calls").is_some() {
        "tool_calls"
    } else {
        "stop"
    };
    json!({
        "id": "fixture", "object": "chat.completion", "created": 0, "model": "fixture",
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    })
}

fn tool_call(id: &str, name: &str, arguments: &Value) -> Value {
    completion(&json!({
        "role": "assistant", "content": null,
        "tool_calls": [{"id": id, "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()}}]
    }))
}

fn text(content: &str) -> Value {
    completion(&json!({"role": "assistant", "content": content}))
}

/// Replies in order, then repeats the last reply forever.
struct Script {
    replies: Vec<Value>,
    calls: AtomicUsize,
    delay: Duration,
}

impl Respond for Script {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let reply = self
            .replies
            .get(call)
            .or_else(|| self.replies.last())
            .cloned()
            .unwrap();
        ResponseTemplate::new(200)
            .set_delay(self.delay)
            .set_body_json(reply)
    }
}

async fn mount(server: &MockServer, seat: &str, replies: Vec<Value>, delay: Duration) {
    Mock::given(method("POST"))
        .and(path_regex(format!("^/{seat}/v1/chat/completions$")))
        .respond_with(Script {
            replies,
            calls: AtomicUsize::new(0),
            delay,
        })
        .mount(server)
        .await;
}

/// The scripted pair: the lead assigns, the implementer writes `NOTES.md`.
async fn model(implementer_delay: Duration) -> MockServer {
    let server = MockServer::start().await;
    let assign = json!({"agent_id": "implementer-a", "message_id": "assign-1",
        "body": "Write NOTES.md in your candidate checkout."});
    mount(
        &server,
        "lead",
        vec![
            tool_call("call-lead-1", "hivemind_send_agent", &assign),
            text("Assigned implementer-a; ending my turn."),
        ],
        Duration::ZERO,
    )
    .await;
    let write = json!({"path": "NOTES.md", "content": NOTE});
    mount(
        &server,
        "implementer-a",
        vec![
            tool_call("call-impl-1", "file_write", &write),
            text("Wrote NOTES.md."),
        ],
        implementer_delay,
    )
    .await;
    mount(&server, "runtime", vec![text("ok")], Duration::ZERO).await;
    server
}

struct Dirs {
    _root: tempfile::TempDir,
    run: PathBuf,
    incumbent: PathBuf,
    candidate: PathBuf,
}

fn dirs() -> Dirs {
    let root = tempfile::tempdir().unwrap();
    let incumbent = root.path().join("incumbent");
    let candidate = root.path().join("candidates/implementer-a");
    std::fs::create_dir_all(&incumbent).unwrap();
    std::fs::create_dir_all(&candidate).unwrap();
    std::fs::write(incumbent.join("README.md"), "incumbent\n").unwrap();
    Dirs {
        run: root.path().join("run"),
        incumbent,
        candidate,
        _root: root,
    }
}

fn request(dirs: &Dirs, server_uri: &str, wall: Duration) -> SwarmRequest {
    let package = load_package(&fixture()).unwrap();
    assert_eq!(editing_seats(&package).unwrap(), ["implementer-a"]);
    let base = server_uri.to_owned();
    SwarmRequest {
        package,
        lead: "lead".into(),
        brief: "Leave a note in the candidate.".into(),
        run_dir: dirs.run.clone(),
        incumbent: dirs.incumbent.clone(),
        candidates: BTreeMap::from([("implementer-a".into(), dirs.candidate.clone())]),
        model_base_url: Arc::new(move |seat| format!("{base}/{seat}/v1")),
        model_api_key: MODEL_KEY.into(),
        default_model: "fixture-default".into(),
        temperature: Some(0.0),
        tools: Vec::new(),
        memory: None,
        wall,
        turn: Duration::from_secs(60),
        seat_harnesses: std::collections::BTreeMap::new(),
        harnesses: rsi_ralph_swarm::HarnessInstalls::default(),
    }
}

/// Every file under `dir`, recursively.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found
}

fn assert_no_file_contains(dir: &Path, secret: &str) {
    for file in files(dir) {
        let bytes = std::fs::read(&file).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(secret),
            "{} carries a secret",
            file.display()
        );
    }
}

/// The tool names offered in the first chat request to `seat`.
fn offered(requests: &[Request], seat: &str) -> Vec<String> {
    let path = format!("/{seat}/v1/chat/completions");
    let body: Value = requests
        .iter()
        .find(|request| request.url.path() == path)
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .unwrap();
    body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn the_lead_delegates_and_the_implementer_writes_its_candidate() {
    let _turn = one_swarm_at_a_time();
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(model(Duration::ZERO));
    let dirs = dirs();
    let mut events = Vec::new();
    let outcome = run_swarm(
        request(&dirs, &server.uri(), Duration::from_secs(120)),
        &mut |event| events.push(event),
    )
    .unwrap();

    assert_eq!(outcome.stop, StopReason::Idle);
    assert_eq!(outcome.failed, 0);
    // The lead is read-only; its hive tools must still run. tinyhivemind
    // before e68a560 marks them as acting tools, which OpenHuman's read-only
    // tier refuses.
    assert!(
        events.iter().any(|event| matches!(event,
            SwarmEvent::ToolCall { seat, tool, phase: ToolPhase::Completed, success: Some(true), .. }
                if seat == "lead" && tool == "hivemind_send_agent")),
        "the read-only lead could not message: {events:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dirs.candidate.join("NOTES.md")).unwrap(),
        NOTE
    );
    assert!(!dirs.incumbent.join("NOTES.md").exists());
    assert!(outcome.seats["lead"].turns >= 1);
    assert!(outcome.seats["implementer-a"].turns >= 1);
    assert!(outcome.seats["implementer-a"].input_tokens > 0);

    // The brief, then the lead's direct message to the implementer.
    let messages: Vec<(&str, &str)> = events
        .iter()
        .filter_map(|event| match event {
            SwarmEvent::AgentMessage { from, to, .. } => Some((from.as_str(), to.as_str())),
            _ => None,
        })
        .collect();
    assert!(messages.iter().any(|(_, to)| *to == "lead"), "{messages:?}");
    assert!(
        messages.contains(&("lead", "implementer-a")),
        "{messages:?}"
    );
    assert!(events.iter().any(|event| matches!(event,
        SwarmEvent::ToolCall { seat, tool, phase: ToolPhase::Completed, success: Some(true), .. }
            if seat == "implementer-a" && tool == "file_write")));
    assert!(
        matches!(events.first(), Some(SwarmEvent::SwarmStarted { lead, .. }) if lead == "lead")
    );
    assert!(matches!(
        events.last(),
        Some(SwarmEvent::SwarmFinished {
            stop: StopReason::Idle,
            ..
        })
    ));

    // `events.jsonl` holds the same events, in the documented envelope.
    let log = std::fs::read_to_string(dirs.run.join(EVENTS_FILE)).unwrap();
    let lines: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), events.len());
    assert_eq!(lines[0]["seq"], 0);
    assert_eq!(lines[0]["event"]["kind"], "swarm_started");
    assert!(dirs.run.join(HIVE_DB).exists());

    assert_no_file_contains(&dirs.run, MODEL_KEY);

    // Each seat's prompt carries the hive rules; nobody is offered `wait`.
    let requests = server_runtime.block_on(server.received_requests()).unwrap();
    let lead: Value = requests
        .iter()
        .find(|request| request.url.path() == "/lead/v1/chat/completions")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .unwrap();
    assert!(lead.to_string().contains("END YOUR TURN"));
    for seat in ["lead", "implementer-a"] {
        let offered = offered(&requests, seat);
        assert!(
            offered.iter().any(|tool| tool == "hivemind_send_agent"),
            "{offered:?}"
        );
        assert!(
            !offered
                .iter()
                .any(|tool| tool == "wait" || tool == "wait_loop"),
            "{offered:?}"
        );
    }
    assert!(
        offered(&requests, "implementer-a")
            .iter()
            .any(|tool| tool == "file_write")
    );
    assert!(
        !offered(&requests, "lead")
            .iter()
            .any(|tool| tool == "file_write")
    );
}

#[cfg(feature = "web-search")]
#[test]
fn a_search_key_reaches_only_its_seat_and_no_run_file() {
    const SEARCH_KEY: &str = "AIza-fixture-search-key-5678";
    let _turn = one_swarm_at_a_time();
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(model(Duration::ZERO));
    let dirs = dirs();
    let mut request = request(&dirs, &server.uri(), Duration::from_secs(120));
    request.tools.push(rsi_ralph_swarm::ToolKey {
        capability: rsi_ralph_swarm::WEB_SEARCH.into(),
        provider: "gemini".into(),
        secret: SEARCH_KEY.into(),
        seats: Some(vec!["implementer-a".into()]),
    });
    let mut events = Vec::new();
    let outcome = run_swarm(request, &mut |event| events.push(event)).unwrap();
    assert_eq!(outcome.stop, StopReason::Idle);

    let requests = server_runtime.block_on(server.received_requests()).unwrap();
    let implementer = offered(&requests, "implementer-a");
    assert!(
        implementer.iter().any(|tool| tool == "web_answer_tool"),
        "{implementer:?}"
    );
    let lead = offered(&requests, "lead");
    assert!(
        !lead.iter().any(|tool| tool.starts_with("web_")),
        "{lead:?}"
    );
    assert_no_file_contains(&dirs.run, SEARCH_KEY);
    assert!(!format!("{events:?}").contains(SEARCH_KEY));
}

#[test]
fn the_wall_clock_stops_a_swarm_whose_seat_is_still_working() {
    let _turn = one_swarm_at_a_time();
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(model(Duration::from_secs(30)));
    let dirs = dirs();
    let mut events = Vec::new();
    let outcome = run_swarm(
        request(&dirs, &server.uri(), Duration::from_secs(3)),
        &mut |event| events.push(event),
    )
    .unwrap();

    assert_eq!(outcome.stop, StopReason::WallClock);
    assert!(!dirs.candidate.join("NOTES.md").exists());
    assert!(matches!(
        events.last(),
        Some(SwarmEvent::SwarmFinished {
            stop: StopReason::WallClock,
            ..
        })
    ));
}

#[test]
fn a_swarm_started_right_after_a_wall_clock_stop_still_gets_the_runtime() {
    let _turn = one_swarm_at_a_time();
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(model(Duration::from_secs(30)));
    let stopped_dirs = dirs();
    let stopped = run_swarm(
        request(&stopped_dirs, &server.uri(), Duration::from_secs(3)),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(stopped.stop, StopReason::WallClock);

    // The stopped seat's turn is still winding down inside OpenHuman and
    // holds its process-wide runtime slot for a moment. The next swarm, as
    // the next epoch of a loop would, must wait for it rather than fail.
    // A zero turn wall is refused only once the runtime is built.
    let next_dirs = dirs();
    let mut next = request(&next_dirs, "http://127.0.0.1:9", Duration::from_secs(1));
    next.turn = Duration::ZERO;
    let error = run_swarm(next, &mut |_| {}).unwrap_err();
    assert!(
        matches!(error, rsi_ralph_swarm::Error::Adapter(_)),
        "{error:?}"
    );
}

#[test]
fn a_lead_outside_the_package_is_refused_before_anything_starts() {
    let _turn = one_swarm_at_a_time();
    let dirs = dirs();
    let mut request = request(&dirs, "http://127.0.0.1:9", Duration::from_secs(1));
    request.lead = "nobody".into();
    let error = run_swarm(request, &mut |_| {}).unwrap_err();
    assert!(matches!(error, rsi_ralph_swarm::Error::UnknownLead(ref lead) if lead == "nobody"));
    assert!(!dirs.run.exists());
}

#[test]
fn run_failures_surface_as_typed_errors_without_the_model_key() {
    let _turn = one_swarm_at_a_time();
    // A zero turn wall is refused by the hive adapter.
    let zero_dirs = dirs();
    let mut zero_turn = request(&zero_dirs, "http://127.0.0.1:9", Duration::from_secs(1));
    zero_turn.turn = Duration::ZERO;
    let error = run_swarm(zero_turn, &mut |_| {}).unwrap_err();
    assert!(
        matches!(error, rsi_ralph_swarm::Error::Adapter(_)),
        "{error:?}"
    );

    // A coordinator database that cannot be opened.
    let db_dirs = dirs();
    std::fs::create_dir_all(db_dirs.run.join(HIVE_DB)).unwrap();
    let error = run_swarm(
        request(&db_dirs, "http://127.0.0.1:9", Duration::from_secs(1)),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(error, rsi_ralph_swarm::Error::Coordinator(_)),
        "{error:?}"
    );

    // A seat id OpenHuman reserves for its own agents.
    let reserved_dirs = dirs();
    let mut reserved = request(&reserved_dirs, "http://127.0.0.1:9", Duration::from_secs(1));
    let hive = reserved.package.get_mut("hive.json").unwrap();
    *hive = hive.replace("\"implementer-a\"", "\"orchestrator\"");
    let candidate = reserved.candidates.remove("implementer-a").unwrap();
    reserved.candidates.insert("orchestrator".into(), candidate);
    let error = run_swarm(reserved, &mut |_| {}).unwrap_err();
    assert!(
        matches!(error, rsi_ralph_swarm::Error::Agent { ref seat, .. } if seat == "orchestrator"),
        "{error:?}"
    );
    assert!(!format!("{error:?}").contains(MODEL_KEY));

    // A run directory that is a file.
    let file_dirs = dirs();
    std::fs::write(&file_dirs.run, "not a directory").unwrap();
    let error = run_swarm(
        request(&file_dirs, "http://127.0.0.1:9", Duration::from_secs(1)),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(error, rsi_ralph_swarm::Error::RunDir { .. }),
        "{error:?}"
    );
}

/// The completion cap on every chat request to `seat`, under either spelling.
fn completion_caps(requests: &[Request], seat: &str) -> Vec<Option<u64>> {
    let path = format!("/{seat}/v1/chat/completions");
    requests
        .iter()
        .filter(|request| request.url.path() == path)
        .map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["max_tokens"]
                .as_u64()
                .or_else(|| body["max_completion_tokens"].as_u64())
        })
        .collect()
}

#[test]
fn a_seat_asks_for_the_completion_cap_its_hive_model_declares() {
    let _turn = one_swarm_at_a_time();
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(model(Duration::ZERO));
    let dirs = dirs();
    let mut request = request(&dirs, &server.uri(), Duration::from_secs(120));
    let mut manifest: Value = serde_json::from_str(&request.package["hive.json"]).unwrap();
    // Above OpenHuman's own per-turn cap of 16,384, which a seat used to send
    // whatever its model declared.
    manifest["models"][0]["max_tokens"] = json!(32_768);
    request
        .package
        .insert("hive.json".into(), manifest.to_string());
    let outcome = run_swarm(request, &mut |_| {}).unwrap();
    assert_eq!(outcome.stop, StopReason::Idle);

    let requests = server_runtime.block_on(server.received_requests()).unwrap();
    let lead = completion_caps(&requests, "lead");
    assert!(
        !lead.is_empty() && lead.iter().all(|cap| *cap == Some(32_768)),
        "{lead:?}"
    );
}

/// The pair script with shell calls: the read-only lead lists its incumbent,
/// tries (and is refused) a write, then assigns; the implementer writes a
/// file through the shell.
async fn shell_model() -> MockServer {
    let server = MockServer::start().await;
    let assign = json!({"agent_id": "implementer-a", "message_id": "assign-1",
        "body": "Write SHELL.md in your candidate checkout."});
    mount(
        &server,
        "lead",
        vec![
            tool_call("call-lead-1", "shell", &json!({"command": "ls"})),
            tool_call("call-lead-2", "shell", &json!({"command": "touch LEAD.md"})),
            tool_call("call-lead-3", "hivemind_send_agent", &assign),
            text("Assigned implementer-a; ending my turn."),
        ],
        Duration::ZERO,
    )
    .await;
    let write = json!({"command": "printf 'written by shell\\n' > SHELL.md"});
    mount(
        &server,
        "implementer-a",
        vec![
            tool_call("call-impl-1", "shell", &write),
            text("Wrote SHELL.md."),
        ],
        Duration::ZERO,
    )
    .await;
    mount(&server, "runtime", vec![text("ok")], Duration::ZERO).await;
    server
}

#[test]
fn seat_shell_calls_run_under_the_seats_access() {
    let _turn = one_swarm_at_a_time();
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(shell_model());
    let dirs = dirs();
    let mut request = request(&dirs, &server.uri(), Duration::from_secs(120));
    let hive = request.package.get_mut("hive.json").unwrap();
    *hive = hive
        .replace(r#"["file_read"]"#, r#"["file_read", "shell"]"#)
        .replace(
            r#"["file_read", "file_write"]"#,
            r#"["file_read", "file_write", "shell"]"#,
        );
    let mut events = Vec::new();
    let outcome = run_swarm(request, &mut |event| events.push(event)).unwrap();

    // A shell call that cannot be authorized used to fail the whole turn
    // ("tool authorization preparation failed"), so no seat ran a command.
    assert_eq!(outcome.failed, 0, "{events:?}");
    for seat in ["lead", "implementer-a"] {
        assert!(
            events.iter().any(|event| matches!(event,
                SwarmEvent::ToolCall { seat: s, tool, phase: ToolPhase::Completed, success: Some(true), .. }
                    if s == seat && tool == "shell")),
            "{seat}'s shell call did not run: {events:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dirs.candidate.join("SHELL.md")).unwrap(),
        "written by shell\n"
    );
    assert!(!dirs.incumbent.join("SHELL.md").exists());
    // The read-only lead may run Read-class commands only.
    assert!(
        events.iter().any(|event| matches!(event,
            SwarmEvent::ToolCall { seat, tool, phase: ToolPhase::Completed, success: Some(false), .. }
                if seat == "lead" && tool == "shell")),
        "the read-only lead's write was not refused: {events:?}"
    );
    assert!(!dirs.incumbent.join("LEAD.md").exists());
}

/// The lead assigns; the implementer calls the package's `note` program.
async fn program_model() -> MockServer {
    let server = MockServer::start().await;
    let assign = json!({"agent_id": "implementer-a", "message_id": "assign-1",
        "body": "Leave a note with the note tool."});
    mount(
        &server,
        "lead",
        vec![
            tool_call("call-lead-1", "hivemind_send_agent", &assign),
            text("Assigned implementer-a; ending my turn."),
        ],
        Duration::ZERO,
    )
    .await;
    mount(
        &server,
        "implementer-a",
        vec![
            tool_call("call-impl-1", "note", &json!({"text": "from a program"})),
            text("Left a note."),
        ],
        Duration::ZERO,
    )
    .await;
    mount(&server, "runtime", vec![text("ok")], Duration::ZERO).await;
    server
}

#[test]
fn a_seat_calls_its_executable_tool_in_its_candidate_checkout() {
    let _turn = one_swarm_at_a_time();
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(program_model());
    let dirs = dirs();
    let mut request = request(&dirs, &server.uri(), Duration::from_secs(120));
    let mut manifest: Value = serde_json::from_str(&request.package["hive.json"]).unwrap();
    // The program writes its argument object, then the seat it ran for.
    manifest["tools"] = json!([{
        "id": "note",
        "description": "Leaves a note in the working directory",
        "command": ["sh", "-c", "cat > note.json; printf '%s' \"$THM_SEAT\" > seat.txt"],
        "args": {"type": "object", "properties": {"text": {"type": "string"}},
                 "required": ["text"]},
        "side_effects": "write"
    }]);
    manifest["toolpacks"] = json!([{"id": "notes", "tools": ["note"]}]);
    manifest["seats"][1]["toolpacks"] = json!(["notes"]);
    request
        .package
        .insert("hive.json".into(), manifest.to_string());
    let mut events = Vec::new();
    let outcome = run_swarm(request, &mut |event| events.push(event)).unwrap();

    assert_eq!(outcome.failed, 0, "{events:?}");
    assert!(
        events.iter().any(|event| matches!(event,
            SwarmEvent::ToolCall { seat, tool, phase: ToolPhase::Completed, success: Some(true), .. }
                if seat == "implementer-a" && tool == "note")),
        "the note tool did not run: {events:?}"
    );
    let note: Value =
        serde_json::from_str(&std::fs::read_to_string(dirs.candidate.join("note.json")).unwrap())
            .unwrap();
    assert_eq!(note, json!({"text": "from a program"}));
    assert_eq!(
        std::fs::read_to_string(dirs.candidate.join("seat.txt")).unwrap(),
        "implementer-a"
    );
    assert!(!dirs.incumbent.join("note.json").exists());

    let requests = server_runtime.block_on(server.received_requests()).unwrap();
    assert!(offered(&requests, "implementer-a").contains(&"note".to_owned()));
    assert!(!offered(&requests, "lead").contains(&"note".to_owned()));
}

#[test]
fn a_process_seat_that_cannot_start_fails_the_run_and_leaves_nothing() {
    let _turn = one_swarm_at_a_time();
    let dirs = dirs();
    let mut request = request(&dirs, "http://127.0.0.1:9", Duration::from_secs(5));
    request.seat_harnesses = BTreeMap::from([(
        "implementer-a".to_owned(),
        rsi_ralph_swarm::HarnessKind::Codex,
    )]);
    let mut events = Vec::new();
    let error = run_swarm(request, &mut |event| events.push(event)).unwrap_err();
    // On unix the harness is not installed; elsewhere no process harness
    // can start at all.
    #[cfg(unix)]
    let refused = matches!(error, rsi_ralph_swarm::Error::Harness(_));
    #[cfg(not(unix))]
    let refused = matches!(error, rsi_ralph_swarm::Error::HarnessPlatform(_));
    assert!(refused, "{error:?}");
    // Refused before any process started or any desk opened.
    assert!(!dirs.run.join(rsi_ralph_swarm::HARNESS_DIR).exists());
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SwarmEvent::SwarmStarted { .. })),
        "{events:?}"
    );
}
