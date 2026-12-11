//! factory-agent: the in-container LLM think–act loop (spec §5).
//!
//! Runs inside an ephemeral Podman container (or as a local subprocess in
//! dev/no-Podman mode). Talks to the orchestrator only:
//!   - GET  /api/tickets/{id}                 (ticket + criteria)
//!   - POST /v1/chat/completions              (via factory-router proxy)
//!   - POST /api/runs/{run}/progress|comment|block|handoff  (kanban tools)
//!
//! Safety properties enforced here, before any model sees anything:
//!   - secret-file denylist on read/write (`.env`, keys, credentials…)
//!   - per-role tool allowlists (QA can never write code; Designer never
//!     writes the worktree; Dev writes only its worktree)
//!   - bash allowlist (profile test/lint commands + read-only git)
//!   - size-tiered step cap + no-progress loop detection -> Blocked
//!
//! A run token (capability-scoped, issued by the orchestrator) is the only
//! credential this process holds. No provider keys ever enter the container.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use factory_domain::secrets;

// ─────────────────────────── configuration ───────────────────────────

#[derive(Clone, Debug)]
struct Config {
    role: String,
    ticket_id: String,
    run_id: String,
    worktree: PathBuf,
    api_base: String,
    token: String,
    max_steps: usize,
    test_command: String,
    lint_command: String,
    human_notes: String,
    prompt_override: String,
    skills: String,
    ticket_history: String,
    experiences: String,
}

fn parse_args() -> Result<Config, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let get = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());

    let role = get("--role")
        .or_else(|| env("FACTORY_ROLE"))
        .ok_or("missing --role")?;
    let ticket_id = get("--ticket-id")
        .or_else(|| env("FACTORY_TICKET_ID"))
        .ok_or("missing --ticket-id")?;
    let run_id = get("--run-id")
        .or_else(|| env("FACTORY_RUN_ID"))
        .unwrap_or_default();
    let worktree = get("--worktree")
        .or_else(|| env("FACTORY_WORKTREE"))
        .unwrap_or_else(|| ".".into());
    let api_base = get("--api")
        .or_else(|| env("FACTORY_API_URL"))
        .unwrap_or_else(|| "http://127.0.0.1:4319".into());
    let token = get("--token")
        .or_else(|| env("FACTORY_RUN_TOKEN"))
        .ok_or("missing --token (run tokens are the only credential agents hold)")?;
    let max_steps: usize = get("--max-steps")
        .or_else(|| env("FACTORY_MAX_STEPS"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(12);

    Ok(Config {
        role,
        ticket_id,
        run_id,
        worktree: PathBuf::from(worktree),
        api_base: api_base.trim_end_matches('/').to_string(),
        token,
        max_steps,
        test_command: env("FACTORY_TEST_COMMAND").unwrap_or_default(),
        lint_command: env("FACTORY_LINT_COMMAND").unwrap_or_default(),
        human_notes: env("FACTORY_HUMAN_NOTES").unwrap_or_default(),
        prompt_override: env("FACTORY_PROMPT_OVERRIDE").unwrap_or_default(),
        skills: env("FACTORY_SKILLS").unwrap_or_default(),
        ticket_history: env("FACTORY_TICKET_HISTORY").unwrap_or_default(),
        experiences: env("FACTORY_EXPERIENCES").unwrap_or_default(),
    })
}

// ─────────────────────────── role tool allowlists ───────────────────────────

fn tools_for_role(role: &str) -> Vec<&'static str> {
    match role {
        "dev" => vec![
            "list_files", "read_file", "write_file", "edit_file", "bash",
            "kanban_progress", "kanban_comment", "kanban_block", "kanban_handoff",
            "kanban_attach_image", "kanban_fetch_image", "remember", "forget",
        ],
        "qa" => vec![
            "list_files", "read_file", "bash", "submit_report",
            "kanban_progress", "kanban_comment", "kanban_block", "kanban_handoff",
            "kanban_attach_image", "kanban_fetch_image", "remember", "forget",
        ],
        "designer" => vec![
            "list_files", "read_file", "submit_design",
            "kanban_progress", "kanban_comment", "kanban_block",
            "kanban_attach_image", "kanban_fetch_image", "remember", "forget",
        ],
        "devops" => vec![
            "list_files", "read_file", "bash", "submit_profile",
            "kanban_progress", "kanban_comment", "kanban_block", "remember", "forget",
        ],
        "hr" => vec![
            "list_files", "read_file", "propose_prompt",
            "kanban_progress", "kanban_comment", "kanban_block", "remember", "forget",
        ],
        _ => vec!["kanban_progress", "kanban_comment", "kanban_block"],
    }
}

fn tool_schemas(role: &str) -> Vec<Value> {
    let allowed: HashSet<&str> = tools_for_role(role).into_iter().collect();
    let schemas: Vec<Value> = vec![
        json!({"type":"function","function":{"name":"list_files","description":"List files in the worktree (relative path, optional).","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":[]}}}),
        json!({"type":"function","function":{"name":"read_file","description":"Read a worktree file. Secret files (.env, keys) are refused.","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}),
        json!({"type":"function","function":{"name":"write_file","description":"Write a file inside the worktree. Dev role only.","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}}),
        json!({"type":"function","function":{"name":"edit_file","description":"Replace text in a worktree file. Dev role only.","parameters":{"type":"object","properties":{"path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["path","old_text","new_text"]}}}),
        json!({"type":"function","function":{"name":"bash","description":"Run an allowlisted command (profile test/lint, or read-only git).","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}}),
        json!({"type":"function","function":{"name":"kanban_progress","description":"Report progress to the board (current action).","parameters":{"type":"object","properties":{"message":{"type":"string"}},"required":["message"]}}}),
        json!({"type":"function","function":{"name":"kanban_comment","description":"Post a comment on the ticket.","parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}}),
        json!({"type":"function","function":{"name":"kanban_attach_image","description":"Attach an image file from the worktree to the ticket chat (e.g. QA screenshot proof-of-work, a rendered mock). PNG/JPEG/GIF/WebP, max 4 MiB.","parameters":{"type":"object","properties":{"path":{"type":"string"},"caption":{"type":"string"}},"required":["path"]}}}),
        json!({"type":"function","function":{"name":"kanban_fetch_image","description":"Download an image attached to the ticket chat (listed in the ticket history as [image: id], e.g. the human's example mockup) into the worktree and return its path.","parameters":{"type":"object","properties":{"image_id":{"type":"string"}},"required":["image_id"]}}}),
        json!({"type":"function","function":{"name":"kanban_block","description":"Stop and block the ticket with a reason.","parameters":{"type":"object","properties":{"reason":{"type":"string"}},"required":["reason"]}}}),
        json!({"type":"function","function":{"name":"kanban_handoff","description":"Hand off: Dev submits work for QA; QA submits verification.","parameters":{"type":"object","properties":{"summary":{"type":"string"},"passed":{"type":"boolean"}},"required":["summary"]}}}),
        json!({"type":"function","function":{"name":"submit_report","description":"QA: submit per-criterion verification report with evidence.","parameters":{"type":"object","properties":{"passed":{"type":"boolean"},"report":{"type":"string"},"criteria":{"type":"array","items":{"type":"object","properties":{"criterion":{"type":"string"},"passed":{"type":"boolean"},"evidence":{"type":"string"}},"required":["criterion","passed","evidence"]}}},"required":["passed","report"]}}}),
        json!({"type":"function","function":{"name":"submit_design","description":"Designer: submit the versioned design spec for human approval.","parameters":{"type":"object","properties":{"kind":{"type":"string","enum":["full","lightweight","skipped"]},"summary":{"type":"string"},"decisions":{"type":"array","items":{"type":"string"}},"api_notes":{"type":"string"},"visual_mock":{"type":"string"}},"required":["kind","summary"]}}}),
        json!({"type":"function","function":{"name":"submit_profile","description":"DevOps: propose the initial project profile (human confirms).","parameters":{"type":"object","properties":{"image":{"type":"string"},"test_command":{"type":"string"},"lint_command":{"type":"string"}},"required":["image","test_command"]}}}),
        json!({"type":"function","function":{"name":"propose_prompt","description":"HR: propose a versioned prompt/persona rewrite (human approves).","parameters":{"type":"object","properties":{"role":{"type":"string"},"content":{"type":"string"}},"required":["role","content"]}}}),
        json!({"type":"function","function":{"name":"remember","description":"Save a lesson to your personal notebook for future tickets (undocumented library bug, codebase quirk, workaround, personal technique/flare). Your notebook is capped — keep entries short, sharp, and worth keeping; forget stale ones. The human can see and edit everything you save.","parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}}),
        json!({"type":"function","function":{"name":"forget","description":"Remove a stale/wrong note from your personal notebook by its id (ids are shown in brackets in your injected notes).","parameters":{"type":"object","properties":{"experience_id":{"type":"string"}},"required":["experience_id"]}}}),
    ];
    schemas
        .into_iter()
        .filter(|s| {
            s.pointer("/function/name")
                .and_then(|v| v.as_str())
                .map(|n| allowed.contains(n))
                .unwrap_or(false)
        })
        .collect()
}

fn system_prompt(cfg: &Config, ticket: &Value) -> String {
    let role_blurb = match cfg.role.as_str() {
        "dev" => "You are a Dev agent. Implement the ticket in the worktree. Write/edit files, run the test command, then call kanban_handoff with a summary. Never read .env or key files. Images the human attached are listed in the ticket history as [image: id] — download them with kanban_fetch_image; share proof-of-work with kanban_attach_image.",
        "qa" => "You are a QA agent, independent from Dev. Verify EACH acceptance criterion with evidence (run the test command, read files). You must never write code. Attach screenshots or rendered output as proof-of-work with kanban_attach_image. Finish by calling submit_report with per-criterion results.",
        "designer" => "You are a Designer agent. Produce a testable design spec and call submit_design. Do not write code files. Fetch the human's example images with kanban_fetch_image and attach your mock/visual proof with kanban_attach_image.",
        "devops" => "You are a DevOps agent. Inspect the repo shape and call submit_profile with the stack image and test/lint commands.",
        "hr" => "You are the HR reviewer. Analyse agent performance notes and call propose_prompt only with evidence-based rewrites.",
        _ => "You are an agent. Use kanban tools to report progress.",
    };
    let criteria = ticket
        .get("acceptance_criteria")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mut notes = String::new();
    if !cfg.human_notes.trim().is_empty() {
        notes = format!("\nHuman steering note (inject once, then continue under the same budgets):\n{}\n", cfg.human_notes);
    }
    if !cfg.prompt_override.trim().is_empty() {
        notes.push_str(&format!("\nApproved persona override (HR proposal, human-approved):\n{}\n", cfg.prompt_override));
    }
    if !cfg.skills.trim().is_empty() {
        notes.push_str(&format!("\n{}\n", cfg.skills.trim()));
    }
    if !cfg.experiences.trim().is_empty() {
        notes.push_str(&format!("\n{}\n", cfg.experiences.trim()));
    }
    // Shared ticket chat (spec §4): everyone works from the same thread.
    if !cfg.ticket_history.trim().is_empty() {
        notes.push_str(&format!("\n{}\n", cfg.ticket_history.trim()));
    }
    format!(
        "{role_blurb}\nTicket: {}\n{}: {}\nDescription: {}\nConstraints: {}\nNon-goals: {}\nAcceptance criteria (verify each, with evidence): {}\nWorktree: {}\nBudget: {} steps max.{notes}",
        ticket.get("id").and_then(|v| v.as_str()).unwrap_or(&cfg.ticket_id),
        "ID",
        ticket.get("title").and_then(|v| v.as_str()).unwrap_or(""),
        ticket.get("description").and_then(|v| v.as_str()).unwrap_or(""),
        ticket.get("constraints").and_then(|v| v.as_str()).unwrap_or(""),
        ticket.get("non_goals").and_then(|v| v.as_str()).unwrap_or(""),
        criteria,
        cfg.worktree.display(),
        cfg.max_steps,
    )
}

// ─────────────────────────── API client ───────────────────────────

struct Client {
    http: reqwest::Client,
    cfg: Config,
}

impl Client {
    fn new(cfg: Config) -> Self {
        Client {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(180))
                .build()
                .unwrap_or_default(),
            cfg,
        }
    }

    async fn get_ticket(&self) -> Result<Value, String> {
        let url = format!("{}/api/tickets/{}", self.cfg.api_base, self.cfg.ticket_id);
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.cfg.token)
            .send()
            .await
            .map_err(|e| format!("fetch ticket failed: {e}"))?;
        let text = resp.text().await.map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| format!("ticket json: {e}"))
    }

    async fn chat(&self, messages: &[Value], tools: &[Value]) -> Result<Value, String> {
        let url = format!("{}/v1/chat/completions", self.cfg.api_base);
        let body = json!({
            "messages": messages,
            "tools": tools,
            "tool_choice": "auto",
        });
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("chat transport: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("chat failed ({status}): {text}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("chat json: {e}"))
    }

    /// Steering control channel (spec §8): pause takes effect at the next
    /// step boundary; a pending human note is delivered exactly once.
    async fn control(&self) -> Result<Value, String> {
        let url = format!("{}/api/runs/{}/control", self.cfg.api_base, self.cfg.run_id);
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.cfg.token)
            .send()
            .await
            .map_err(|e| format!("control: {e}"))?;
        let text = resp.text().await.map_err(|e| e.to_string())?;
        Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({})))
    }

    async fn post_run(&self, suffix: &str, body: Value) -> Result<Value, String> {
        let url = format!("{}/api/runs/{}/{}", self.cfg.api_base, self.cfg.run_id, suffix);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("post {suffix}: {e}"))?;
        let text = resp.text().await.map_err(|e| e.to_string())?;
        Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text})))
    }

    /// Attach a worktree image to the ticket chat (proof-of-work).
    async fn attach_image(&self, cfg: &Config, path: &str, caption: &str) -> Result<String, String> {
        if secrets::is_secret_file(path) {
            return Err("refusing to attach a secret/credential file".into());
        }
        let full = resolve_in_worktree(&cfg.worktree, path)?;
        let bytes = std::fs::read(&full).map_err(|e| format!("read image: {e}"))?;
        if bytes.is_empty() {
            return Err("image file is empty".into());
        }
        if bytes.len() > 4 * 1024 * 1024 {
            return Err("image exceeds the 4 MiB chat limit".into());
        }
        let file_name = full
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "image.png".into());
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(file_name)
            .mime_str("application/octet-stream")
            .map_err(|e| e.to_string())?;
        let form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("caption", caption.to_string());
        let url = format!("{}/api/runs/{}/chat-image", self.cfg.api_base, self.cfg.run_id);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.token)
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("attach image transport: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("attach image failed ({status}): {text}"));
        }
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
        Ok(v.get("image_id").and_then(|x| x.as_str()).unwrap_or("?").to_string())
    }

    /// Fetch a chat-attached image (human example) into the worktree.
    async fn fetch_image(&self, cfg: &Config, image_id: &str) -> Result<String, String> {
        if image_id.is_empty()
            || image_id.contains('/')
            || image_id.contains('\\')
            || image_id.contains("..")
        {
            return Err("invalid image id".into());
        }
        let url = format!(
            "{}/api/runs/{}/chat-images/{}",
            self.cfg.api_base, self.cfg.run_id, image_id
        );
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.cfg.token)
            .send()
            .await
            .map_err(|e| format!("fetch image transport: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("fetch image failed ({status})"));
        }
        let mime = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/png")
            .to_string();
        let ext = if mime.contains("jpeg") {
            "jpg"
        } else if mime.contains("gif") {
            "gif"
        } else if mime.contains("webp") {
            "webp"
        } else {
            "png"
        };
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        let rel = format!(".factory-chat/{image_id}.{ext}");
        let full = resolve_in_worktree(&cfg.worktree, &rel)?;
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&full, &bytes).map_err(|e| format!("write image: {e}"))?;
        Ok(rel)
    }

    async fn post_ticket(&self, suffix: &str, body: Value) -> Result<Value, String> {
        let url = format!("{}/api/tickets/{}/{}", self.cfg.api_base, self.cfg.ticket_id, suffix);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("post ticket {suffix}: {e}"))?;
        let text = resp.text().await.map_err(|e| e.to_string())?;
        Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text})))
    }
}

// ─────────────────────────── path + tool safety ───────────────────────────

/// Resolve `path` inside the worktree; reject absolute paths and `..` escapes.
fn resolve_in_worktree(worktree: &Path, path: &str) -> Result<PathBuf, String> {
    let rel = Path::new(path);
    if rel.is_absolute() {
        return Err("absolute paths are not allowed".into());
    }
    let mut out = worktree.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err("path escapes the worktree".into()),
        }
    }
    Ok(out)
}

fn bash_command_allowed(cfg: &Config, command: &str) -> bool {
    let cmd = command.trim();
    if !cfg.test_command.is_empty() && cmd == cfg.test_command.trim() {
        return true;
    }
    if !cfg.lint_command.is_empty() && cmd == cfg.lint_command.trim() {
        return true;
    }
    cmd.starts_with("git status")
        || cmd.starts_with("git diff")
        || cmd.starts_with("git log")
        || cmd == "git diff"
        || cmd == "git status"
}

fn run_shell(worktree: &Path, command: &str) -> (i32, String) {
    #[cfg(windows)]
    let mut builder = {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    };
    #[cfg(unix)]
    let mut builder = {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };
    let output = builder
        .current_dir(worktree)
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            let err = String::from_utf8_lossy(&o.stderr).into_owned();
            if !err.trim().is_empty() {
                text.push_str("\n--- stderr ---\n");
                text.push_str(&err);
            }
            if text.len() > 16_384 {
                text.truncate(16_384);
                text.push_str("\n…(truncated)");
            }
            (o.status.code().unwrap_or(-1), text)
        }
        Err(e) => (-1, format!("failed to run command: {e}")),
    }
}

/// Hash of the worktree diff (or "no-repo") for no-progress detection.
fn diff_hash(worktree: &Path) -> String {
    let (_code, text) = run_shell(worktree, "git diff HEAD");
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

fn list_files(worktree: &Path, rel: &str) -> String {
    match resolve_in_worktree(worktree, rel) {
        Ok(dir) => {
            let mut out = Vec::new();
            fn walk(dir: &Path, base: &Path, out: &mut Vec<String>, depth: usize) {
                if depth > 6 || out.len() > 300 {
                    return;
                }
                let entries = match std::fs::read_dir(dir) {
                    Ok(e) => e,
                    Err(_) => return,
                };
                let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                paths.sort();
                for p in paths {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    if name == ".git" {
                        continue;
                    }
                    let rel = p.strip_prefix(base).map(|r| r.display().to_string()).unwrap_or_default();
                    if p.is_dir() {
                        walk(&p, base, out, depth + 1);
                    } else {
                        out.push(rel);
                    }
                }
            }
            walk(&dir, worktree, &mut out, 0);
            if out.is_empty() {
                "(empty)".into()
            } else {
                out.join("\n")
            }
        }
        Err(e) => format!("error: {e}"),
    }
}

// ─────────────────────────── agent loop ───────────────────────────

enum ToolOutcome {
    /// Normal tool result to feed back to the model.
    Result(String),
    /// Run finished successfully (handoff submitted).
    Done,
    /// Run blocked; reason already (or to be) reported.
    Blocked(String),
}

async fn execute_tool(
    client: &Client,
    cfg: &Config,
    name: &str,
    args: &Value,
) -> ToolOutcome {
    let role_allowed: HashSet<&str> = tools_for_role(&cfg.role).into_iter().collect();
    if !role_allowed.contains(name) {
        return ToolOutcome::Result(format!(
            "error: tool '{name}' is not allowed for role '{}'",
            cfg.role
        ));
    }
    match name {
        "list_files" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            ToolOutcome::Result(list_files(&cfg.worktree, path))
        }
        "read_file" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            if secrets::is_secret_file(path) {
                let reason = format!("secret-file access refused: {path}");
                let _ = client.post_run("block", json!({"reason": reason})).await;
                eprintln!("[agent] BLOCKED: {reason}");
                return ToolOutcome::Blocked(reason);
            }
            match resolve_in_worktree(&cfg.worktree, path) {
                Ok(full) => match std::fs::read_to_string(&full) {
                    Ok(mut content) => {
                        if secrets::contains_secret(&content) {
                            // Test fixtures and source files legitimately
                            // contain fake key-shaped literals (the tests
                            // prove detection works; #[cfg(test)] helpers
                            // embed them in src files). Redact the spans so
                            // the agent can read the surrounding code without
                            // any value entering model context — blocking the
                            // whole run here is a false positive. Data/config
                            // files (notes.txt, dumps, …) still hard-block.
                            if secrets::is_test_fixture_path(path) || secrets::is_source_path(path) {
                                content = secrets::redact_secrets(&content);
                            } else {
                                let reason = format!("secret pattern found in file content: {path}");
                                let _ = client.post_run("block", json!({"reason": reason})).await;
                                eprintln!("[agent] BLOCKED: {reason}");
                                return ToolOutcome::Blocked(reason);
                            }
                        }
                        if content.len() > 32_768 {
                            content.truncate(32_768);
                            content.push_str("\n…(truncated)");
                        }
                        ToolOutcome::Result(content)
                    }
                    Err(e) => ToolOutcome::Result(format!("error reading file: {e}")),
                },
                Err(e) => ToolOutcome::Result(format!("error: {e}")),
            }
        }
        "write_file" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if secrets::is_secret_file(path) {
                return ToolOutcome::Result("error: refusing to write a secret/credential file".into());
            }
            match resolve_in_worktree(&cfg.worktree, path) {
                Ok(full) => {
                    if let Some(parent) = full.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    match std::fs::write(&full, content) {
                        Ok(()) => ToolOutcome::Result(format!("wrote {path} ({} bytes)", content.len())),
                        Err(e) => ToolOutcome::Result(format!("error writing file: {e}")),
                    }
                }
                Err(e) => ToolOutcome::Result(format!("error: {e}")),
            }
        }
        "edit_file" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let old = args.get("old_text").and_then(|v| v.as_str()).unwrap_or("");
            let new = args.get("new_text").and_then(|v| v.as_str()).unwrap_or("");
            if secrets::is_secret_file(path) {
                return ToolOutcome::Result("error: refusing to edit a secret/credential file".into());
            }
            match resolve_in_worktree(&cfg.worktree, path) {
                Ok(full) => match std::fs::read_to_string(&full) {
                    Ok(content) => {
                        if !content.contains(old) {
                            ToolOutcome::Result("error: old_text not found in file".into())
                        } else {
                            let updated = content.replacen(old, new, 1);
                            match std::fs::write(&full, updated) {
                                Ok(()) => ToolOutcome::Result(format!("edited {path}")),
                                Err(e) => ToolOutcome::Result(format!("error writing file: {e}")),
                            }
                        }
                    }
                    Err(e) => ToolOutcome::Result(format!("error reading file: {e}")),
                },
                Err(e) => ToolOutcome::Result(format!("error: {e}")),
            }
        }
        "bash" => {
            let command = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            if !bash_command_allowed(cfg, command) {
                return ToolOutcome::Result(format!(
                    "error: command not allowlisted. Allowed: profile test command ({:?}), lint command ({:?}), read-only git.",
                    cfg.test_command, cfg.lint_command
                ));
            }
            let (code, text) = run_shell(&cfg.worktree, command);
            ToolOutcome::Result(format!("exit code {code}\n{text}"))
        }
        "kanban_progress" => {
            let message = args.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let _ = client.post_run("progress", json!({"message": message})).await;
            ToolOutcome::Result("progress reported".into())
        }
        "kanban_comment" => {
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let _ = client.post_run("comment", json!({"text": text})).await;
            ToolOutcome::Result("comment posted".into())
        }
        "kanban_attach_image" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let caption = args.get("caption").and_then(|v| v.as_str()).unwrap_or("");
            match client.attach_image(cfg, path, caption).await {
                Ok(id) => ToolOutcome::Result(format!("image attached to the ticket chat (id {id})")),
                Err(e) => ToolOutcome::Result(format!("error attaching image: {e}")),
            }
        }
        "kanban_fetch_image" => {
            let image_id = args.get("image_id").and_then(|v| v.as_str()).unwrap_or("");
            match client.fetch_image(cfg, image_id).await {
                Ok(rel) => ToolOutcome::Result(format!(
                    "image downloaded to worktree file {rel} — inspect it there"
                )),
                Err(e) => ToolOutcome::Result(format!("error fetching image: {e}")),
            }
        }
        "kanban_block" => {
            let reason = args.get("reason").and_then(|v| v.as_str()).unwrap_or("blocked by agent");
            let _ = client.post_run("block", json!({"reason": reason})).await;
            ToolOutcome::Blocked(reason.to_string())
        }
        "kanban_handoff" | "submit_report" => {
            let summary = args
                .get("summary")
                .or_else(|| args.get("report"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let passed = args.get("passed").and_then(|v| v.as_bool());
            let mut body = json!({"summary": summary});
            if let Some(p) = passed {
                body["passed"] = json!(p);
            }
            if let Some(c) = args.get("criteria") {
                body["criteria"] = c.clone();
            }
            let _ = client.post_run("handoff", body).await;
            ToolOutcome::Done
        }
        "submit_design" => {
            let mut body = json!({
                "kind": args.get("kind").and_then(|v| v.as_str()).unwrap_or("lightweight"),
                "summary": args.get("summary").and_then(|v| v.as_str()).unwrap_or(""),
            });
            if let Some(v) = args.get("decisions") {
                body["decisions"] = v.clone();
            }
            if let Some(v) = args.get("api_notes") {
                body["api_notes"] = v.clone();
            }
            if let Some(v) = args.get("visual_mock") {
                body["visual_mock"] = v.clone();
            }
            let _ = client.post_ticket("design", body).await;
            ToolOutcome::Done
        }
        "submit_profile" => {
            let body = json!({
                "image": args.get("image").and_then(|v| v.as_str()).unwrap_or(""),
                "test_command": args.get("test_command").and_then(|v| v.as_str()).unwrap_or(""),
                "lint_command": args.get("lint_command").and_then(|v| v.as_str()).unwrap_or(""),
            });
            let _ = client.post_ticket("profile-proposal", body).await;
            ToolOutcome::Done
        }
        "propose_prompt" => {
            let body = json!({
                "role": args.get("role").and_then(|v| v.as_str()).unwrap_or(""),
                "content": args.get("content").and_then(|v| v.as_str()).unwrap_or(""),
            });
            let _ = client.post_run("propose-prompt", body).await;
            ToolOutcome::Done
        }
        "remember" => {
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
            if text.is_empty() {
                return ToolOutcome::Result("error: remember requires non-empty text".into());
            }
            match client.post_run("remember", json!({"text": text})).await {
                Ok(resp) => ToolOutcome::Result(format!("saved to your notebook: {resp}")),
                Err(e) => ToolOutcome::Result(format!("error: could not save note: {e}")),
            }
        }
        "forget" => {
            let exp_id = args.get("experience_id").and_then(|v| v.as_str()).unwrap_or("").trim();
            if exp_id.is_empty() {
                return ToolOutcome::Result("error: forget requires experience_id".into());
            }
            match client.post_run("forget", json!({"experience_id": exp_id})).await {
                Ok(resp) => ToolOutcome::Result(format!("notebook updated: {resp}")),
                Err(e) => ToolOutcome::Result(format!("error: could not forget note: {e}")),
            }
        }
        other => ToolOutcome::Result(format!("error: unknown tool '{other}'")),
    }
}

#[tokio::main]
async fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[factory-agent] config error: {e}");
            std::process::exit(64);
        }
    };
    let client = Client::new(cfg.clone());

    let ticket = match client.get_ticket().await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[factory-agent] cannot fetch ticket: {e}");
            let _ = client
                .post_run("block", json!({"reason": format!("agent could not load ticket: {e}")}))
                .await;
            std::process::exit(2);
        }
    };

    let tools = tool_schemas(&cfg.role);
    let mut messages: Vec<Value> = vec![
        json!({"role": "system", "content": system_prompt(&cfg, &ticket)}),
        json!({"role": "user", "content": "Begin. Use tools; finish with the handoff/submit tool for your role."}),
    ];

    let _ = client
        .post_run("progress", json!({"message": format!("{} agent started", cfg.role)}))
        .await;

    let mut last_hash = diff_hash(&cfg.worktree);
    let mut no_progress = 0usize;
    let mut steps = 0usize;
    let mut last_call_sig = String::new();
    let mut repeat_count = 0usize;
    let mut seen_reads: std::collections::HashSet<String> = std::collections::HashSet::new();

    loop {
        if steps >= cfg.max_steps {
            let reason = format!("step budget exhausted ({} steps)", cfg.max_steps);
            let _ = client.post_run("block", json!({"reason": reason})).await;
            eprintln!("[agent] BLOCKED: {reason}");
            std::process::exit(2);
        }

        // Steering: honour pause at the step boundary; inject note once (spec §8).
        match client.control().await {
            Ok(ctrl) => {
                if let Some(note) = ctrl.get("note").and_then(|v| v.as_str()) {
                    if !note.trim().is_empty() {
                        messages.push(json!({"role": "user", "content": format!("Human steering note: {note}")}));
                        eprintln!("[agent] injected human note");
                    }
                }
                if ctrl.get("paused").and_then(|v| v.as_bool()).unwrap_or(false) {
                    eprintln!("[agent] paused by human; waiting for resume…");
                    loop {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        match client.control().await {
                            Ok(c2) if !c2.get("paused").and_then(|v| v.as_bool()).unwrap_or(false) => break,
                            Ok(_) => continue,
                            Err(_) => break,
                        }
                    }
                    eprintln!("[agent] resumed");
                }
            }
            Err(_) => {}
        }

        let completion = match client.chat(&messages, &tools).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[factory-agent] chat error: {e}");
                let _ = client
                    .post_run("block", json!({"reason": format!("provider/chat error: {e}")}))
                    .await;
                std::process::exit(2);
            }
        };

        let choice = completion
            .pointer("/choices/0/message")
            .cloned()
            .unwrap_or(Value::Null);
        let tool_calls = choice
            .get("tool_calls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        messages.push(json!({"role": "assistant", "content": choice.get("content").cloned().unwrap_or(Value::Null), "tool_calls": choice.get("tool_calls").cloned().unwrap_or(json!([]))}));

        if tool_calls.is_empty() {
            let reason = "agent stopped without calling its handoff tool".to_string();
            let _ = client.post_run("block", json!({"reason": reason})).await;
            eprintln!("[agent] BLOCKED: {reason}");
            std::process::exit(2);
        }

        let mut iter_progress = false;
        for call in &tool_calls {
            steps += 1;
            let id = call.get("id").and_then(|v| v.as_str()).unwrap_or("call");
            let func = call.get("function").cloned().unwrap_or(Value::Null);
            let name = func.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args_text = func.get("arguments").and_then(|v| v.as_str()).unwrap_or("{}");
            let args: Value = serde_json::from_str(args_text).unwrap_or_else(|_| json!({}));
            eprintln!("[agent] step {}: {} {}", steps, name, args_text.chars().take(160).collect::<String>());
            // Repetition guard: the identical call over and over is a
            // loop whatever the role (the real stuck signal).
            let sig = format!("{name}:{args_text}");
            if sig == last_call_sig {
                repeat_count += 1;
                if repeat_count >= 3 {
                    let reason = format!(
                        "loop detected: identical tool call repeated: {}",
                        sig.chars().take(120).collect::<String>()
                    );
                    let _ = client.post_run("block", json!({"reason": reason})).await;
                    eprintln!("[agent] BLOCKED: {reason}");
                    std::process::exit(2);
                }
            } else {
                repeat_count = 0;
                last_call_sig = sig;
            }
            // Milestone tools count as progress even when the diff does
            // not change — Designer/QA are read-only by design, so a
            // diff-only detector would false-block them within steps.
            if matches!(
                name,
                "write_file"
                    | "edit_file"
                    | "bash"
                    | "kanban_progress"
                    | "kanban_comment"
                    | "kanban_attach_image"
                    | "kanban_fetch_image"
                    | "submit_design"
                    | "submit_report"
                    | "submit_profile"
                    | "propose_prompt"
                    | "remember"
                    | "forget"
            ) {
                iter_progress = true;
            }
            // Exploring new ground counts as progress too — a Designer
            // legitimately reads many files before submitting, and QA
            // reads the diff surface. Re-reading the same target does
            // not (that is the wandering the backstop exists to stop).
            if matches!(name, "read_file" | "list_files") {
                let target = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if seen_reads.insert(format!("{name}:{target}")) {
                    iter_progress = true;
                }
            }
            let res = execute_tool(&client, &cfg, name, &args).await;
            let result_text = match &res {
                ToolOutcome::Result(t) => t.clone(),
                ToolOutcome::Done => "submitted".to_string(),
                ToolOutcome::Blocked(r) => r.clone(),
            };
            messages.push(json!({"role": "tool", "tool_call_id": id, "content": result_text}));
            let outcome = res;
            match &outcome {
                ToolOutcome::Done => {
                    eprintln!("[agent] handed off after {} steps", steps);
                    std::process::exit(0);
                }
                ToolOutcome::Blocked(reason) => {
                    eprintln!("[agent] BLOCKED: {reason}");
                    std::process::exit(2);
                }
                ToolOutcome::Result(_) => {}
            }
        }

        // No-progress backstop (spec §8): no diff change, no milestone
        // tool and no new-ground reads across many iterations. The
        // repetition guard above catches true loops; this only stops
        // endless wandering.
        let hash = diff_hash(&cfg.worktree);
        if hash != last_hash || iter_progress {
            no_progress = 0;
            last_hash = hash;
        } else {
            no_progress += 1;
        }
        if no_progress >= 8 {
            let reason = "loop detected: no progress in 8 steps (no diff change, no milestone tool, no new reads)".to_string();
            let _ = client.post_run("block", json!({"reason": reason})).await;
            eprintln!("[agent] BLOCKED: {reason}");
            std::process::exit(2);
        }
    }
}
