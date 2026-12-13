//! E2E fixture with a mock OpenAI-compatible provider (acceptance §11.2).
//!
//! Full flow against the real orchestrator + real `factory-agent` binary
//! (local container mode): ticket → override-skip → approve → Ready →
//! Dev edits the worktree → QA verifies → Done (merged).
//! Then: secret planted in worktree → run blocked, provider never sees it.
//! Then: QA always fails → fix rounds exhausted → Blocked, worktree kept.
//!
//! Skips cleanly when git or the factory-agent binary is unavailable
//! (run `cargo test --workspace` so the binary is built).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Default)]
struct MockState {
    qa_pass: AtomicBool,
    secret_mode: AtomicBool,
    bodies: Mutex<Vec<String>>,
}

impl MockState {
    fn saw_secret(&self) -> bool {
        self.bodies.lock().unwrap().iter().any(|b| b.contains("sk-live-"))
    }
    fn qa_bodies(&self) -> usize {
        self.bodies.lock().unwrap().iter().filter(|b| b.contains("QA agent")).count()
    }
}

fn tool_call_response(model: &str, name: &str, arguments: Value) -> String {
    let body = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_mock_1",
                    "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 42, "completion_tokens": 17, "total_tokens": 59}
    });
    body.to_string()
}

fn scripted_reply(state: &MockState, body: &Value) -> String {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("mock-model").to_string();
    let messages = body.get("messages").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let system = messages.first()
        .and_then(|m| m.get("content")).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let has_tool_result = messages.iter().any(|m| m.get("role").and_then(|v| v.as_str()) == Some("tool"));
    if system.contains("QA agent") {
        let passed = state.qa_pass.load(Ordering::SeqCst);
        return tool_call_response(&model, "submit_report", json!({
            "passed": passed,
            "report": if passed { "criterion verified" } else { "criterion NOT verified" },
            "criteria": [{"criterion": "hello.txt exists with greeting", "passed": passed, "evidence": "mock read hello.txt"}]
        }));
    }
    // Dev (or fix-loop Dev).
    if state.secret_mode.load(Ordering::SeqCst) && !has_tool_result {
        return tool_call_response(&model, "read_file", json!({"path": "notes.txt"}));
    }
    if !has_tool_result {
        return tool_call_response(&model, "write_file", json!({
            "path": "hello.txt",
            "content": "hello from dev\n"
        }));
    }
    tool_call_response(&model, "kanban_handoff", json!({"summary": "implemented hello.txt"}))
}

async fn spawn_mock_provider(state: Arc<MockState>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { continue };
            let state = state.clone();
            tokio::spawn(async move {
                // Read headers then exact content-length body.
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 8192];
                let header_end = loop {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        }
                    }
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
                let clen: usize = headers.lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                while buf.len() < header_end + clen {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let body_text = String::from_utf8_lossy(&buf[header_end..header_end + clen.min(buf.len() - header_end)]).to_string();
                state.bodies.lock().unwrap().push(body_text.clone());
                let parsed: Value = serde_json::from_str(&body_text).unwrap_or(json!({}));
                let reply = scripted_reply(&state, &parsed);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    reply.len(), reply
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    addr
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn git_available() -> bool {
    std::process::Command::new("git").arg("--version").stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

fn agent_bin() -> Option<PathBuf> {
    // Test exe may live in target/debug/deps/ or target/debug/build/<pkg>/<hash>/out/;
    // walk ancestors looking for a sibling debug dir holding factory-agent[.exe].
    let exe = std::env::current_exe().ok()?;
    if let Ok(explicit) = std::env::var("FACTORY_AGENT_BIN") {
        let p = PathBuf::from(explicit);
        if p.exists() {
            return Some(p);
        }
    }
    let mut dir = exe.parent()?.to_path_buf();
    loop {
        for cand in [
            dir.join("factory-agent.exe"),
            dir.join("factory-agent"),
            dir.join("debug/factory-agent.exe"),
            dir.join("debug/factory-agent"),
        ] {
            if cand.is_file() {
                return Some(cand);
            }
        }
        dir = dir.parent()?.to_path_buf();
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args).current_dir(dir)
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
        .status().expect("git");
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

fn init_repo() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("factory-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    run_git(&dir, &["init", "-q"]);
    run_git(&dir, &["config", "user.email", "e2e@factory.local"]);
    run_git(&dir, &["config", "user.name", "factory e2e"]);
    std::fs::write(dir.join("README.md"), "# fixture repo\n").unwrap();
    run_git(&dir, &["add", "-A"]);
    run_git(&dir, &["commit", "-qm", "initial"]);
    dir
}

async fn api(client: &reqwest::Client, method: reqwest::Method, url: &str, body: Option<Value>) -> Value {
    let mut rb = client.request(method, url);
    if let Some(b) = body {
        rb = rb.json(&b);
    }
    let resp = rb.send().await.unwrap_or_else(|e| panic!("{url}: {e}"));
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    assert!(status.is_success(), "{url} -> {status}: {text}");
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

async fn get_stage(client: &reqwest::Client, base: &str, id: &str) -> String {
    let t = api(client, reqwest::Method::GET, &format!("{base}/api/tickets/{id}"), None).await;
    t.get("stage").and_then(|v| v.as_str()).unwrap_or("?").to_string()
}

async fn wait_stage(client: &reqwest::Client, base: &str, id: &str, want: &[&str], secs: u64) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let stage = get_stage(client, base, id).await;
        if want.iter().any(|w| stage.eq_ignore_ascii_case(w)) {
            return stage;
        }
        if tokio::time::Instant::now() >= deadline {
            let events = api(client, reqwest::Method::GET, &format!("{base}/api/tickets/{id}/events"), None).await;
            let msgs: Vec<String> = events.as_array().map(|a| a.iter().filter_map(|e| e.get("message").and_then(|v| v.as_str()).map(|s| s.to_string())).collect()).unwrap_or_default();
            panic!("ticket {id} stuck at '{stage}', wanted {want:?}\nevents:\n{}", msgs.join("\n"));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn create_ticket(client: &reqwest::Client, base: &str, project_id: &str, title: &str) -> String {
    let t = api(client, reqwest::Method::POST, &format!("{base}/api/tickets"), Some(json!({
        "title": title,
        "project_id": project_id,
        "description": "add a greeting file",
        "size": "S",
        "priority": "Normal",
        "constraints": "keep the diff scoped",
        "acceptance_criteria": ["hello.txt exists with greeting"]
    }))).await;
    t.get("id").and_then(|v| v.as_str()).expect("ticket id").to_string()
}

async fn make_ready(client: &reqwest::Client, base: &str, id: &str, approve: bool) {
    api(client, reqwest::Method::POST, &format!("{base}/api/tickets/{id}/override-skip"),
        // The PM decides skip requests: the case must be substantive.
        Some(json!({"reason": "trivial e2e fixture: single greeting file, criteria verified by the test itself"}))).await;
    if approve {
        api(client, reqwest::Method::POST, &format!("{base}/api/tickets/{id}/approve-design"), None).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_mock_provider_full_flow() {
    if !git_available() {
        eprintln!("skipping e2e: git not on PATH");
        return;
    }
    let resolved_mode = factory_orchestrator::podman::ContainerMode::from_env().resolve().await;
    let agent = agent_bin();
    if agent.is_none()
        && resolved_mode != factory_orchestrator::podman::ContainerMode::Podman
    {
        eprintln!("skipping e2e: factory-agent binary not built (run cargo test --workspace)");
        return;
    }
    if resolved_mode == factory_orchestrator::podman::ContainerMode::Podman {
        eprintln!("e2e: agents run in real Podman containers (base image provides factory-agent)");
    }
    let repo = init_repo();
    let home = std::env::temp_dir().join(format!("factory-e2e-home-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();

    let mock_state = Arc::new(MockState { qa_pass: AtomicBool::new(true), ..Default::default() });
    let mock_addr = spawn_mock_provider(mock_state.clone()).await;

    let port = free_port();
    let base = format!("http://127.0.0.1:{port}");
    let config = factory_orchestrator::Config {
        bind: format!("127.0.0.1:{port}").parse().unwrap(),
        db_path: home.join("factory.redb"),
        keys_path: home.join("router-keys.json"),
        // Honor FACTORY_CONTAINER_MODE: `podman` runs the full flow in real
        // ephemeral containers (needs localhost/agent-factory-base:v1 built,
        // see scripts/build-images.sh); unset/auto falls back to local
        // subprocesses where Podman is absent.
        container_mode: factory_orchestrator::podman::ContainerMode::from_env(),
        agent_bin: agent.unwrap_or_default(),
        access_token: None,
        concurrency: 1,
    };
    let state = factory_orchestrator::bootstrap(config).expect("bootstrap");
    // serve()'s error type is not Send, so run it on a dedicated thread runtime.
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _ = rt.block_on(factory_orchestrator::server::serve(state));
    });

    let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    // Wait for health.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if client.get(format!("{base}/health")).send().await.map(|r| r.status().is_success()).unwrap_or(false) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "orchestrator did not come up");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Project + mock account + dev/qa agents.
    let project = api(&client, reqwest::Method::POST, &format!("{base}/api/projects"), Some(json!({
        "name": "fixture",
        "path": repo.to_string_lossy(),
        "image": "",
        "test_command": "",
        "lint_command": ""
    }))).await;
    let project_id = project.get("id").and_then(|v| v.as_str()).unwrap().to_string();
    api(&client, reqwest::Method::POST, &format!("{base}/api/router/accounts"), Some(json!({
        "name": "mock-provider",
        "endpoint": format!("http://{mock_addr}"),
        "api_key": "mock-key",
        "models": ["mock-model"]
    }))).await;
    for (name, role) in [("dev-alice", "dev"), ("qa-bob", "qa")] {
        api(&client, reqwest::Method::POST, &format!("{base}/api/agents"), Some(json!({
            "name": name, "role": role, "project_id": project_id
        }))).await;
    }

    // ── Phase 1: happy path ticket → Ready → Dev edits → QA verifies → Done.
    let t1 = create_ticket(&client, &base, &project_id, "greeting file").await;
    make_ready(&client, &base, &t1, true).await;
    let s1 = wait_stage(&client, &base, &t1, &["Done"], 180).await;
    assert_eq!(s1.to_ascii_lowercase(), "done");
    // Finished work lands on the project's integration branch (the
    // DeployConfig default, "dev"), never straight on the repo's
    // current branch — and the human's checkout is not switched.
    let hello = repo.join("hello.txt");
    assert!(!hello.exists(), "main working tree must not receive agent work directly");
    let on_dev = std::process::Command::new("git")
        .args(["-C", &repo.display().to_string(), "show", "dev:hello.txt"])
        .output()
        .expect("git show runs");
    assert!(
        on_dev.status.success(),
        "merged hello.txt missing on dev after Done: {}",
        String::from_utf8_lossy(&on_dev.stderr)
    );
    assert!(String::from_utf8_lossy(&on_dev.stdout).contains("hello from dev"));

    // ── Phase 2: secret planted in worktree → blocked, provider never sees it.
    let t2 = create_ticket(&client, &base, &project_id, "secret trap").await;
    make_ready(&client, &base, &t2, false).await; // DesignPending; not ready yet
    let wt2 = factory_orchestrator::gitdrv::ensure_worktree(&repo, &t2).expect("worktree2");
    std::fs::write(wt2.join("notes.txt"), "API_KEY=sk-live-1234567890abcdef\n").unwrap();
    mock_state.secret_mode.store(true, Ordering::SeqCst);
    api(&client, reqwest::Method::POST, &format!("{base}/api/tickets/{t2}/approve-design"), None).await;
    let s2 = wait_stage(&client, &base, &t2, &["Blocked"], 180).await;
    assert_eq!(s2.to_ascii_lowercase(), "blocked");
    assert!(wt2.exists(), "blocked worktree must be preserved");
    assert!(!mock_state.saw_secret(), "provider received a body containing the planted secret");
    mock_state.secret_mode.store(false, Ordering::SeqCst);

    // ── Phase 3: QA always fails → fix rounds exhausted → Blocked (preserved).
    mock_state.qa_pass.store(false, Ordering::SeqCst);
    let qa_before = mock_state.qa_bodies();
    let t3 = create_ticket(&client, &base, &project_id, "always failing qa").await;
    make_ready(&client, &base, &t3, true).await;
    let s3 = wait_stage(&client, &base, &t3, &["Blocked"], 240).await;
    assert_eq!(s3.to_ascii_lowercase(), "blocked");
    let wt3 = factory_orchestrator::gitdrv::worktree_path(&repo, &t3);
    assert!(wt3.exists(), "loop-cap worktree must be preserved");
    assert!(mock_state.qa_bodies() > qa_before, "QA should have been consulted");

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&home);
}

#[allow(dead_code)]
fn _unused(_: &HashMap<String, String>) {}
