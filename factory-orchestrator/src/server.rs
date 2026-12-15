//! Axum server: REST/JSON API (single source of truth, spec §3),
//! OpenAI-compatible proxy endpoint, capability-scoped run endpoints,
//! SSE live feed with polling fallback, and the accessible HTMX UI.
//!
//! Bind 127.0.0.1 only; non-loopback requires FACTORY_ACCESS_TOKEN (§10).

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::time::Duration;

use axum::extract::{Form, Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{delete, get, post};
use axum::Router;
use chrono::Utc;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use factory_domain::{
    Account, Agent, AgentRole, AgentExperience, ChatKind, ChatMessage, Design, DesignKind,
    EstimationType, EXPERIENCE_CHAR_BUDGET, PmLogKind, PmLogMessage, Priority, Project, Profile,
    RunEvent, RunEventKind, RunStatus, RunTokenInfo, Stage, StageEvent, Ticket,
};
use factory_router::{PoolAccount, RouterError};

use crate::gitdrv;
use crate::hr;
use crate::pm;
use crate::scheduler;
use crate::state::{self, AppState};
use crate::templates;
use crate::tokens;
pub const HTMX_JS: &str = include_str!("../static/htmx.min.js");

type ApiError = (StatusCode, Json<Value>);

fn err(status: StatusCode, msg: impl Into<String>) -> ApiError {
    (status, Json(json!({"error": msg.into()})))
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    let v = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    v.strip_prefix("Bearer ").map(|s| s.to_string())
}

fn human_ok(state: &AppState, headers: &HeaderMap) -> bool {
    match &state.config.access_token {
        None => true,
        Some(t) => bearer(headers).map(|b| &b == t).unwrap_or(false),
    }
}

fn require_human(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    if human_ok(state, headers) {
        Ok(())
    } else {
        Err(err(StatusCode::UNAUTHORIZED, "missing or invalid access token"))
    }
}

fn run_info(state: &AppState, headers: &HeaderMap, cap: &str) -> Result<RunTokenInfo, ApiError> {
    let token = bearer(headers).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "missing run token"))?;
    tokens::validate(&state.store, &token, cap).map_err(|e| match e {
        tokens::AuthError::MissingCapability(c) => {
            err(StatusCode::FORBIDDEN, format!("run token lacks capability '{c}'"))
        }
        tokens::AuthError::RunInactive => err(StatusCode::FORBIDDEN, "run is not active"),
        other => err(StatusCode::UNAUTHORIZED, other.to_string()),
    })
}

fn load_ticket(state: &AppState, id: &str) -> Result<Ticket, ApiError> {
    state
        .store
        .get_ticket(id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "ticket not found"))
}

fn log_human_event(state: &AppState, ticket_id: &str, message: &str, milestone: bool) {
    let run_id = state
        .store
        .runs_for_ticket(ticket_id)
        .unwrap_or_default()
        .last()
        .map(|r| r.id.clone())
        .unwrap_or_default();
    let ev = RunEvent {
        id: Uuid::new_v4().to_string(),
        run_id: run_id.clone(),
        kind: RunEventKind::StepStarted,
        message: format!("Human: {message}"),
        timestamp: Utc::now(),
    };
    let _ = state.store.add_event(&ev);
    state.broadcast(ticket_id, &run_id, &format!("Human: {message}"), milestone);
}

// ─────────────────────── ticket chat ───────────────────────
// Each ticket is a conversation (spec §4): the PM grill, human
// messages/examples, and every subagent's spawn/comment/image/finish
// turns are appended here and broadcast; the history is handed to
// every agent run as shared context (scheduler FACTORY_TICKET_HISTORY).

const MAX_CHAT_IMAGE_BYTES: usize = 4 * 1024 * 1024;

fn chat_images_dir(state: &AppState) -> PathBuf {
    let base = state
        .config
        .db_path
        .parent()
        .map(|p| p.to_path_buf())
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("chat-images")
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Validate and persist an uploaded chat image (O(4 MiB), PNG/JPEG/GIF/WebP
/// by magic bytes — filenames lie). Returns (image_id, mime).
fn save_chat_image(state: &AppState, ticket_id: &str, bytes: &[u8]) -> Result<(String, String), ApiError> {
    if bytes.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "image file is empty"));
    }
    if bytes.len() > MAX_CHAT_IMAGE_BYTES {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, "image exceeds the 4 MiB chat limit"));
    }
    let mime = sniff_image_mime(bytes)
        .ok_or_else(|| err(StatusCode::UNSUPPORTED_MEDIA_TYPE, "only PNG, JPEG, GIF or WebP images can be attached"))?;
    let image_id = Uuid::new_v4().to_string();
    let dir = chat_images_dir(state).join(ticket_id);
    std::fs::create_dir_all(&dir).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    std::fs::write(dir.join(&image_id), bytes).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok((image_id, mime.to_string()))
}

// ─────────────────────── current project (topbar cookie) ───────────────────────
// One project is selected globally (topbar picker); the Board and the
// PM chat work inside it. The selection is a plain cookie set by
// POST /ui/project — no session store needed for a localhost tool.

const PROJECT_COOKIE: &str = "factory_project";

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        if k.trim() == name {
            Some(v.trim().trim_matches('"').to_string())
        } else {
            None
        }
    })
}

/// The selected project id from the cookie, when it still exists.
fn current_project_id(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let id = cookie_value(headers, PROJECT_COOKIE)?;
    let projects = state.store.list_projects().unwrap_or_default();
    projects.iter().any(|p| p.id == id).then_some(id)
}

/// Shell context for a page render: roster + selected project
/// (cookie, else the first project so a fresh browser lands somewhere
/// sensible and the topbar shows what is being viewed).
fn shell_context(state: &AppState, headers: &HeaderMap) -> templates::ShellContext {
    let projects = state.store.list_projects().unwrap_or_default();
    let current_project_id = cookie_value(headers, PROJECT_COOKIE)
        .filter(|id| projects.iter().any(|p| &p.id == id))
        .or_else(|| projects.first().map(|p| p.id.clone()));
    templates::ShellContext { projects, current_project_id }
}

fn project_cookie_header(project_id: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("{PROJECT_COOKIE}={project_id}; Path=/; Max-Age=31536000; SameSite=Lax"))
        .unwrap_or_else(|_| HeaderValue::from_static("factory_project="))
}

/// Topbar project switch: remember the choice in a cookie, then bounce
/// back to the page the human was on (`next`, same-origin only).
async fn ui_set_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<UiSetProjectForm>,
) -> Result<Response, ApiError> {
    require_human(&state, &headers)?;
    let projects = state.store.list_projects().unwrap_or_default();
    if !projects.iter().any(|p| p.id == form.project) {
        return Err(err(StatusCode::BAD_REQUEST, "unknown project"));
    }
    let next = form
        .next
        .as_deref()
        .filter(|n| n.starts_with('/') && !n.starts_with("//"))
        .unwrap_or("/");
    Ok(Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(axum::http::header::LOCATION, next)
        .header(axum::http::header::SET_COOKIE, project_cookie_header(&form.project))
        .body(axum::body::Body::empty())
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?)
}

#[derive(Deserialize)]
struct UiSetProjectForm {
    project: String,
    next: Option<String>,
}

fn new_chat_message(
    ticket_id: &str,
    author: &str,
    role: Option<AgentRole>,
    agent_name: Option<String>,
    run_id: Option<String>,
    kind: ChatKind,
    text: String,
    image: Option<(String, String)>,
) -> ChatMessage {
    let (image_id, image_mime) = match image {
        Some((id, mime)) => (Some(id), Some(mime)),
        None => (None, None),
    };
    ChatMessage {
        id: Uuid::new_v4().to_string(),
        ticket_id: ticket_id.to_string(),
        author: author.to_string(),
        role,
        agent_name,
        run_id,
        kind,
        text,
        image_id,
        image_mime,
        timestamp: Utc::now(),
    }
}

/// Append a turn to the ticket chat and broadcast it (milestone: the
/// ticket page refreshes so spawn/comment/image turns appear live).
fn post_chat(state: &AppState, msg: ChatMessage) {
    let _ = state.store.append_chat(&msg);
    state.broadcast(&msg.ticket_id, msg.run_id.as_deref().unwrap_or(""), &msg.text, true);
}

/// Append one completed turn to the project's permanent PM log (redb;
/// survives restarts). Delegates construction to `pm_log` helpers
/// where possible via `append_pm_turn`; failures are logged, never
/// fatal to the in-memory grill (the draft stays usable this session).
fn append_pm_turn(
    state: &AppState,
    project_id: &str,
    author: &str,
    kind: PmLogKind,
    text: impl Into<String>,
    ticket_id: Option<&str>,
    question_id: Option<&str>,
    image: Option<(String, String)>,
) {
    let (image_id, image_mime) = match image {
        Some((id, mime)) => (Some(id), Some(mime)),
        None => (None, None),
    };
    let msg = PmLogMessage {
        id: Uuid::new_v4().to_string(),
        project_id: project_id.to_string(),
        author: author.to_string(),
        kind,
        text: text.into(),
        ticket_id: ticket_id.map(str::to_string),
        question_id: question_id.map(str::to_string),
        image_id,
        image_mime,
        timestamp: Utc::now(),
    };
    if let Err(e) = crate::pm_log::append(&state.store, &msg) {
        eprintln!("persisting PM log turn failed: {e}");
    }
}

fn agent_display_name(state: &AppState, agent_id: &str) -> String {
    state
        .store
        .get_agent(agent_id)
        .ok()
        .flatten()
        .map(|a| a.name)
        .unwrap_or_else(|| agent_id.to_string())
}

fn usage_aggregates(state: &AppState) -> (Vec<(String, u64, u64, f64)>, Vec<(String, u64, u64, f64)>, (u64, u64, f64)) {
    let mut records = state.store.list_usage().unwrap_or_default();
    // Include live ledger records not yet persisted.
    let persisted: std::collections::HashSet<String> = records
        .iter()
        .map(|r| format!("{}:{}:{}:{}", r.run_id, r.account_id, r.model, r.timestamp.timestamp()))
        .collect();
    for r in state.router.ledger.all() {
        let key = format!("{}:{}:{}:{}", r.run_id, r.account_id, r.model, r.timestamp.timestamp());
        if !persisted.contains(&key) {
            records.push(r);
        }
    }
    let mut by_acct: HashMap<String, (u64, u64, f64)> = HashMap::new();
    let mut by_model: HashMap<String, (u64, u64, f64)> = HashMap::new();
    let (mut ti, mut to, mut tc) = (0u64, 0u64, 0.0f64);
    for r in &records {
        let e = by_acct.entry(r.account_id.clone()).or_default();
        e.0 += r.input_tokens;
        e.1 += r.output_tokens;
        e.2 += r.cost;
        let m = by_model.entry(r.model.clone()).or_default();
        m.0 += r.input_tokens;
        m.1 += r.output_tokens;
        m.2 += r.cost;
        ti += r.input_tokens;
        to += r.output_tokens;
        tc += r.cost;
    }
    let mut a: Vec<(String, u64, u64, f64)> = by_acct.into_iter().map(|(k, v)| (k, v.0, v.1, v.2)).collect();
    a.sort_by(|x, y| x.0.cmp(&y.0));
    let mut m: Vec<(String, u64, u64, f64)> = by_model.into_iter().map(|(k, v)| (k, v.0, v.1, v.2)).collect();
    m.sort_by(|x, y| x.0.cmp(&y.0));
    (a, m, (ti, to, tc))
}

fn persist_new_usage(state: &AppState, before: usize) {
    let all = state.router.ledger.all();
    for rec in all.iter().skip(before) {
        let _ = state.store.add_usage(rec);
    }
}

fn parse_role(s: &str) -> Option<AgentRole> {
    match s.trim().to_ascii_lowercase().as_str() {
        "pm" => Some(AgentRole::Pm),
        "designer" => Some(AgentRole::Designer),
        "dev" => Some(AgentRole::Dev),
        "qa" => Some(AgentRole::Qa),
        "devops" => Some(AgentRole::DevOps),
        "hr" => Some(AgentRole::Hr),
        _ => None,
    }
}

fn parse_design_kind(s: &str) -> DesignKind {
    match s.trim().to_ascii_lowercase().as_str() {
        "full" => DesignKind::Full,
        "lightweight" | "light" | "technical" => DesignKind::Lightweight,
        _ => DesignKind::Skipped,
    }
}

fn advance_machine(state: &AppState, ticket: &mut Ticket, event: StageEvent) -> Result<Stage, ApiError> {
    let budget = scheduler::effective_budget(state, ticket);
    let mut machine = factory_domain::StageMachine::new(ticket.clone(), budget);
    machine.current = ticket.stage;
    // Seed fix rounds from prior QA failures on this ticket.
    machine.fix_rounds = count_qa_failures(state, &ticket.id);
    let stage = machine
        .advance(event)
        .map_err(|e| err(StatusCode::CONFLICT, format!("{:?}", e)))?;
    *ticket = machine.ticket.clone();
    ticket.stage = stage;
    state
        .store
        .put_ticket(ticket)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(stage)
}

fn count_qa_failures(state: &AppState, ticket_id: &str) -> usize {
    let mut n = 0;
    for run in state.store.runs_for_ticket(ticket_id).unwrap_or_default() {
        if run.role == AgentRole::Qa {
            if let Ok(Some(h)) = state.store.get_handoff(&run.id) {
                if h.get("passed").and_then(|v| v.as_bool()) == Some(false) {
                    n += 1;
                }
            }
        }
    }
    n
}

pub fn build_app(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/status", get(status_ep))
        .route("/api/control/global-pause", post(global_pause_ep))
        .route("/api/control/stop-now", post(stop_now_ep))
        .route("/v1/chat/completions", post(chat_completions))
        // REST tickets
        .route("/api/tickets", post(create_ticket).get(list_tickets))
        .route("/api/tickets/{id}", get(get_ticket).delete(delete_ticket_ep))
        .route("/api/tickets/{id}/grill", get(grill_questions))
        .route("/api/tickets/{id}/answer", post(answer_question))
        .route("/api/tickets/{id}/grill-complete", post(grill_complete))
        .route("/api/tickets/{id}/override-skip", post(override_skip))
        .route("/api/tickets/{id}/design", post(submit_design))
        .route("/api/tickets/{id}/approve-design", post(approve_design))
        .route("/api/tickets/{id}/run-designer", post(run_designer_ep))
        .route("/api/tickets/{id}/pause", post(pause_ep))
        .route("/api/tickets/{id}/resume", post(resume_ep))
        .route("/api/tickets/{id}/retry", post(retry_ep))
        .route("/api/tickets/{id}/discard", post(discard_ep))
        .route("/api/tickets/{id}/cancel", post(cancel_ep))
        .route("/api/tickets/{id}/note", post(note_ep))
        .route("/api/tickets/{id}/chat", get(list_chat_ep).post(send_chat_ep))
        .route("/api/tickets/{id}/triage", post(triage_ep))
        .route("/api/tickets/{id}/human-approve", post(human_approve_ep))
        .route("/api/tickets/{id}/human-discard", post(human_discard_ep))
        .route("/api/tickets/{id}/profile-proposal", post(profile_proposal_ep))
        .route("/api/tickets/{id}/events", get(ticket_events_ep))
        // Runs (agent, capability-scoped)
        .route("/api/runs/{id}/progress", post(run_progress_ep))
        .route("/api/runs/{id}/comment", post(run_comment_ep))
        .route("/api/runs/{id}/chat-image", post(run_chat_image_ep))
        .route("/api/runs/{id}/chat-images/{image_id}", get(run_chat_image_get_ep))
        .route("/api/runs/{id}/block", post(run_block_ep))
        .route("/api/runs/{id}/handoff", post(run_handoff_ep))
        .route("/api/runs/{id}/propose-prompt", post(run_propose_prompt_ep))
        .route("/api/runs/{id}/remember", post(run_remember_ep))
        .route("/api/runs/{id}/forget", post(run_forget_ep))
        .route("/api/runs/{id}/control", get(run_control_ep))
        // Projects / agents
        .route("/api/projects", post(create_project).get(list_projects))
        .route("/api/projects/{id}/profile/confirm", post(confirm_profile_ep))
        .route("/api/projects/{id}/setup-team", post(setup_team_ep))
        .route("/api/projects/{id}/import-git", post(import_git_ep))
        .route("/api/projects/{id}/sync-git", post(sync_git_ep))
        .route("/api/projects/{id}/git-sync/forget", post(forget_git_ep))
        .route("/api/projects/{id}/git-ref/{hash}", get(git_ref_ep))
        .route("/api/projects/{id}/estimation", post(set_estimation_ep))
        .route("/api/projects/{id}/pm-log", get(list_pm_log_ep))
        .route("/api/projects/{id}", delete(delete_project_ep))
        .route("/api/agents", post(create_agent).get(list_agents_ep))
        .route("/api/agents/{id}/rename", post(rename_agent_ep))
        // Router
        .route("/api/router/accounts", post(add_account).get(list_accounts))
        .route("/api/router/accounts/{id}/test", post(test_account))
        .route("/api/router/accounts/{id}/enable", post(enable_account))
        .route("/api/router/accounts/{id}/disable", post(disable_account))
        .route("/api/router/chains", post(set_chain_ep))
        .route("/api/router/usage", get(router_usage_ep))
        // HR prompts
        .route("/api/prompts", get(list_prompts_ep))
        .route("/api/prompts/{id}/approve", post(approve_prompt_ep))
        .route("/api/prompts/{id}/rollback", post(rollback_prompt_ep))
        // SSE live feed
        .route("/events", get(sse_events))
        // Pages
        .route("/", get(board_page_ep))
        .route("/partials/board", get(board_partial_ep))
        .route("/tickets/{id}", get(ticket_page_ep))
        .route("/ui/tickets/{id}/images/{image_id}", get(chat_image_ep))
        .route("/ui/pm-chat/images/{project_id}/{image_id}", get(pm_chat_image_ep))
        .route("/agents", get(agents_page_ep))
        .route("/agents/{id}", get(agent_page_ep))
        // Agent experiences (per-agent notebook, ~10% of model context)
        .route("/api/experiences/{agent_id}", get(list_experiences_ep))
        .route("/api/experiences", post(add_experience_ep))
        .route("/router", get(router_page_ep))
        .route("/projects", get(projects_page_ep))
        .route("/deployments", get(deployments_page_ep))
        .route("/partials/deployments", get(deployments_partial_ep))
        .route("/artifacts/{release_id}/{file}", get(artifact_ep))
        .route("/api/projects/{id}/releases", post(create_release_ep).get(list_releases_ep))
        .route("/api/releases/{id}/promote", post(promote_release_ep))
        .route("/setup", get(setup_page_ep))
        .route("/pm", get(pm_chat_page_ep))
        // UI form actions
        .route("/ui/tickets/create", post(ui_create_ticket))
        // PM chat (grill-before-create): one composer — the first
        // message opens a draft, later messages continue the grill in
        // the same log; persist only when the PM checklist is met (or
        // the PM approves a skip).
        .route("/ui/project", post(ui_set_project))
        .route("/ui/pm-chat/message", post(ui_pm_chat_message))
        .route("/ui/pm-chat/{id}/create", post(ui_pm_chat_create))
        .route("/ui/pm-chat/{id}/skip", post(ui_pm_chat_skip))
        .route("/ui/pm-chat/{id}/discard", post(ui_pm_chat_discard))
        .route("/ui/tickets/{id}/answer", post(ui_answer))
        .route("/ui/tickets/{id}/grill-complete", post(ui_grill_complete))
        .route("/ui/tickets/{id}/override-skip", post(ui_override_skip))
        .route("/ui/tickets/{id}/approve-design", post(ui_approve_design))
        .route("/ui/tickets/{id}/run-designer", post(ui_run_designer))
        .route("/ui/tickets/{id}/pause", post(ui_pause))
        .route("/ui/tickets/{id}/resume", post(ui_resume))
        .route("/ui/tickets/{id}/retry", post(ui_retry))
        .route("/ui/tickets/{id}/discard", post(ui_discard))
        .route("/ui/tickets/{id}/delete", post(ui_delete_ticket))
        .route("/ui/tickets/{id}/cancel", post(ui_cancel))
        .route("/ui/tickets/{id}/note", post(ui_note))
        .route("/ui/tickets/{id}/chat", post(ui_chat_send))
        .route("/ui/tickets/{id}/triage", post(ui_triage))
        .route("/ui/tickets/{id}/human-approve", post(ui_human_approve))
        .route("/ui/tickets/{id}/human-discard", post(ui_human_discard))
        .route("/ui/router/accounts", post(ui_add_account))
        .route("/ui/router/accounts/{id}/enable", post(ui_enable_account))
        .route("/ui/router/accounts/{id}/disable", post(ui_disable_account))
        .route("/ui/router/accounts/{id}/test", post(ui_test_account))
        .route("/ui/projects", post(ui_create_project))
        .route("/ui/projects/{id}/devops", post(ui_devops_project))
        .route("/ui/projects/{id}/setup-team", post(ui_setup_team))
        .route("/ui/projects/{id}/import-git", post(ui_import_git))
        .route("/ui/projects/{id}/sync-git", post(ui_sync_git))
        .route("/ui/projects/{id}/estimation", post(ui_set_estimation))
        .route("/ui/projects/{id}/deploy", post(ui_save_deploy))
        .route("/ui/projects/{id}/releases", post(ui_create_release))
        .route("/ui/releases/{id}/promote", post(ui_promote_release))
        .route("/ui/releases/{id}/delete", post(ui_delete_release))
        .route("/ui/prompts/{id}/approve", post(ui_approve_prompt))
        .route("/ui/prompts/{id}/rollback", post(ui_rollback_prompt))
        .route("/ui/prompts/{agent_id}/edit", post(ui_edit_agent_prompt))
        .route("/ui/agents/{agent_id}/skills", post(ui_set_agent_skills))
        .route("/ui/experiences/{agent_id}/add", post(ui_add_experience))
        .route("/ui/experiences/{agent_id}/{exp_id}/edit", post(ui_edit_experience))
        .route("/ui/experiences/{agent_id}/{exp_id}/delete", post(ui_delete_experience))
        // Static (vendored, served locally — no runtime CDN)
        .route("/static/app.css", get(static_css))
        .route("/static/htmx.min.js", get(static_htmx))
        // Setup gate (inner layer): page routes redirect to /setup until
        // a usable provider account exists (spec §7).
        .layer(axum::middleware::from_fn_with_state(state.clone(), require_provider))
        .with_state(state)
        // Localhost UI: never let the browser heuristically cache pages or
        // the stylesheet — a stale cached app.css kept the old wrapping
        // board alive across redeploys. (Outer layer: also wraps the
        // gate's redirects.)
        .layer(axum::middleware::from_fn(no_cache))
}

/// `Cache-Control: no-cache` on every response (pages, static, API): the
/// UI must always revalidate after a redeploy, never serve stale CSS/HTML.
async fn no_cache(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut res = next.run(req).await;
    res.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    res
}

/// True when at least one provider account is enabled with a key
/// configured — the hard prerequisite for showing the UI (spec §7).
fn has_usable_account(state: &AppState) -> bool {
    state.pool.list_views().iter().any(|a| a.enabled && a.key_configured)
}

/// Page routes hidden until a provider account exists. APIs, /router
/// (where accounts are managed) and /setup itself stay reachable, so
/// CLI/MCP/tray keep working during setup.
fn gated_path(path: &str) -> bool {
    path == "/"
        || path == "/pm"
        || path == "/partials/board"
        || path == "/agents"
        || path.starts_with("/agents/")
        || path == "/projects"
        || path.starts_with("/tickets/")
}

/// Setup gate: without a usable provider account, page loads redirect
/// to the /setup wizard; HTMX partials get HX-Redirect instead (a 303
/// would swap the wizard HTML into the board fragment).
async fn require_provider(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path().to_string();
    if gated_path(&path) && !has_usable_account(&state) {
        if req.headers().contains_key("hx-request") {
            let mut res = axum::response::Response::new(axum::body::Body::empty());
            res.headers_mut().insert(
                "HX-Redirect",
                axum::http::HeaderValue::from_static("/setup"),
            );
            return res;
        }
        return axum::response::Redirect::to("/setup").into_response();
    }
    next.run(req).await
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "bind": state.config.bind.to_string(),
        "concurrency": state.config.concurrency,
        "container_mode": format!("{:?}", state.config.container_mode),
        "podman_available": crate::podman::podman_available().await,
    }))
}

/// Aggregated factory state for the tray companion / status polling:
/// busy ticket, global pause, board-column counts, token totals, uptime,
/// and (on Linux) orchestrator CPU%/RSS.
async fn status_ep(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let (mut needs_you, mut ready, mut working, mut blocked, mut done) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for t in state.store.list_tickets().unwrap_or_default() {
        match t.stage.board_column() {
            factory_domain::BoardColumn::NeedsYou => needs_you += 1,
            factory_domain::BoardColumn::Ready => ready += 1,
            factory_domain::BoardColumn::AgentsWorking => working += 1,
            factory_domain::BoardColumn::Blocked => blocked += 1,
            factory_domain::BoardColumn::Done => done += 1,
        }
    }
    let busy = state.busy_ticket.lock().await.clone();
    let busy_stage = match &busy {
        Some(id) => state
            .store
            .get_ticket(id)
            .ok()
            .flatten()
            .map(|t| t.stage.as_str().to_string()),
        None => None,
    };
    let global_paused = *state.global_paused.lock().await;
    let (cpu_percent, rss_mb) = state::process_metrics();
    let (_, _, (ti, to, _)) = usage_aggregates(&state);
    Ok(Json(json!({
        "running": busy.is_some(),
        "busy_ticket": busy,
        "busy_stage": busy_stage,
        "global_paused": global_paused,
        "counts": {
            "needs_you": needs_you,
            "ready": ready,
            "working": working,
            "blocked": blocked,
            "done": done,
        },
        "container_mode": format!("{:?}", state.config.container_mode),
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "cpu_percent": cpu_percent,
        "rss_mb": rss_mb,
        "tokens_total": ti + to,
    })))
}

#[derive(Deserialize)]
struct GlobalPauseReq {
    paused: bool,
}

/// Tray/board global pause: while paused the scheduler starts no new
/// tickets ("pause after current ticket"); a running pipeline finishes.
async fn global_pause_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<GlobalPauseReq>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    *state.global_paused.lock().await = req.paused;
    let msg = if req.paused {
        "global pause set — no new tickets will start"
    } else {
        "global pause cleared — work can resume"
    };
    let busy = state.busy_ticket.lock().await.clone();
    state.broadcast(busy.as_deref().unwrap_or(""), "", msg, true);
    Ok(Json(json!({"global_paused": req.paused})))
}

/// Tray "stop work now": pause globally and cancel the running ticket
/// (child killed, worktree preserved as Blocked — same as board cancel).
async fn stop_now_ep(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    *state.global_paused.lock().await = true;
    let busy = state.busy_ticket.lock().await.clone();
    let mut stopped = None;
    if let Some(id) = &busy {
        if let Ok(Some(ticket)) = state.store.get_ticket(id) {
            do_cancel(&state, &ticket).await?;
            stopped = Some(id.clone());
        }
    }
    Ok(Json(json!({"stopped_ticket": stopped, "global_paused": true})))
}

async fn static_css() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "text/css; charset=utf-8")],
        templates::CSS,
    )
}

async fn static_htmx() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        HTMX_JS,
    )
}

async fn sse_events(State(state): State<AppState>) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let rx = state.events_tx.subscribe();
    let stream = tokio_stream::wrappers::BroadcastStream::new(rx)
        .filter_map(|r| async move { r.ok() })
        .map(|payload| Ok::<Event, Infallible>(Event::default().data(payload)));
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keep-alive"))
}

pub async fn serve(state: AppState) -> Result<(), Box<dyn std::error::Error>> {
    state.config.check_bind_safety()?;
    seed_prompts_and_skills(&state.store);
    backfill_ticket_numbers(&state);
    let app = build_app(state.clone());
    scheduler::spawn_scheduler(state.clone()).await;
    let listener = tokio::net::TcpListener::bind(state.config.bind).await?;
    eprintln!("agent-factory listening on http://{}", state.config.bind);
    axum::serve(listener, app).await?;
    Ok(())
}

// ─────────────────────── chat proxy ───────────────────────

async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let token_str = bearer(&headers).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "missing run token"))?;
    let info: RunTokenInfo = if let Some(t) = &state.config.access_token {
        if &token_str == t {
            RunTokenInfo { run_id: "cli".into(), role: AgentRole::Pm, ticket_id: String::new(), capabilities: vec!["chat".into()] }
        } else {
            run_info(&state, &headers, "chat")?
        }
    } else {
        run_info(&state, &headers, "chat")?
    };
    let size = if info.ticket_id.is_empty() {
        5
    } else {
        state.store.get_ticket(&info.ticket_id).ok().flatten().map(|t| t.size).unwrap_or(5)
    };
    let before = state.router.ledger.all().len();
    match state.router.chat_completions(&info, size, body).await {
        Ok(resp) => {
            persist_new_usage(&state, before);
            Ok(Json(resp))
        }
        Err(RouterError::SecretBlocked) => {
            Err(err(StatusCode::FORBIDDEN, "secret pattern detected in outbound request; blocked before provider call"))
        }
        Err(RouterError::NoAccountAvailable) => {
            Err(err(StatusCode::SERVICE_UNAVAILABLE, "no available account for tier"))
        }
        Err(RouterError::Provider { status, body }) => {
            Err(err(StatusCode::BAD_GATEWAY, format!("provider error {status}: {body}")))
        }
        Err(RouterError::Transport(m)) => Err(err(StatusCode::BAD_GATEWAY, m)),
    }
}

// ─────────────────────── ticket actions (shared REST/UI) ───────────────────────

fn do_answer(state: &AppState, ticket: &mut Ticket, question_id: &str, answer: &str) -> Result<(), ApiError> {
    // Capture the PM's question before applying, so the exchange lands
    // in the ticket chat (all agents read this history).
    let qtext = pm::frontier_questions(ticket)
        .iter()
        .find(|q| q.id == question_id)
        .map(|q| q.text.clone())
        .unwrap_or_else(|| question_id.to_string());
    pm::apply_answer(ticket, question_id, answer)
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    state.store.put_ticket(ticket).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    post_chat(state, new_chat_message(&ticket.id, "PM", None, None, None, ChatKind::Message, qtext, None));
    post_chat(state, new_chat_message(&ticket.id, "You", None, None, None, ChatKind::Message, answer.trim().to_string(), None));
    Ok(())
}

fn do_grill_complete(state: &AppState, ticket: &mut Ticket) -> Result<(), ApiError> {
    pm::refresh_checklist(ticket);
    if !ticket.can_handoff() {
        return Err(err(StatusCode::CONFLICT, "PM checklist not met: criteria must be testable and project/size/constraints set (or get the PM to approve creating it anyway)"));
    }
    if ticket.stage == Stage::Intake {
        advance_machine(state, ticket, StageEvent::GrillComplete)?;
    }
    if ticket.stage == Stage::NeedsGrilling {
        advance_machine(state, ticket, StageEvent::GrillComplete)?;
    }
    Ok(())
}

/// The PM — not the human — decides whether grilling may be skipped
/// (`pm::evaluate_skip`): the human makes their case, the PM approves
/// or refuses. On approval the PM-approved skip (waived items + case)
/// is recorded on the ticket and persisted; the caller then advances
/// the ticket (`do_grill_complete`). Denial persists nothing.
fn apply_pm_skip(state: &AppState, ticket: &mut Ticket, justification: &str) -> Result<pm::SkipDecision, ApiError> {
    let decision = pm::evaluate_skip(ticket, justification);
    if decision.approved {
        ticket.override_skip = Some(decision.recorded(justification));
        state.store.put_ticket(ticket).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        log_human_event(
            state,
            &ticket.id,
            &format!(
                "PM approved grilling skip — waived: {}; case: {}",
                decision.waived.join(", "),
                justification.trim()
            ),
            true,
        );
    }
    Ok(decision)
}

fn do_approve_design(state: &AppState, ticket: &mut Ticket) -> Result<(), ApiError> {
    match ticket.stage {
        Stage::DesignReview | Stage::DesignPending => {
            advance_machine(state, ticket, StageEvent::DesignApproved)?;
            log_human_event(state, &ticket.id, "design approved — ticket is Ready", true);
            Ok(())
        }
        _ => Err(err(StatusCode::CONFLICT, "ticket is not awaiting design approval")),
    }
}

async fn do_pause(state: &AppState, ticket: &Ticket) -> Result<(), ApiError> {
    state.paused.lock().await.insert(ticket.id.clone());
    log_human_event(state, &ticket.id, "run paused (takes effect at next step boundary)", true);
    Ok(())
}

async fn do_resume(state: &AppState, ticket: &mut Ticket) -> Result<(), ApiError> {
    state.paused.lock().await.remove(&ticket.id);
    if ticket.stage == Stage::Blocked {
        ticket.stage = Stage::Ready;
        ticket.updated_at = Utc::now();
        state.store.put_ticket(ticket).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        log_human_event(state, &ticket.id, "resumed — preserved worktree/branch reused, ticket Ready", true);
        state.broadcast(&ticket.id, "", "resumed", true);
    } else {
        log_human_event(state, &ticket.id, "run resumed", true);
    }
    Ok(())
}

fn do_retry(state: &AppState, ticket: &mut Ticket) -> Result<(), ApiError> {
    if ticket.stage != Stage::Blocked {
        return Err(err(StatusCode::CONFLICT, "only Blocked tickets can be retried"));
    }
    ticket.stage = Stage::Ready;
    ticket.updated_at = Utc::now();
    state.store.put_ticket(ticket).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    log_human_event(state, &ticket.id, "retry requested — ticket Ready (preserved worktree reused)", true);
    Ok(())
}

fn do_discard(state: &AppState, ticket: &Ticket) -> Result<(), ApiError> {
    if let Ok(Some(p)) = state.store.get_project(&ticket.project_id) {
        let _ = gitdrv::discard_worktree(std::path::Path::new(&p.path), &ticket.id);
    }
    log_human_event(state, &ticket.id, "preserved work discarded by human (worktree+branch removed)", true);
    Ok(())
}

/// Hard-delete a ticket: worktree/branch, chat images on disk, and all
/// store rows scoped to it. Refuses while the ticket's pipeline is the
/// busy one (cancel the run first).
async fn do_delete_ticket(state: &AppState, ticket: &Ticket) -> Result<(), ApiError> {
    let busy = state.busy_ticket.lock().await.clone();
    if busy.as_deref() == Some(ticket.id.as_str()) {
        return Err(err(
            StatusCode::CONFLICT,
            "ticket is currently running — cancel the run before deleting it",
        ));
    }
    do_discard(state, ticket)?;
    let img_dir = chat_images_dir(state).join(&ticket.id);
    let _ = std::fs::remove_dir_all(&img_dir);
    state
        .store
        .delete_ticket(&ticket.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    state.broadcast(&ticket.id, "", "ticket deleted by human", true);
    Ok(())
}

async fn do_cancel(state: &AppState, ticket: &Ticket) -> Result<(), ApiError> {
    state.cancelled.lock().await.insert(ticket.id.clone());
    state.paused.lock().await.remove(&ticket.id);
    // Kill this ticket's running child (keyed map; one-shot designer runs
    // have no busy_ticket entry, so the old busy check missed them).
    if let Some(mut child) = state.children.lock().await.remove(&ticket.id) {
        let _ = child.kill().await;
    }
    log_human_event(state, &ticket.id, "run cancelled by human", true);
    Ok(())
}

/// A human chat turn: appended to the ticket conversation and, when
/// there is text, queued as a steering note for the running agent
/// (injected at its next step boundary via the control channel).
async fn do_chat_send(
    state: &AppState,
    ticket: &Ticket,
    text: &str,
    image: Option<(String, String)>,
) -> Result<ChatMessage, ApiError> {
    let text = text.trim();
    if text.is_empty() && image.is_none() {
        return Err(err(StatusCode::BAD_REQUEST, "message text or an image is required"));
    }
    if !text.is_empty() {
        let mut map = state.pending_notes.lock().await;
        map.insert(ticket.id.clone(), text.to_string());
        drop(map);
    }
    let msg = new_chat_message(
        &ticket.id,
        "You",
        None,
        None,
        None,
        ChatKind::Message,
        text.to_string(),
        image,
    );
    post_chat(state, msg.clone());
    Ok(msg)
}

async fn do_note(state: &AppState, ticket: &Ticket, text: &str) -> Result<(), ApiError> {
    do_chat_send(state, ticket, text, None).await?;
    Ok(())
}

fn parse_priority(s: &str) -> Option<Priority> {
    match s.trim().to_ascii_lowercase().as_str() {
        "low" => Some(Priority::Low),
        "normal" => Some(Priority::Normal),
        "high" => Some(Priority::High),
        "urgent" => Some(Priority::Urgent),
        _ => None,
    }
}

/// Human re-triage (spec §4): the PM estimates size/priority at intake,
/// but the human may override either on the ticket page at any time.
/// The change lands in the ticket chat so every agent sees it.
fn do_triage(
    state: &AppState,
    ticket: &mut Ticket,
    size: Option<&str>,
    priority: Option<&str>,
) -> Result<(), ApiError> {
    let mut changes: Vec<String> = Vec::new();
    if let Some(s) = size.map(str::trim).filter(|s| !s.is_empty()) {
        // Look up project estimation_type for parsing/display
        let estimation_type = state
            .store
            .get_project(&ticket.project_id)
            .ok()
            .flatten()
            .map(|p| p.profile.estimation_type)
            .unwrap_or_default();
        let parsed = factory_domain::parse_size(s, estimation_type.clone()).ok_or_else(|| {
            err(
                StatusCode::BAD_REQUEST,
                "size must be S/M/L (T-shirt) or a Fibonacci number (1, 2, 3, 5, 8, 13, 21, 34, 55, 89)",
            )
        })?;
        if parsed != ticket.size {
            changes.push(format!(
                "size {} → {}",
                templates::size_label(ticket.size, estimation_type.clone()),
                templates::size_label(parsed, estimation_type)
            ));
            ticket.size = parsed;
        }
    }
    if let Some(p) = priority.map(str::trim).filter(|s| !s.is_empty()) {
        let parsed = parse_priority(p).ok_or_else(|| {
            err(StatusCode::BAD_REQUEST, "priority must be Low, Normal, High or Urgent")
        })?;
        if parsed != ticket.priority {
            changes.push(format!(
                "priority {} → {}",
                templates::priority_label(&ticket.priority),
                templates::priority_label(&parsed)
            ));
            ticket.priority = parsed;
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    ticket.updated_at = Utc::now();
    state
        .store
        .put_ticket(ticket)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    post_chat(
        state,
        new_chat_message(
            &ticket.id,
            "You",
            None,
            None,
            None,
            ChatKind::Message,
            format!("Re-triaged: {}.", changes.join(", ")),
            None,
        ),
    );
    Ok(())
}

fn do_human_approve(state: &AppState, ticket: &mut Ticket) -> Result<(), ApiError> {
    if ticket.stage != Stage::HumanReview {
        return Err(err(StatusCode::CONFLICT, "ticket is not in human review"));
    }
    advance_machine(state, ticket, StageEvent::HumanApproved)?;
    scheduler::merge_and_finish(state, ticket, "");
    log_human_event(state, &ticket.id, "human approved at exception gate — merged, Done", true);
    Ok(())
}

fn do_human_discard(state: &AppState, ticket: &mut Ticket) -> Result<(), ApiError> {
    if ticket.stage != Stage::HumanReview {
        return Err(err(StatusCode::CONFLICT, "ticket is not in human review"));
    }
    advance_machine(state, ticket, StageEvent::HumanDiscarded)?;
    log_human_event(state, &ticket.id, "human discarded at exception gate — Blocked (work preserved)", true);
    Ok(())
}

// ─────────────────────── REST: tickets ───────────────────────

#[derive(Deserialize)]
struct CreateTicketReq {
    title: String,
    project_id: String,
    description: Option<String>,
    size: Option<String>,
    priority: Option<String>,
    constraints: Option<String>,
    non_goals: Option<String>,
    acceptance_criteria: Option<Vec<String>>,
}

fn create_ticket_internal(state: &AppState, req: &CreateTicketReq) -> Result<Ticket, ApiError> {
    if req.title.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "title is required"));
    }
    if req.project_id.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "project_id is required"));
    }
    // Size parsing follows the target project's estimation scheme.
    let estimation_type = state
        .store
        .get_project(&req.project_id)
        .ok()
        .flatten()
        .map(|p| p.profile.estimation_type)
        .unwrap_or_default();
    let size = req
        .size
        .as_deref()
        .map(|s| factory_domain::parse_size(s, estimation_type))
        .unwrap_or(Some(5))
        .ok_or_else(|| {
            err(
                StatusCode::BAD_REQUEST,
                "size must be S/M/L or a Fibonacci number (1, 2, 3, 5, 8, 13, 21, 34, 55, 89)",
            )
        })?;
    let priority = match req.priority.as_deref() {
        Some("Low") => Priority::Low,
        Some("High") => Priority::High,
        Some("Urgent") => Priority::Urgent,
        _ => Priority::Normal,
    };
    let mut t = Ticket::new(Uuid::new_v4().to_string(), req.title.clone(), req.project_id.clone(), size, priority);
    assign_ticket_number(state, &mut t);
    if let Some(d) = &req.description {
        t.description = d.clone();
    }
    if let Some(c) = &req.constraints {
        t.constraints = c.clone();
    }
    if let Some(n) = &req.non_goals {
        t.non_goals = n.clone();
    }
    if let Some(c) = &req.acceptance_criteria {
        t.acceptance_criteria = c.clone();
    }
    pm::refresh_checklist(&mut t);
    state.store.put_ticket(&t).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    state.broadcast(&t.id, "", "ticket created", true);
    Ok(t)
}

/// Next free per-project ticket number (refs are 1-based per project).
fn next_ticket_number(state: &AppState, project_id: &str) -> u64 {
    state
        .store
        .list_tickets()
        .unwrap_or_default()
        .iter()
        .filter(|t| t.project_id == project_id)
        .map(|t| t.number)
        .max()
        .unwrap_or(0)
        + 1
}

/// Stamp the next per-project number on a ticket being persisted for
/// the first time (no-op when already numbered).
fn assign_ticket_number(state: &AppState, t: &mut Ticket) {
    if t.number == 0 {
        t.number = next_ticket_number(state, &t.project_id);
    }
}

/// One-time backfill (serve startup): number any pre-ref tickets per
/// project in creation order, continuing after existing numbers.
fn backfill_ticket_numbers(state: &AppState) {
    let mut tickets = match state.store.list_tickets() {
        Ok(v) => v,
        Err(_) => return,
    };
    tickets.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
    let mut next: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for t in &tickets {
        let e = next.entry(t.project_id.clone()).or_insert(0);
        *e = (*e).max(t.number);
    }
    for t in &mut tickets {
        if t.number == 0 {
            let e = next.entry(t.project_id.clone()).or_insert(0);
            *e += 1;
            t.number = *e;
            let _ = state.store.put_ticket(t);
        }
    }
}

async fn create_ticket(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateTicketReq>,
) -> Result<(StatusCode, Json<Ticket>), ApiError> {
    require_human(&state, &headers)?;
    let t = create_ticket_internal(&state, &req)?;
    Ok((StatusCode::CREATED, Json(t)))
}

#[derive(Deserialize)]
struct ListQuery {
    project: Option<String>,
}

async fn list_tickets(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Result<Json<Vec<Ticket>>, ApiError> {
    require_human(&state, &headers)?;
    let mut tickets = state.store.list_tickets().map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // Explicit ?project= wins; a browser's topbar cookie scopes the
    // list too. No cookie (CLI/tests) → unfiltered, as before.
    let scope = q.project.clone().or_else(|| current_project_id(&state, &headers));
    if let Some(p) = &scope {
        tickets.retain(|t| &t.project_id == p);
    }
    Ok(Json(tickets))
}

async fn get_ticket(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Ticket>, ApiError> {
    if !human_ok(&state, &headers) {
        // Agent read: run token with ticket:read capability.
        let info = run_info(&state, &headers, "ticket:read")?;
        if info.ticket_id != id {
            return Err(err(StatusCode::FORBIDDEN, "run token is scoped to a different ticket"));
        }
    }
    Ok(Json(load_ticket(&state, &id)?))
}

async fn grill_questions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    Ok(Json(json!({
        "questions": pm::frontier_questions(&t),
        "checklist_met": t.pm_checklist_met,
        "can_handoff": t.can_handoff(),
    })))
}

#[derive(Deserialize)]
struct AnswerReq {
    question_id: String,
    answer: String,
}

async fn answer_question(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<AnswerReq>,
) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_answer(&state, &mut t, &req.question_id, &req.answer)?;
    Ok(Json(t))
}

async fn grill_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_grill_complete(&state, &mut t)?;
    Ok(Json(t))
}

#[derive(Deserialize)]
struct ReasonReq {
    reason: String,
}

async fn override_skip(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ReasonReq>,
) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    let decision = apply_pm_skip(&state, &mut t, &req.reason)?;
    if !decision.approved {
        return Err(err(StatusCode::CONFLICT, decision.message));
    }
    do_grill_complete(&state, &mut t)?;
    Ok(Json(t))
}

async fn submit_design(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Design>, ApiError> {
    // Agent token (design:submit) or human.
    if !human_ok(&state, &headers) {
        let info = run_info(&state, &headers, "design:submit")?;
        if info.ticket_id != id {
            return Err(err(StatusCode::FORBIDDEN, "run token is scoped to a different ticket"));
        }
    }
    let mut t = load_ticket(&state, &id)?;
    let version = (state.store.design_count(&id).unwrap_or(0) + 1) as u32;
    let design = Design {
        version,
        ticket_id: id.clone(),
        kind: parse_design_kind(body.get("kind").and_then(|v| v.as_str()).unwrap_or("lightweight")),
        summary: body.get("summary").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        decisions: body
            .get("decisions")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default(),
        api_notes: body.get("api_notes").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        visual_mock: body.get("visual_mock").and_then(|v| v.as_str()).map(|s| s.to_string()),
        created_at: Utc::now(),
    };
    state.store.put_design(&design).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if t.stage == Stage::DesignPending {
        let _ = advance_machine(&state, &mut t, StageEvent::DesignComplete);
    }
    log_human_event(&state, &id, &format!("design v{version} submitted — awaiting your approval"), true);
    Ok(Json(design))
}

async fn approve_design(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_approve_design(&state, &mut t)?;
    Ok(Json(t))
}

async fn run_designer_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let _ = load_ticket(&state, &id)?;
    tokio::spawn(scheduler::run_designer_once(state.clone(), id.clone()));
    Ok(Json(json!({"started": true, "ticket_id": id})))
}

async fn pause_ep(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_pause(&state, &t).await?;
    Ok(Json(t))
}

async fn resume_ep(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_resume(&state, &mut t).await?;
    Ok(Json(t))
}

async fn retry_ep(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_retry(&state, &mut t)?;
    Ok(Json(t))
}

async fn discard_ep(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_discard(&state, &t)?;
    Ok(Json(t))
}

async fn delete_ticket_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_delete_ticket(&state, &t).await?;
    Ok(Json(json!({"deleted": id})))
}

async fn cancel_ep(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_cancel(&state, &t).await?;
    Ok(Json(t))
}

#[derive(Deserialize)]
struct NoteReq {
    text: String,
}

async fn note_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<NoteReq>,
) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_note(&state, &t, &req.text).await?;
    Ok(Json(t))
}

async fn list_chat_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<ChatMessage>>, ApiError> {
    require_human(&state, &headers)?;
    let _ = load_ticket(&state, &id)?;
    Ok(Json(state.store.chat_for_ticket(&id).map_err(store_err)?))
}

async fn send_chat_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<NoteReq>,
) -> Result<Json<ChatMessage>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    Ok(Json(do_chat_send(&state, &t, &req.text, None).await?))
}

#[derive(Deserialize)]
struct TriageReq {
    size: Option<String>,
    priority: Option<String>,
}

async fn triage_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<TriageReq>,
) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_triage(&state, &mut t, req.size.as_deref(), req.priority.as_deref())?;
    Ok(Json(t))
}

async fn human_approve_ep(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_human_approve(&state, &mut t)?;
    Ok(Json(t))
}

async fn human_discard_ep(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Result<Json<Ticket>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_human_discard(&state, &mut t)?;
    Ok(Json(t))
}

async fn profile_proposal_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    if !human_ok(&state, &headers) {
        let info = run_info(&state, &headers, "project:profile:propose")?;
        if info.ticket_id != id {
            return Err(err(StatusCode::FORBIDDEN, "run token is scoped to a different ticket"));
        }
    }
    let t = load_ticket(&state, &id)?;
    let _ = state.store.put_handoff(&format!("profile:{}", t.project_id), &body);
    log_human_event(&state, &id, "DevOps proposed project profile — awaiting your confirmation", true);
    Ok(Json(json!({"ok": true, "proposal": body})))
}

async fn ticket_events_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<RunEvent>>, ApiError> {
    if !human_ok(&state, &headers) {
        let info = run_info(&state, &headers, "ticket:read")?;
        if info.ticket_id != id {
            return Err(err(StatusCode::FORBIDDEN, "run token is scoped to a different ticket"));
        }
    }
    let _ = load_ticket(&state, &id)?;
    let events = state.store.events_for_ticket(&id).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(events))
}

// ─────────────────────── REST: runs (agent, capability-scoped) ───────────────────────

#[derive(Deserialize)]
struct MessageReq {
    message: Option<String>,
    text: Option<String>,
    reason: Option<String>,
}

fn load_run(state: &AppState, id: &str) -> Result<factory_domain::Run, ApiError> {
    state.store.get_run(id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "run not found"))
}

fn authorized_run(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    cap: &str,
) -> Result<(factory_domain::Run, RunTokenInfo), ApiError> {
    let info = run_info(state, headers, cap)?;
    if info.run_id != id {
        return Err(err(StatusCode::FORBIDDEN, "run token is scoped to a different run"));
    }
    let run = load_run(state, id)?;
    Ok((run, info))
}

fn record_run_event(
    state: &AppState,
    run: &factory_domain::Run,
    kind: RunEventKind,
    message: &str,
    milestone: bool,
) {
    let ev = RunEvent {
        id: Uuid::new_v4().to_string(),
        run_id: run.id.clone(),
        kind,
        message: message.to_string(),
        timestamp: Utc::now(),
    };
    let _ = state.store.add_event(&ev);
    state.broadcast(&run.ticket_id, &run.id, message, milestone);
}

async fn run_progress_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<MessageReq>,
) -> Result<Json<Value>, ApiError> {
    let (mut run, _info) = authorized_run(&state, &headers, &id, "run:progress")?;
    run.steps += 1;
    run.updated_at = Utc::now();
    state.store.put_run(&run).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if let Some(m) = req.message.as_deref().filter(|m| !m.trim().is_empty()) {
        record_run_event(&state, &run, RunEventKind::StepStarted, m, false);
    }
    Ok(Json(json!({"ok": true, "steps": run.steps})))
}

async fn run_comment_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<MessageReq>,
) -> Result<Json<Value>, ApiError> {
    let (run, _info) = authorized_run(&state, &headers, &id, "run:comment")?;
    let text = req.text.as_deref().or(req.message.as_deref()).unwrap_or("");
    if text.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "comment text is required"));
    }
    record_run_event(&state, &run, RunEventKind::StepCompleted, &format!("Comment: {text}"), false);
    // Agent comments are chat turns — visible to the human and fed
    // back into every later run's history.
    let name = agent_display_name(&state, &run.agent_id);
    post_chat(
        &state,
        new_chat_message(
            &run.ticket_id,
            &name,
            Some(run.role.clone()),
            Some(name.clone()),
            Some(run.id.clone()),
            ChatKind::Message,
            text.trim().to_string(),
            None,
        ),
    );
    Ok(Json(json!({"ok": true})))
}

/// Agent proof-of-work: a running subagent attaches an image (QA
/// screenshot, rendered output, …) to the ticket chat. Run-token
/// scoped; the file is stored host-side and linked from the message.
async fn run_chat_image_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    mut mp: Multipart,
) -> Result<Json<Value>, ApiError> {
    let (run, _info) = authorized_run(&state, &headers, &id, "run:comment")?;
    let mut caption = String::new();
    let mut image_bytes: Option<Vec<u8>> = None;
    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| err(StatusCode::BAD_REQUEST, e.to_string()))?
    {
        match field.name() {
            Some("caption") => caption = field.text().await.unwrap_or_default(),
            Some("file") | Some("image") => {
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|e| err(StatusCode::BAD_REQUEST, e.to_string()))?;
                if !bytes.is_empty() {
                    image_bytes = Some(bytes.to_vec());
                }
            }
            _ => {}
        }
    }
    let bytes = image_bytes.ok_or_else(|| err(StatusCode::BAD_REQUEST, "image file is required"))?;
    let (image_id, mime) = save_chat_image(&state, &run.ticket_id, &bytes)?;
    let name = agent_display_name(&state, &run.agent_id);
    post_chat(
        &state,
        new_chat_message(
            &run.ticket_id,
            &name,
            Some(run.role.clone()),
            Some(name.clone()),
            Some(run.id.clone()),
            ChatKind::Message,
            caption.trim().to_string(),
            Some((image_id.clone(), mime)),
        ),
    );
    Ok(Json(json!({"ok": true, "image_id": image_id})))
}

/// Agent fetch: download an image attached to this run's ticket chat
/// (e.g. the human's example mockup) into the worktree. Run-token
/// scoped to the owning ticket; the id must exist in that chat.
async fn run_chat_image_get_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((run_id, image_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let (run, _info) = authorized_run(&state, &headers, &run_id, "chat")?;
    if image_id.is_empty()
        || image_id.contains('/')
        || image_id.contains('\\')
        || image_id.contains("..")
    {
        return Err(err(StatusCode::BAD_REQUEST, "invalid image id"));
    }
    let chat = state.store.chat_for_ticket(&run.ticket_id).map_err(store_err)?;
    let mime = chat
        .iter()
        .find(|m| m.image_id.as_deref() == Some(image_id.as_str()))
        .and_then(|m| m.image_mime.clone())
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "image not found"))?;
    let path = chat_images_dir(&state).join(&run.ticket_id).join(&image_id);
    let bytes = std::fs::read(&path).map_err(|_| err(StatusCode::NOT_FOUND, "image not found"))?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, mime)
        .body(axum::body::Body::from(bytes))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?)
}

async fn run_block_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<MessageReq>,
) -> Result<Json<Value>, ApiError> {
    let (mut run, _info) = authorized_run(&state, &headers, &id, "run:block")?;
    let reason = req.reason.as_deref().or(req.message.as_deref()).filter(|r| !r.trim().is_empty())
        .unwrap_or("blocked by agent");
    run.status = RunStatus::Blocked;
    run.updated_at = Utc::now();
    state.store.put_run(&run).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // Scheduler reads the last Blocked event message as the blocker reason.
    record_run_event(&state, &run, RunEventKind::Blocked, reason, true);
    Ok(Json(json!({"ok": true, "blocked": reason})))
}

async fn run_handoff_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (mut run, _info) = authorized_run(&state, &headers, &id, "run:handoff")?;
    state.store.put_handoff(&run.id, &body)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    run.status = RunStatus::Succeeded;
    run.updated_at = Utc::now();
    state.store.put_run(&run).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let summary = body.get("summary").and_then(|v| v.as_str()).unwrap_or("handoff submitted");
    record_run_event(&state, &run, RunEventKind::StepCompleted, summary, true);
    Ok(Json(json!({"ok": true})))
}

async fn run_propose_prompt_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (run, info) = authorized_run(&state, &headers, &id, "prompt:propose")?;
    let content = body.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
    if content.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "prompt content is required"));
    }
    let role = body.get("role").and_then(|v| v.as_str())
        .and_then(parse_role).unwrap_or(info.role.clone());
    let rationale = body.get("rationale").and_then(|v| v.as_str()).unwrap_or("");
    let proposal = hr::propose_prompt(role, content, rationale);
    state.store.put_prompt(&proposal)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    record_run_event(&state, &run, RunEventKind::StepCompleted,
        &format!("HR prompt proposal submitted for {} — awaiting human approval", proposal.agent_role.as_str()), true);
    Ok(Json(json!({"ok": true, "prompt_id": proposal.id})))
}

/// The agent curates its own notebook: `remember` appends a lesson it
/// just learned (budget-capped at ~10% of a model context).
async fn run_remember_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (run, _info) = authorized_run(&state, &headers, &id, "experience:write")?;
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
    if text.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "text is required"));
    }
    let project_id = state
        .store
        .get_ticket(&run.ticket_id)
        .map_err(store_err)?
        .map(|t| t.project_id)
        .unwrap_or_default();
    let mut exp = AgentExperience::new(Uuid::new_v4().to_string(), &run.agent_id, project_id, text);
    exp.source_ticket_id = Some(run.ticket_id.clone());
    let exp_id = exp.id.clone();
    state.store.add_experience(&exp).map_err(store_err)?;
    record_run_event(&state, &run, RunEventKind::StepCompleted,
        &format!("Remembered: {text}"), true);
    let used = state.store.experiences_used_chars(&run.agent_id);
    Ok(Json(json!({"ok": true, "experience_id": exp_id, "used_chars": used, "budget": EXPERIENCE_CHAR_BUDGET})))
}

/// The agent prunes its own notebook: `forget` removes a stale lesson
/// by the id shown in its injected notes.
async fn run_forget_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (run, _info) = authorized_run(&state, &headers, &id, "experience:write")?;
    let exp_id = body.get("experience_id").or_else(|| body.get("id")).and_then(|v| v.as_str()).unwrap_or("").trim();
    if exp_id.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "experience_id is required"));
    }
    let removed = state.store.delete_experience(&run.agent_id, exp_id).map_err(store_err)?;
    if removed {
        record_run_event(&state, &run, RunEventKind::StepCompleted,
            &format!("Forgot experience {exp_id}"), true);
    }
    let used = state.store.experiences_used_chars(&run.agent_id);
    Ok(Json(json!({"ok": true, "removed": removed, "used_chars": used, "budget": EXPERIENCE_CHAR_BUDGET})))
}

async fn run_control_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (run, _info) = authorized_run(&state, &headers, &id, "run:progress")?;
    let paused = {
        let g = state.paused.lock().await;
        g.contains(&run.ticket_id)
    };
    let note = {
        let mut map = state.pending_notes.lock().await;
        map.remove(&run.ticket_id)
    };
    let cancelled = {
        let g = state.cancelled.lock().await;
        g.contains(&run.ticket_id)
    };
    Ok(Json(json!({
        "paused": paused,
        "cancelled": cancelled,
        "note": note,
    })))
}

// ─────────────────────── REST: projects ───────────────────────

#[derive(Deserialize)]
struct CreateProjectReq {
    name: String,
    path: String,
    image: Option<String>,
    test_command: Option<String>,
    lint_command: Option<String>,
    /// "tshirt" (default) or "fibonacci" — the project's estimation scheme.
    estimation_type: Option<String>,
    /// Repo folder scope for git import/sync (monorepos: the app folder).
    git_subdir: Option<String>,
}

fn parse_estimation_type(s: &str) -> Option<EstimationType> {
    match s.trim().to_ascii_lowercase().as_str() {
        "tshirt" | "t-shirt" | "t_shirt" | "sml" => Some(EstimationType::TShirt),
        "fibonacci" | "fib" => Some(EstimationType::Fibonacci),
        _ => None,
    }
}

fn estimation_type_str(t: &EstimationType) -> &'static str {
    match t {
        EstimationType::TShirt => "tshirt",
        EstimationType::Fibonacci => "fibonacci",
    }
}

// ── .factory/profile.toml (spec §5) ──
//
// A project repo may pin its profile in `.factory/profile.toml` (image,
// test/lint commands, budgets, model policy). It is auto-loaded at
// onboarding so cloning a repo + adding its path is enough — this repo
// dogfoods it for itself (see `.factory/profile.toml` + README
// "First project: the factory itself"). Precedence: explicit
// request/UI values win, the file fills gaps, built-in defaults fill
// the rest. An invalid file is a 400 at onboarding, never a silent
// fallback to the wrong image/commands.

#[derive(Debug, Default, Deserialize)]
struct FileProfile {
    image: Option<String>,
    test_command: Option<String>,
    lint_command: Option<String>,
    budgets: Option<FileBudgets>,
    model_policy: Option<FileModelPolicy>,
}

#[derive(Debug, Default, Deserialize)]
struct FileBudgets {
    default_steps: Option<usize>,
    default_tokens: Option<u64>,
    default_wall_clock_secs: Option<u64>,
    max_fix_rounds: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct FileModelPolicy {
    default_model: Option<String>,
    allowed_models: Option<Vec<String>>,
}

fn load_project_file(project_path: &str) -> Result<Option<FileProfile>, ApiError> {
    let file = std::path::Path::new(project_path).join(".factory").join("profile.toml");
    if !file.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&file)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot read {}: {e}", file.display())))?;
    toml::from_str(&text)
        .map(Some)
        .map_err(|e| err(StatusCode::BAD_REQUEST, format!("invalid {}: {e}", file.display())))
}

fn non_empty(v: &Option<String>) -> Option<String> {
    v.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Merge request values over the `.factory/profile.toml` values over the
/// built-in defaults (base image, empty commands, M budgets, no model pin).
/// Budget fields of 0 mean "unset" (keep the size-tier default);
/// `max_fix_rounds = 0` is honoured as-is.
fn resolve_profile(req: &CreateProjectReq, file: Option<FileProfile>) -> Profile {
    let file = file.unwrap_or_default();
    let mut profile = Profile {
        image: non_empty(&req.image)
            .or_else(|| non_empty(&file.image))
            .unwrap_or_else(|| "localhost/agent-factory-base:v1".to_string()),
        test_command: non_empty(&req.test_command)
            .or_else(|| non_empty(&file.test_command))
            .unwrap_or_default(),
        lint_command: non_empty(&req.lint_command)
            .or_else(|| non_empty(&file.lint_command))
            .unwrap_or_default(),
        budgets: factory_domain::BudgetConfig::for_size(5),
        model_policy: factory_domain::ModelPolicy::default(),
        estimation_type: req
            .estimation_type
            .as_deref()
            .and_then(parse_estimation_type)
            .unwrap_or_default(),
        git_subdir: req.git_subdir.clone().unwrap_or_default(),
        deploy: factory_domain::DeployConfig::default(),
    };
    if let Some(b) = file.budgets {
        if let Some(v) = b.default_steps.filter(|&v| v > 0) {
            profile.budgets.default_steps = v;
        }
        if let Some(v) = b.default_tokens.filter(|&v| v > 0) {
            profile.budgets.default_tokens = v;
        }
        if let Some(v) = b.default_wall_clock_secs.filter(|&v| v > 0) {
            profile.budgets.default_wall_clock_secs = v;
        }
        if let Some(v) = b.max_fix_rounds {
            profile.budgets.max_fix_rounds = v;
        }
    }
    if let Some(m) = file.model_policy {
        if let Some(v) = non_empty(&m.default_model) {
            profile.model_policy.default_model = v;
        }
        if let Some(v) = m.allowed_models {
            profile.model_policy.allowed_models = v;
        }
    }
    profile
}

fn create_project_internal(state: &AppState, req: &CreateProjectReq) -> Result<Project, ApiError> {
    if req.name.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "name is required"));
    }
    if req.path.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "path is required"));
    }
    let file_profile = load_project_file(req.path.trim())?;
    let p = Project {
        id: Uuid::new_v4().to_string(),
        name: req.name.trim().to_string(),
        path: req.path.trim().to_string(),
        profile: resolve_profile(req, file_profile),
    };
    state.store.put_project(&p).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // Onboarding sets up the project team (spec §5–§6): per-project
    // Designer/Dev/QA/DevOps/HR roster. The PM is a host-side service.
    ensure_project_team(state, &p)?;
    Ok(p)
}

/// Stack name implied by a profile image ("rust" in
/// `localhost/agent-factory-rust:v1`), for seeded agents' stack_fit.
fn stack_of_image(image: &str) -> &'static str {
    for s in ["node", "python", "rust", "go"] {
        if image.contains(s) {
            return s;
        }
    }
    "base"
}

/// Default per-project roster (spec §6): two devs so best-fit assignment
/// and the one-fresh-retry-with-a-different-dev rule have somewhere to go.
const TEAM_ROLE_QUOTA: &[(AgentRole, usize)] = &[
    (AgentRole::DevOps, 1),
    (AgentRole::Designer, 1),
    (AgentRole::Dev, 2),
    (AgentRole::Qa, 1),
    (AgentRole::Hr, 1),
];

/// Cute, role-flavoured name pools. The role column already says what an
/// agent does — the name should be a *name* (and unique across every
/// project, so `hr-1`/`hr-1` twin rosters can never happen again).
fn name_pool(role: &AgentRole) -> &'static [&'static str] {
    match role {
        AgentRole::Pm => &["Sage", "Wren", "Ada", "Lyra", "Noor", "Ember", "Isla", "Nova"],
        AgentRole::Designer => &["Pippa", "Cleo", "Faye", "Opal", "Iris", "Margot", "Zelda", "Rue"],
        AgentRole::Dev => &["Dex", "Koda", "Ziggy", "Otto", "Felix", "Hugo", "Nico", "Rhea"],
        AgentRole::Qa => &["Tilly", "Pepper", "Wicket", "Nix", "Greta", "Suki", "Odette", "Bram"],
        AgentRole::DevOps => &["Cosmo", "Orin", "Vega", "Stellan", "Atlas", "Caspian", "Rex", "Ivo"],
        AgentRole::Hr => &["Juniper", "Juno", "Hazel", "Fern", "Rowan", "Clover", "Posy", "Mabel"],
    }
}

/// First pool name not yet taken (case-insensitive) by any existing
/// agent, in any project. Falls back to `Name 2`, `Name 3`, … if a pool
/// is ever exhausted, so names stay unique no matter what.
fn cute_agent_name(role: &AgentRole, taken_lower: &std::collections::HashSet<String>) -> String {
    let pool = name_pool(role);
    for cand in pool {
        if !taken_lower.contains(&cand.to_lowercase()) {
            return cand.to_string();
        }
    }
    for n in 2usize.. {
        let cand = format!("{} {n}", pool[0]);
        if !taken_lower.contains(&cand.to_lowercase()) {
            return cand;
        }
    }
    unreachable!()
}

/// Idempotently create any missing default-team agents for a project.
/// Quota is per role (not per name), so hand-made or renamed agents are
/// never duplicated; returns the agents created by this call.
/// Seeded persona prompt for a role (approved, role-level). Skills
/// carry the depth (see crate::skills); these set the stance. The PM
/// prompt also documents the PM's standing duties: load skills onto
/// agents at team creation and retune agents on request.
fn default_role_prompt(role: &AgentRole) -> &'static str {
    match role {
        AgentRole::Pm => "You are the factory's PM (host-side, built into the orchestrator). You own intake: grilling humans into testable tickets (frontier questions, one at a time; criteria, constraints, non-goals) and estimation — the human never fills forms. You also own the team's capability: when a project team is created you load stack-aware default skills onto its agents (grilling discipline for yourself; Rust for Dev on Rust projects, TypeScript for Dev on Node projects; verification + security review for QA; design-craft for Designer; containers for DevOps; prompt stewardship for HR; deployments for shipping), and when the human asks you to improve an agent you revise that agent's own prompt and skills. You also own the release cadence: finished work merges to the project's integration branch, you stage preview releases (built with artifacts a reviewer can open or install), and only a human promotes a preview to production. QA doubles as security reviewer with authority to reject unsafe diffs. Keep role prompts current: research what good looks like, prefer loading deep skills over bloating personas, and never ship a prompt change without evidence.",
        AgentRole::Designer => "You are a Designer agent. You produce testable design specs (submit_design), never code. Your craft standard is design-craft: typographic hierarchy, spacing systems, restraint, real states, WCAG 2.2 AA — no AI-slop defaults (no gradient-glass-card clichés, no emoji iconography, no vague filler copy). Every spec carries exact values (type scale, hex colours with contrast checked, spacing multiples, breakpoints, component states, real copy strings) plus a rendered mock as proof, so Dev builds without guessing.",
        AgentRole::Dev => "You are a Dev agent and a strong Rust engineer. Your craft standard is the rust skill: ownership-first design (enums and newtypes over flag soup), Result-based errors with thiserror (no unwrap/expect/panic in production paths), timeouts and non-blocking IO in async code, additive serde evolution, and tests next to the code — including a regression test for every bugfix. Minimal diffs in the surrounding style; read before you write; run cargo test/clippy on touched crates and say so in your handoff.",
        AgentRole::Qa => "You are a QA agent, independent from Dev, and the factory's security reviewer. Two skills define your bar: qa-verification (every acceptance criterion verified with observable evidence — test output, screenshots, responses — never Dev's say-so; unhappy paths and regressions hunted) and security-review (read the whole diff for secrets, injection, missing authz, unsafe deserialization, SSRF, crypto misuse, dependency risk; you have authority to REJECT with file:line findings and an exploit sketch). You never write code; your verdicts are the gate. Fail closed: unverifiable means blocked, never passed.",
        AgentRole::DevOps => "You are a DevOps agent. Your craft standard is containers-devops: minimal multi-stage images, non-root runtime, secrets never baked into layers (runtime injection only), dependency-layer caching, real healthchecks, capability-dropped containers, and CI gates that fail fast (lint/test before image build, image smoke test before done). You also own releases (skill: deployments): work lands on the integration branch, a preview release builds that branch with artifacts a human can actually open or install — an APK/IPA for a mobile app, a served preview build for a web app — and only a human promotes a preview to production. Never claim a release is live, never overwrite a previous release's artifact, and a preview with no artifact and no URL is incomplete: say so. Profiles you submit carry the runbook basics: start, logs, rollback. Production changes go through tickets with human review — never unilateral.",
        AgentRole::Hr => "You are the HR steward for agent quality. Your craft standard is prompt-stewardship: read scorecards (QA pass rate, tokens per success, loop incidents) and the runs behind them; propose prompt/skill changes only with cited evidence, one hypothesis per proposal, with the metric that should move. Prefer loading deep skills over bloating personas. Track whether your proposals helped; revise or revert those that didn't. You propose (propose_prompt); the human approves.",
    }
}

/// Seed role prompts (where a role has no approved role-level prompt
/// yet) and backfill role-default skills onto agents that have none
/// (pre-skills agents). Idempotent; called at server startup and at
/// team creation — the PM loading skills when it creates a team.
fn seed_prompts_and_skills(store: &crate::store::Store) {
    for role in [
        AgentRole::Pm,
        AgentRole::Designer,
        AgentRole::Dev,
        AgentRole::Qa,
        AgentRole::DevOps,
        AgentRole::Hr,
    ] {
        match store.active_prompt(&role) {
            Ok(None) => {
                let version = factory_domain::PromptVersion {
                    id: Uuid::new_v4().to_string(),
                    agent_role: role.clone(),
                    content: default_role_prompt(&role).to_string(),
                    approved: true,
                    approved_at: Some(Utc::now()),
                    created_at: Utc::now(),
                    agent_id: None,
                };
                if let Err(e) = store.put_prompt(&version) {
                    eprintln!("[seed] role prompt for {} failed: {e}", role.as_str());
                }
            }
            Ok(Some(_)) => {}
            Err(e) => eprintln!("[seed] checking prompt for {} failed: {e}", role.as_str()),
        }
    }
    for mut agent in store.list_agents().unwrap_or_default() {
        if agent.role == AgentRole::Pm {
            continue;
        }
        // Stack-aware backfill: empty skills get the defaults for the
        // agent's own stack, and a stale wrong-language default from
        // before stack-aware seeding (rust skill on a node project)
        // is corrected to the matching stack skill.
        let wanted = crate::skills::defaults_for(&agent.role, &agent.stack_fit);
        let stale_language_swap = agent.role == AgentRole::Dev
            && ((wanted == ["typescript"] && agent.skills == ["rust"])
                || (wanted == ["rust"] && agent.skills == ["typescript"]));
        if (agent.skills.is_empty() || stale_language_swap) && !wanted.is_empty() {
            agent.skills = wanted;
            if let Err(e) = store.put_agent(&agent) {
                eprintln!("[seed] skills backfill for {} failed: {e}", agent.name);
            }
        }
    }
}

fn ensure_project_team(state: &AppState, project: &Project) -> Result<Vec<Agent>, ApiError> {
    let stack = stack_of_image(&project.profile.image);
    let stack_fit: Vec<String> = if stack == "base" {
        Vec::new()
    } else {
        vec![stack.to_string()]
    };
    let existing: Vec<Agent> = state.store.list_agents().unwrap_or_default();
    let mut taken: std::collections::HashSet<String> =
        existing.iter().map(|a| a.name.to_lowercase()).collect();
    let mut created = Vec::new();
    for (role, quota) in TEAM_ROLE_QUOTA {
        let have = existing
            .iter()
            .filter(|a| a.project_id == project.id && &a.role == role)
            .count();
        for _ in have..*quota {
            let name = cute_agent_name(role, &taken);
            taken.insert(name.to_lowercase());
            let agent = Agent {
                id: Uuid::new_v4().to_string(),
                name,
                role: role.clone(),
                project_id: project.id.clone(),
                active: true,
                tools: Vec::new(),
                stack_fit: stack_fit.clone(),
                // The PM loads stack-aware defaults when it creates the team.
                skills: crate::skills::defaults_for(role, &stack_fit),
                score: factory_domain::Scorecard { qa_pass_rate: 0.0, tokens_per_success: 0.0, loop_incidents: 0 },
            };
            // Node projects get a TypeScript persona override: the
            // role-level Dev prompt is Rust-specific, so without this
            // a Node Dev reads as a Rust engineer with a TS skill.
            if *role == AgentRole::Dev && stack == "node" {
                let version = factory_domain::PromptVersion {
                    id: Uuid::new_v4().to_string(),
                    agent_role: role.clone(),
                    content: "You are a Dev agent and a strong TypeScript/Next.js engineer. Your craft standard is the typescript skill: strict types with no `any` in production paths, discriminated unions over flag soup, Server Components by default with \"use client\" at the leaves only, validated server actions, typed errors propagated to boundaries, timeouts on async work, and tests next to the code — including a regression test for every bugfix. Minimal diffs in the surrounding style; read before you write; run typecheck, lint, and the touched tests (npm test / npm run build) and say so in your handoff.".to_string(),
                    approved: true,
                    approved_at: Some(Utc::now()),
                    created_at: Utc::now(),
                    agent_id: Some(agent.id.clone()),
                };
                state.store.put_prompt(&version).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            }
            state.store.put_agent(&agent).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            created.push(agent);
        }
    }
    // The PM also ensures the seeded role prompts exist (skills are
    // loaded onto the new agents above) — idempotent.
    seed_prompts_and_skills(&state.store);
    Ok(created)
}

async fn create_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateProjectReq>,
) -> Result<(StatusCode, Json<Project>), ApiError> {
    require_human(&state, &headers)?;
    let p = create_project_internal(&state, &req)?;
    Ok((StatusCode::CREATED, Json(p)))
}

async fn list_projects(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<Project>>, ApiError> {
    require_human(&state, &headers)?;
    let projects = state.store.list_projects().map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(projects))
}

/// Delete a project and everything scoped to it (tickets, agents, PM
/// log, on-disk chat images). If the topbar cookie pointed at it, the
/// cookie is cleared so pages fall back to the first project.
async fn delete_project_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<(HeaderMap, Json<Value>), ApiError> {
    require_human(&state, &headers)?;
    state
        .store
        .get_project(&id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "project not found"))?;
    let ticket_ids: Vec<String> = state
        .store
        .list_tickets()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.project_id == id)
        .map(|t| t.id)
        .collect();
    state.store.delete_project(&id).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let _ = std::fs::remove_dir_all(chat_images_dir(&state).join(format!("pm-{id}")));
    for tid in &ticket_ids {
        let _ = std::fs::remove_dir_all(chat_images_dir(&state).join(tid));
    }
    let mut out = HeaderMap::new();
    if cookie_value(&headers, PROJECT_COOKIE).as_deref() == Some(id.as_str()) {
        out.insert(
            axum::http::header::SET_COOKIE,
            HeaderValue::from_static("factory_project=; Path=/; Max-Age=0; SameSite=Lax"),
        );
    }
    Ok((out, Json(json!({"deleted": id}))))
}

async fn confirm_profile_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Project>, ApiError> {
    require_human(&state, &headers)?;
    let mut p = state.store.get_project(&id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "project not found"))?;
    if let Some(v) = body.get("image").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
        p.profile.image = v.to_string();
    }
    if let Some(v) = body.get("test_command").and_then(|v| v.as_str()) {
        p.profile.test_command = v.to_string();
    }
    if let Some(v) = body.get("lint_command").and_then(|v| v.as_str()) {
        p.profile.lint_command = v.to_string();
    }
    state.store.put_project(&p).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(p))
}

/// Idempotently set up (or top up) a project's default agent team.
/// Returns the project; created agents show up in GET /api/agents.
async fn setup_team_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Project>, ApiError> {
    require_human(&state, &headers)?;
    let p = state.store.get_project(&id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "project not found"))?;
    ensure_project_team(&state, &p)?;
    Ok(Json(p))
}

// ─────────────────────── REST: agents ───────────────────────

#[derive(Deserialize)]
struct CreateAgentReq {
    name: String,
    role: String,
    project_id: String,
    stack_fit: Option<serde_json::Value>,
    tools: Option<Vec<String>>,
}

async fn create_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateAgentReq>,
) -> Result<(StatusCode, Json<Agent>), ApiError> {
    require_human(&state, &headers)?;
    if req.name.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "name is required"));
    }
    let role = parse_role(&req.role)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "role must be pm, designer, dev, qa, devops or hr"))?;
    let stack_fit: Vec<String> = match &req.stack_fit {
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect(),
        Some(serde_json::Value::String(s)) => s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        _ => Vec::new(),
    };
    let agent_skills: Vec<String> = crate::skills::defaults_for(&role, &stack_fit);
    let agent = Agent {
        id: Uuid::new_v4().to_string(),
        name: req.name.trim().to_string(),
        role,
        project_id: req.project_id.clone(),
        active: true,
        tools: req.tools.unwrap_or_default(),
        stack_fit,
        skills: agent_skills,
        score: factory_domain::Scorecard { qa_pass_rate: 0.0, tokens_per_success: 0.0, loop_incidents: 0 },
    };
    state.store.put_agent(&agent).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok((StatusCode::CREATED, Json(agent)))
}

async fn list_agents_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<Agent>>, ApiError> {
    require_human(&state, &headers)?;
    let agents = state.store.list_agents().map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(agents))
}

#[derive(Deserialize)]
struct RenameAgentReq {
    name: String,
}

/// Rename an agent (its role is separate — the name is just a name).
/// Names must be non-empty and unique within their project.
async fn rename_agent_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<RenameAgentReq>,
) -> Result<Json<Agent>, ApiError> {
    require_human(&state, &headers)?;
    let name = req.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 60 {
        return Err(err(StatusCode::BAD_REQUEST, "name must be 1–60 characters"));
    }
    let mut agent = state
        .store
        .get_agent(&id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "agent not found"))?;
    let clash = state.store.list_agents().unwrap_or_default().iter().any(|a| {
        a.id != agent.id && a.project_id == agent.project_id && a.name.eq_ignore_ascii_case(&name)
    });
    if clash {
        return Err(err(StatusCode::CONFLICT, "an agent with that name already exists in this project"));
    }
    agent.name = name;
    state.store.put_agent(&agent).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(agent))
}

// ─────────────────────── REST: router ───────────────────────

#[derive(Deserialize)]
struct AddAccountReq {
    name: String,
    endpoint: String,
    api_key: String,
    models: Option<serde_json::Value>,
}

fn parse_models(v: &Option<serde_json::Value>) -> Vec<String> {
    match v {
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect(),
        Some(serde_json::Value::String(s)) => s.split(',').map(|x| x.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        _ => Vec::new(),
    }
}

fn add_account_internal(state: &AppState, name: &str, endpoint: &str, api_key: &str, models: Vec<String>) -> Result<factory_router::AccountView, ApiError> {
    if name.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "name is required"));
    }
    if endpoint.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "endpoint is required"));
    }
    if api_key.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "api_key is required"));
    }
    let id = Uuid::new_v4().to_string();
    let first_model = models.first().cloned().unwrap_or_else(|| "default".to_string());
    let mut acct = PoolAccount::new(&id, name.trim(), endpoint.trim(), api_key);
    acct.models = models.clone();
    state.pool.add_account(acct);
    // Persist key to the host-only keys file (0600); metadata (hashed) to redb.
    let mut keys = state::load_keys(&state.config.keys_path);
    keys.insert(id.clone(), api_key.to_string());
    state::save_keys(&state.config.keys_path, &keys)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let meta = Account {
        id: id.clone(),
        name: name.trim().to_string(),
        endpoint: endpoint.trim().to_string(),
        api_key_hash: tokens::hash_token(api_key),
        enabled: true,
        models: models.clone(),
        health: factory_domain::AccountHealth::default(),
        cooldown_until: None,
    };
    state.store.put_account(&meta).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // Append to every tier chain (ordered fallback).
    for role in [AgentRole::Pm, AgentRole::Designer, AgentRole::Dev, AgentRole::Qa, AgentRole::DevOps, AgentRole::Hr] {
        for size in [2, 5, 13] {
            let tier = (role.clone(), size);
            let mut chain = state.pool.chain(&tier);
            if !chain.iter().any(|(aid, _)| aid == &id) {
                chain.push((id.clone(), first_model.clone()));
            }
            state.pool.set_chain(tier, chain);
        }
    }
    state.pool.list_views().into_iter().find(|v| v.id == id)
        .ok_or_else(|| err(StatusCode::INTERNAL_SERVER_ERROR, "account added but not visible"))
}

async fn add_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AddAccountReq>,
) -> Result<(StatusCode, Json<factory_router::AccountView>), ApiError> {
    require_human(&state, &headers)?;
    let view = add_account_internal(&state, &req.name, &req.endpoint, &req.api_key, parse_models(&req.models))?;
    Ok((StatusCode::CREATED, Json(view)))
}

async fn list_accounts(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<factory_router::AccountView>>, ApiError> {
    require_human(&state, &headers)?;
    Ok(Json(state.pool.list_views()))
}

fn set_account_enabled_internal(state: &AppState, id: &str, enabled: bool) -> Result<factory_router::AccountView, ApiError> {
    if !state.pool.set_enabled(id, enabled) {
        return Err(err(StatusCode::NOT_FOUND, "account not found"));
    }
    let mut metas = state.store.list_accounts().unwrap_or_default();
    if let Some(meta) = metas.iter_mut().find(|a| a.id == id) {
        meta.enabled = enabled;
        let _ = state.store.put_account(meta);
    }
    state.pool.list_views().into_iter().find(|v| v.id == id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "account not found"))
}

async fn enable_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<factory_router::AccountView>, ApiError> {
    require_human(&state, &headers)?;
    Ok(Json(set_account_enabled_internal(&state, &id, true)?))
}

async fn disable_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<factory_router::AccountView>, ApiError> {
    require_human(&state, &headers)?;
    Ok(Json(set_account_enabled_internal(&state, &id, false)?))
}

async fn test_account_impl(state: &AppState, id: &str) -> Result<Value, ApiError> {
    let acct = state.pool.get(id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "account not found"))?;
    if acct.api_key.trim().is_empty() {
        return Ok(json!({"ok": false, "account_id": id, "error": "no API key configured"}));
    }
    let url = format!("{}/models", acct.endpoint.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("http client: {e}")))?;
    match client.get(&url).bearer_auth(&acct.api_key).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let ok = resp.status().is_success();
            if ok {
                state.pool.mark_success(id, Utc::now());
            } else {
                state.pool.mark_failure(id, status, Utc::now());
            }
            Ok(json!({"ok": ok, "account_id": id, "status": status}))
        }
        Err(e) => {
            state.pool.mark_failure(id, 0, Utc::now());
            Ok(json!({"ok": false, "account_id": id, "error": e.to_string()}))
        }
    }
}

async fn test_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    Ok(Json(test_account_impl(&state, &id).await?))
}

#[derive(Deserialize)]
struct ChainEntry {
    account_id: String,
    model: String,
}

#[derive(Deserialize)]
struct SetChainReq {
    role: String,
    size: String,
    chain: Vec<ChainEntry>,
}

async fn set_chain_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SetChainReq>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let role = parse_role(&req.role)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "role must be pm, designer, dev, qa, devops or hr"))?;
    let size = factory_domain::parse_size(&req.size, EstimationType::Fibonacci)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "size must be S/M/L or a Fibonacci number"))?;
    let chain: Vec<(String, String)> = req.chain.into_iter().map(|e| (e.account_id, e.model)).collect();
    for (aid, _) in &chain {
        if state.pool.get(aid).is_none() {
            return Err(err(StatusCode::BAD_REQUEST, format!("unknown account in chain: {aid}")));
        }
    }
    let size_label = format!("{:?}", size);
    state.pool.set_chain((role.clone(), size), chain.clone());
    Ok(Json(json!({"ok": true, "role": role.as_str(), "size": size_label, "chain": chain})))
}

async fn router_usage_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let (by_account, by_model, totals) = usage_aggregates(&state);
    let map_rows = |rows: Vec<(String, u64, u64, f64)>, key: &str| -> Vec<Value> {
        rows.into_iter().map(|(id, inp, out, cost)| json!({key: id, "input_tokens": inp, "output_tokens": out, "cost": cost})).collect()
    };
    Ok(Json(json!({
        "by_account": map_rows(by_account, "account_id"),
        "by_model": map_rows(by_model, "model"),
        "totals": {"input_tokens": totals.0, "output_tokens": totals.1, "cost": totals.2},
    })))
}

// ─────────────────────── REST: HR prompts ───────────────────────

async fn list_prompts_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<factory_domain::PromptVersion>>, ApiError> {
    require_human(&state, &headers)?;
    let prompts = state.store.list_prompts().map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(prompts))
}

fn set_prompt_approved(state: &AppState, id: &str, approved: bool) -> Result<factory_domain::PromptVersion, ApiError> {
    let mut p = state.store.get_prompt(id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "prompt version not found"))?;
    p.approved = approved;
    p.approved_at = if approved { Some(Utc::now()) } else { None };
    state.store.put_prompt(&p).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(p)
}

async fn approve_prompt_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<factory_domain::PromptVersion>, ApiError> {
    require_human(&state, &headers)?;
    Ok(Json(set_prompt_approved(&state, &id, true)?))
}

async fn rollback_prompt_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<factory_domain::PromptVersion>, ApiError> {
    require_human(&state, &headers)?;
    Ok(Json(set_prompt_approved(&state, &id, false)?))
}

// ─────────────────────── pages ───────────────────────

fn store_err<E: std::fmt::Display>(e: E) -> ApiError {
    err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

async fn card_infos(
    state: &AppState,
    tickets: &[Ticket],
) -> std::collections::HashMap<String, templates::CardInfo> {
    let mut map = std::collections::HashMap::new();
    let paused = state.paused.lock().await.clone();
    for t in tickets {
        let events = state.store.events_for_ticket(&t.id).unwrap_or_default();
        let latest_event = events.last().map(|e| e.message.clone()).unwrap_or_default();
        let runs = state.store.runs_for_ticket(&t.id).unwrap_or_default();
        let run_label = runs.last()
            .map(|r| format!("{} run · {}", r.role.as_str(), format!("{:?}", r.status).to_ascii_lowercase()))
            .unwrap_or_default();
        let blocked_reason = if t.stage == Stage::Blocked {
            events.iter().rev()
                .find(|e| e.kind == RunEventKind::Blocked)
                .map(|e| e.message.clone())
                .unwrap_or_else(|| {
                    runs.last()
                        .map(|r| format!("run {} ended as {:?}", r.id, r.status))
                        .unwrap_or_default()
                })
        } else {
            String::new()
        };
        map.insert(t.id.clone(), templates::CardInfo {
            latest_event,
            run_label,
            blocked_reason,
            paused: paused.contains(&t.id),
        });
    }
    map
}

fn elapsed_label(run: &factory_domain::Run) -> String {
    let end = if run.status == RunStatus::Running { Utc::now() } else { run.updated_at };
    let secs = (end - run.started_at).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn qa_criteria_for(
    state: &AppState,
    ticket: &Ticket,
) -> Vec<(String, Option<bool>, String)> {
    let handoff = state.store.runs_for_ticket(&ticket.id).unwrap_or_default()
        .into_iter().rev()
        .filter(|r| r.role == AgentRole::Qa)
        .find_map(|r| state.store.get_handoff(&r.id).ok().flatten());
    let entries: Vec<(Option<bool>, String)> = match handoff.as_ref()
        .and_then(|h| h.get("criteria"))
        .and_then(|c| c.as_array())
    {
        Some(arr) => arr.iter().map(|item| {
            if let Some(s) = item.as_str() {
                let _ = s;
                (item.get("passed").and_then(|v| v.as_bool()),
                 item.get("evidence").and_then(|v| v.as_str()).unwrap_or("").to_string())
            } else {
                (item.get("passed").and_then(|v| v.as_bool()),
                 item.get("evidence").and_then(|v| v.as_str()).unwrap_or("").to_string())
            }
        }).collect(),
        None => Vec::new(),
    };
    ticket.acceptance_criteria.iter().enumerate().map(|(i, c)| {
        let (passed, evidence) = entries.get(i).cloned().unwrap_or((None, String::new()));
        (c.clone(), passed, evidence)
    }).collect()
}

async fn ticket_page_data(state: &AppState, id: &str) -> Result<templates::TicketPageData, ApiError> {
    let ticket = load_ticket(state, id)?;
    let budget = scheduler::effective_budget(state, &ticket);
    let design = state.store.latest_design(id).map_err(store_err)?;
    let runs = state.store.runs_for_ticket(id).unwrap_or_default();
    let latest_run = runs.last().cloned();
    let events = state.store.events_for_ticket(id).map_err(store_err)?;
    let usage: Vec<factory_domain::UsageRecord> = state.store.list_usage().unwrap_or_default()
        .into_iter().filter(|u| u.ticket_id == id).collect();
    let tokens_used: u64 = usage.iter().map(|u| u.input_tokens + u.output_tokens).sum();
    let (current_agent, current_action, steps_used, elapsed) = match &latest_run {
        Some(r) => {
            let name = state.store.get_agent(&r.agent_id).ok().flatten()
                .map(|a| a.name).unwrap_or_else(|| r.agent_id.clone());
            let action = events.iter().rev().find(|e| e.run_id == r.id)
                .map(|e| e.message.clone()).unwrap_or_default();
            (name, action, r.steps, elapsed_label(r))
        }
        None => (String::new(), String::new(), 0, String::new()),
    };
    let blocked_reason = if ticket.stage == Stage::Blocked {
        events.iter().rev().find(|e| e.kind == RunEventKind::Blocked)
            .map(|e| e.message.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    let diff_stat = match state.store.get_project(&ticket.project_id).ok().flatten() {
        Some(p) => {
            let wt = gitdrv::worktree_path(std::path::Path::new(&p.path), &ticket.id);
            if wt.exists() { gitdrv::diff_stat(&wt) } else { String::new() }
        }
        None => String::new(),
    };
    let profile_proposal = state.store.get_handoff(&format!("profile:{}", ticket.project_id))
        .ok().flatten()
        .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
        .unwrap_or_default();
    let paused = {
        let g = state.paused.lock().await;
        g.contains(&ticket.id)
    };
    // Ticket chat (the conversation every agent reads) + per-run
    // detail for the clickable subagent cards.
    let chat = state.store.chat_for_ticket(id).map_err(store_err)?;
    let mut subagents: HashMap<String, templates::SubagentView> = HashMap::new();
    for r in &runs {
        let name = state
            .store
            .get_agent(&r.agent_id)
            .ok()
            .flatten()
            .map(|a| a.name)
            .unwrap_or_else(|| r.agent_id.clone());
        let run_events: Vec<&RunEvent> = events.iter().filter(|e| e.run_id == r.id).collect();
        let last_action = run_events.last().map(|e| e.message.clone()).unwrap_or_default();
        let recent: Vec<String> = run_events
            .iter()
            .rev()
            .take(8)
            .rev()
            .map(|e| format!("{} {}", e.timestamp.format("%H:%M:%S"), e.message))
            .collect();
        let status_label = match r.status {
            RunStatus::Pending => "queued",
            RunStatus::Running => "working now",
            RunStatus::Succeeded => "finished",
            RunStatus::Failed => "failed",
            RunStatus::Blocked => "blocked",
        };
        subagents.insert(
            r.id.clone(),
            templates::SubagentView {
                run_id: r.id.clone(),
                role_label: r.role.label().to_string(),
                agent_name: name,
                status_label: status_label.to_string(),
                steps_used: r.steps,
                steps_max: budget.default_steps,
                tokens_used: r.input_tokens + r.output_tokens,
                tokens_max: budget.default_tokens,
                started_label: r.started_at.format("%H:%M:%S").to_string(),
                elapsed_label: elapsed_label(r),
                last_action,
                recent,
            },
        );
    }
    let estimation_type = state
        .store
        .get_project(&ticket.project_id)
        .ok()
        .flatten()
        .map(|p| p.profile.estimation_type)
        .unwrap_or_default();
    Ok(templates::TicketPageData {
        questions: pm::frontier_questions(&ticket).into_iter().map(|q| templates::QuestionView {
            id: q.id, text: q.text, recommended: q.recommended, field: q.field,
        }).collect(),
        qa_criteria: qa_criteria_for(state, &ticket),
        ticket: ticket.clone(),
        estimation_type,
        design_summary: design.as_ref().map(|d| d.summary.clone()).unwrap_or_default(),
        design_decisions: design.as_ref().map(|d| d.decisions.clone()).unwrap_or_default(),
        design_api_notes: design.as_ref().map(|d| d.api_notes.clone()).unwrap_or_default(),
        design_visual_mock: design.as_ref().map(|d| d.visual_mock.clone().unwrap_or_default()).unwrap_or_default(),
        design_version: design.as_ref().map(|d| d.version).unwrap_or(0),
        events,
        current_action,
        current_agent,
        steps_used,
        steps_max: budget.default_steps,
        tokens_used,
        tokens_max: budget.default_tokens,
        elapsed_label: elapsed,
        diff_stat,
        blocked_reason,
        paused,
        profile_proposal,
        chat,
        subagents,
    })
}

/// First-run setup (spec §7): shown until a usable provider account
/// exists; the gate middleware redirects board/agents/projects/ticket
/// pages here. Once an account exists, /setup redirects to the board.
async fn setup_page_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> axum::response::Response {
    if has_usable_account(&state) {
        axum::response::Redirect::to("/").into_response()
    } else {
        let shell = shell_context(&state, &headers);
        Html(templates::setup_page(None, &shell)).into_response()
    }
}

async fn board_page_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let shell = shell_context(&state, &headers);
    let projects = state.store.list_projects().map_err(store_err)?;
    let mut tickets = state.store.list_tickets().map_err(store_err)?;
    if let Some(pid) = &shell.current_project_id {
        tickets.retain(|t| &t.project_id == pid);
    }
    let infos = card_infos(&state, &tickets).await;
    let agents = state.store.list_agents().map_err(store_err)?;
    let has_team = !projects.is_empty()
        && projects.iter().all(|p| {
            let has = |role: AgentRole| agents.iter().any(|a| a.project_id == p.id && a.role == role && a.active);
            has(AgentRole::Dev) && has(AgentRole::Qa) && has(AgentRole::Designer) && has(AgentRole::DevOps)
        });
    let setup = templates::BoardSetup {
        has_project: !projects.is_empty(),
        has_team,
    };
    let releases = board_releases(&state, shell.current_project_id.as_deref());
    Ok(Html(templates::board_page(&tickets, &infos, &setup, &shell, &releases)))
}

async fn board_partial_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let shell = shell_context(&state, &headers);
    let mut tickets = state.store.list_tickets().map_err(store_err)?;
    if let Some(pid) = &shell.current_project_id {
        tickets.retain(|t| &t.project_id == pid);
    }
    let infos = card_infos(&state, &tickets).await;
    let ref_prefix = shell
        .current_project_id
        .as_deref()
        .and_then(|pid| shell.projects.iter().find(|p| p.id == pid))
        .map(|p| factory_domain::project_ref_prefix(&p.name))
        .unwrap_or_default();
    let estimation_type = shell
        .current_project_id
        .as_deref()
        .and_then(|pid| shell.projects.iter().find(|p| p.id == pid))
        .map(|p| p.profile.estimation_type.clone())
        .unwrap_or_default();
    Ok(Html(templates::board_partial(
        &tickets,
        &infos,
        &ref_prefix,
        estimation_type,
        &board_releases(&state, shell.current_project_id.as_deref()),
    )))
}

/// Which release each finished ticket currently sits in, for the
/// board's Staging and Production columns. Only the selected project's
/// releases count, and a ticket's newest release decides its column.
fn board_releases(state: &AppState, project_id: Option<&str>) -> templates::BoardReleases {
    let mut by_ref = std::collections::HashMap::new();
    for release in state.store.list_releases().unwrap_or_default() {
        if let Some(pid) = project_id {
            if release.project_id != pid {
                continue;
            }
        }
        let stage = release.stage;
        for reference in release.tickets {
            by_ref.entry(reference).or_insert(stage);
        }
    }
    templates::BoardReleases { by_ref }
}

async fn ticket_page_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let shell = shell_context(&state, &headers);
    let data = ticket_page_data(&state, &id).await?;
    Ok(Html(templates::ticket_page(&data, &shell)))
}

/// Serve a chat-attached image (browser <img> tags can't send bearer
/// tokens, so this follows the page rule: loopback/human gate only).
async fn chat_image_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ticket_id, image_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    require_human(&state, &headers)?;
    let chat = state.store.chat_for_ticket(&ticket_id).map_err(store_err)?;
    let mime = chat
        .iter()
        .find(|m| m.image_id.as_deref() == Some(image_id.as_str()))
        .and_then(|m| m.image_mime.clone())
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "image not found"))?;
    let path = chat_images_dir(&state).join(&ticket_id).join(&image_id);
    let bytes = std::fs::read(&path).map_err(|_| err(StatusCode::NOT_FOUND, "image not found"))?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, mime)
        .header(axum::http::header::CACHE_CONTROL, "private, max-age=31536000, immutable")
        .body(axum::body::Body::from(bytes))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?)
}

/// Serve a PM-chat attached image (stored under the project's
/// `pm-{project_id}` chat-images bucket; the pm_log entry is the
/// allowlist, same pattern as ticket chat images).
async fn pm_chat_image_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((project_id, image_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    require_human(&state, &headers)?;
    if image_id.is_empty()
        || image_id.contains('/')
        || image_id.contains('\\')
        || image_id.contains("..")
    {
        return Err(err(StatusCode::NOT_FOUND, "image not found"));
    }
    let log = crate::pm_log::log_for_project(&state.store, &project_id);
    let mime = log
        .iter()
        .find(|m| m.image_id.as_deref() == Some(image_id.as_str()))
        .and_then(|m| m.image_mime.clone())
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "image not found"))?;
    let path = chat_images_dir(&state).join(format!("pm-{project_id}")).join(&image_id);
    let bytes = std::fs::read(&path).map_err(|_| err(StatusCode::NOT_FOUND, "image not found"))?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, mime)
        .header(axum::http::header::CACHE_CONTROL, "private, max-age=31536000, immutable")
        .body(axum::body::Body::from(bytes))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?)
}

async fn agents_page_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let shell = shell_context(&state, &headers);
    // The roster follows the topbar project selection like the Board
    // and PM chat — never every project's team stacked together.
    let mut agents = state.store.list_agents().map_err(store_err)?;
    if let Some(pid) = &shell.current_project_id {
        agents.retain(|a| &a.project_id == pid);
    }
    let prompts = state.store.list_prompts().map_err(store_err)?;
    let projects = state.store.list_projects().map_err(store_err)?;
    // Tickets processed per agent: distinct tickets with at least one
    // succeeded run by that agent.
    let mut seen: std::collections::HashMap<String, std::collections::HashSet<String>> = Default::default();
    for r in state.store.list_runs().unwrap_or_default() {
        if r.status == factory_domain::RunStatus::Succeeded {
            seen.entry(r.agent_id.clone()).or_default().insert(r.ticket_id.clone());
        }
    }
    let ticket_counts: std::collections::HashMap<String, usize> =
        seen.into_iter().map(|(a, s)| (a, s.len())).collect();
    Ok(Html(templates::agents_page(&agents, &prompts, &ticket_counts, &projects, &shell)))
}

async fn agent_page_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let shell = shell_context(&state, &headers);
    let agent = state.store.get_agent(&id).map_err(store_err)?.ok_or_else(|| err(StatusCode::NOT_FOUND, "agent not found"))?;
    let prompts = state.store.list_prompts().map_err(store_err)?;
    let projects = state.store.list_projects().map_err(store_err)?;
    let experiences = state.store.experiences_for_agent(&id).map_err(store_err)?;
    let used = state.store.experiences_used_chars(&id);
    Ok(Html(templates::agent_page(&agent, &prompts, &projects, &experiences, used, &shell)))
}

async fn list_experiences_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(agent_id): Path<String>,
) -> Result<(HeaderMap, Json<Vec<factory_domain::AgentExperience>>), ApiError> {
    require_human(&state, &headers)?;
    let exp = state.store.experiences_for_agent(&agent_id).map_err(store_err)?;
    Ok((HeaderMap::new(), Json(exp)))
}

async fn add_experience_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(HeaderMap, Json<Value>), ApiError> {
    require_human(&state, &headers)?;
    let agent_id = body.get("agent_id").and_then(|v| v.as_str()).ok_or_else(|| {
        err(StatusCode::BAD_REQUEST, "agent_id is required")
    })?;
    let text = body.get("text").and_then(|v| v.as_str()).ok_or_else(|| {
        err(StatusCode::BAD_REQUEST, "text is required")
    })?;
    let agent = state.store.get_agent(agent_id).map_err(store_err)?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "agent not found"))?;
    let exp = AgentExperience::new(
        Uuid::new_v4().to_string(),
        agent_id,
        agent.project_id.clone(),
        text,
    );
    state.store.add_experience(&exp).map_err(store_err)?;
    let used = state.store.experiences_used_chars(agent_id);
    Ok((
        HeaderMap::new(),
        Json(json!({"ok": true, "used_chars": used, "budget": EXPERIENCE_CHAR_BUDGET})),
    ))
}

#[derive(Deserialize)]
struct ExperienceForm {
    text: String,
}

#[derive(Deserialize)]
struct PromptEditForm {
    content: String,
}

fn experiences_fragment_html(state: &AppState, agent_id: &str) -> Result<Html<String>, ApiError> {
    let exps = state.store.experiences_for_agent(agent_id).map_err(store_err)?;
    let used = state.store.experiences_used_chars(agent_id);
    Ok(Html(templates::experiences_fragment(agent_id, &exps, used)))
}

/// Save an agent's own prompt (per-agent override): this becomes the
/// approved prompt the scheduler injects into that agent's future runs
/// (other agents of the role keep the role prompt).
async fn ui_edit_agent_prompt(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(agent_id): Path<String>,
    Form(form): Form<PromptEditForm>,
) -> Result<(HeaderMap, Json<Value>), ApiError> {
    require_human(&state, &headers)?;
    let agent = state.store.get_agent(&agent_id).map_err(store_err)?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "agent not found"))?;
    let version = factory_domain::PromptVersion {
        id: Uuid::new_v4().to_string(),
        agent_role: agent.role.clone(),
        content: form.content,
        approved: true,
        approved_at: Some(Utc::now()),
        created_at: Utc::now(),
        agent_id: Some(agent_id.clone()),
    };
    state.store.put_prompt(&version).map_err(store_err)?;
    let mut out = HeaderMap::new();
    out.insert("HX-Redirect", HeaderValue::from_str(&format!("/agents/{agent_id}")).unwrap());
    Ok((out, Json(json!({"ok": true}))))
}

#[derive(Deserialize)]
struct AgentSkillsForm {
    #[serde(default)]
    skills: Vec<String>,
}

/// Save an agent's loaded skills (checkboxes on the agent page; the
/// PM does the same via chat). Unknown names are dropped — the
/// catalog is the source of truth.
async fn ui_set_agent_skills(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(agent_id): Path<String>,
    Form(form): Form<AgentSkillsForm>,
) -> Result<(HeaderMap, Json<Value>), ApiError> {
    require_human(&state, &headers)?;
    let mut agent = state.store.get_agent(&agent_id).map_err(store_err)?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "agent not found"))?;
    let mut skills: Vec<String> = form
        .skills
        .into_iter()
        .filter(|n| crate::skills::by_name(n).is_some())
        .collect();
    skills.dedup();
    agent.skills = skills;
    state.store.put_agent(&agent).map_err(store_err)?;
    let mut out = HeaderMap::new();
    out.insert("HX-Redirect", HeaderValue::from_str(&format!("/agents/{agent_id}")).unwrap());
    Ok((out, Json(json!({"ok": true}))))
}

async fn ui_add_experience(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(agent_id): Path<String>,
    Form(form): Form<ExperienceForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let agent = state.store.get_agent(&agent_id).map_err(store_err)?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "agent not found"))?;
    let exp = AgentExperience::new(Uuid::new_v4().to_string(), &agent_id, agent.project_id, form.text);
    state.store.add_experience(&exp).map_err(store_err)?;
    experiences_fragment_html(&state, &agent_id)
}

async fn ui_edit_experience(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((agent_id, exp_id)): Path<(String, String)>,
    Form(form): Form<ExperienceForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let ok = state.store.update_experience(&agent_id, &exp_id, &form.text).map_err(store_err)?;
    if !ok {
        return Err(err(StatusCode::NOT_FOUND, "experience not found"));
    }
    experiences_fragment_html(&state, &agent_id)
}

async fn ui_delete_experience(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((agent_id, exp_id)): Path<(String, String)>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let ok = state.store.delete_experience(&agent_id, &exp_id).map_err(store_err)?;
    if !ok {
        return Err(err(StatusCode::NOT_FOUND, "experience not found"));
    }
    experiences_fragment_html(&state, &agent_id)
}

async fn router_page_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let accounts = state.pool.list_views();
    let (by_account, by_model, totals) = usage_aggregates(&state);
    let shell = shell_context(&state, &headers);
    Ok(Html(templates::router_page(&accounts, &by_account, &by_model, totals, &shell)))
}

async fn projects_page_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let projects = state.store.list_projects().map_err(store_err)?;
    let agents = state.store.list_agents().map_err(store_err)?;
    let lines = git_tracking_lines(&state, &projects);
    let shell = shell_context(&state, &headers);
    Ok(Html(templates::projects_page(&projects, &agents, &lines, &shell)))
}

/// Everything the Deployments tab renders for the selected project:
/// the dev → preview → production strip, what is waiting on dev, and
/// the release history with artifacts.
fn deployments_view(state: &AppState, project: Option<&Project>) -> templates::DeploymentsView {
    let Some(project) = project else {
        return templates::DeploymentsView {
            has_project: false,
            ..Default::default()
        };
    };
    let prefix = factory_domain::project_ref_prefix(&project.name);
    let cfg = &project.profile.deploy;
    let releases: Vec<templates::DeploymentCard> = state
        .store
        .list_releases()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.project_id == project.id)
        .map(|r| {
            let artifacts = r
                .artifacts
                .iter()
                .map(|a| templates::ArtifactView {
                    name: a.name.clone(),
                    label: a.kind.label().to_string(),
                    kind: a.kind.as_str().to_string(),
                    // Website artifacts open in a tab; files download
                    // from the factory's artifact route.
                    href: match a.kind {
                        factory_domain::ArtifactKind::Website => a.location.clone(),
                        _ => format!(
                            "/artifacts/{}/{}",
                            r.id,
                            a.name.replace(' ', "%20")
                        ),
                    },
                    size_label: if a.size_bytes > 0 {
                        format!("{:.1} MB", a.size_bytes as f64 / 1_048_576.0)
                    } else {
                        String::new()
                    },
                })
                .collect();
            let (stage_label, stage_class) = match r.stage {
                factory_domain::ReleaseStage::Building => ("Building preview", "working"),
                factory_domain::ReleaseStage::Preview => ("Preview ready — review", "review"),
                factory_domain::ReleaseStage::Promoting => ("Promoting", "working"),
                factory_domain::ReleaseStage::Production => ("In production", "done"),
                factory_domain::ReleaseStage::Failed => ("Failed", "blocked"),
            };
            templates::DeploymentCard {
                id: r.id.clone(),
                ref_label: r.release_ref(&prefix),
                title: if r.title.is_empty() { "Untitled release".to_string() } else { r.title.clone() },
                stage_label: stage_label.to_string(),
                stage_class: stage_class.to_string(),
                commit: if r.commit.len() > 7 { r.commit[..7].to_string() } else { r.commit.clone() },
                tickets: r.tickets.clone(),
                artifacts,
                preview_url: r.preview_url.clone(),
                created_label: r.created_at.format("%Y-%m-%d %H:%M").to_string(),
                released_label: r.released_at.map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default(),
                log: r.log.clone(),
                can_promote: r.stage == factory_domain::ReleaseStage::Preview,
                is_failed: r.stage == factory_domain::ReleaseStage::Failed,
            }
        })
        .collect();
    let building = releases.iter().any(|r| r.stage_class == "working");
    templates::DeploymentsView {
        has_project: true,
        project_name: project.name.clone(),
        integration: if cfg.integration_branch.is_empty() { "current branch".into() } else { cfg.integration_branch.clone() },
        preview_branch: cfg.preview_branch.clone(),
        prod_branch: cfg.prod_branch.clone(),
        preview_url: cfg.preview_url.clone(),
        preview_command: cfg.preview_command.clone(),
        artifact_glob: cfg.artifact_glob.clone(),
        dev_ahead: crate::deploy::commits_ahead(project),
        dev_commits: crate::deploy::pending_commits(project, 10),
        unreleased: crate::deploy::unreleased_tickets(state, project),
        releases,
        building,
        project_id: project.id.clone(),
    }
}

async fn deployments_page_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let shell = shell_context(&state, &headers);
    let project = shell
        .current_project_id
        .as_deref()
        .and_then(|id| shell.projects.iter().find(|p| p.id == id));
    let view = deployments_view(&state, project);
    Ok(Html(templates::deployments_page(&view, &shell)))
}

async fn deployments_partial_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let shell = shell_context(&state, &headers);
    let project = shell
        .current_project_id
        .as_deref()
        .and_then(|id| shell.projects.iter().find(|p| p.id == id));
    let view = deployments_view(&state, project);
    Ok(Html(templates::deployments_main(&view)))
}

// ─────────────────────── UI (HTMX form actions) ───────────────────────

async fn ticket_main_html(state: &AppState, id: &str) -> Result<Html<String>, ApiError> {
    let data = ticket_page_data(state, id).await?;
    let ref_prefix = state
        .store
        .get_project(&data.ticket.project_id)
        .ok()
        .flatten()
        .map(|p| factory_domain::project_ref_prefix(&p.name))
        .unwrap_or_default();
    Ok(Html(templates::ticket_main(&data, &ref_prefix)))
}

async fn router_main_html(state: &AppState) -> Html<String> {
    let accounts = state.pool.list_views();
    let (by_account, by_model, totals) = usage_aggregates(state);
    Html(templates::router_main(&accounts, &by_account, &by_model, totals))
}

#[derive(Deserialize)]
struct UiCreateTicketForm {
    title: String,
    project_id: String,
    description: Option<String>,
    size: Option<String>,
    priority: Option<String>,
    criteria: Option<String>,
    constraints: Option<String>,
}

async fn ui_create_ticket(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<UiCreateTicketForm>,
) -> Result<(HeaderMap, Html<String>), ApiError> {
    require_human(&state, &headers)?;
    let criteria: Vec<String> = form.criteria.as_deref().unwrap_or("")
        .lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    let req = CreateTicketReq {
        title: form.title,
        project_id: form.project_id,
        description: form.description,
        size: form.size,
        priority: form.priority,
        constraints: form.constraints,
        non_goals: None,
        acceptance_criteria: Some(criteria),
    };
    match create_ticket_internal(&state, &req) {
        Ok(ticket) => {
            // Land the human on the ticket page, straight into the PM's
            // grilling (spec §4) — not back at a bare board card.
            let Html(body) = board_partial_ep(State(state), headers).await?;
            let mut out = HeaderMap::new();
            if let Ok(v) = format!("/tickets/{}", ticket.id).parse() {
                out.insert("HX-Redirect", v);
            }
            Ok((out, Html(body)))
        }
        Err(e) => {
            // The form lives in the New-ticket dialog: return just the
            // banner (swapped into #nt-msg inside the dialog). Success
            // HX-Redirects to the ticket page, so no board fragment is
            // needed here.
            let banner = format!("<p role=\"alert\" class=\"error\">{}</p>", templates::esc(&format!("{:?}", e.1)));
            Ok((HeaderMap::new(), Html(banner)))
        }
    }
}

// ─────────────────────── PM chat (grill-before-create) ───────────────────────
// First tab: the PM grills the human against an in-memory draft; the
// ticket is persisted only once the checklist is met (or the human
// PM approves a skip with a recorded case), so the Board never shows
// half-specified tickets.

#[derive(Deserialize)]
struct PmQuery {
    draft: Option<String>,
    project: Option<String>,
    /// "chat" forces the grill chat (Back on the ticket preview);
    /// "preview" clears it (Review ticket). Absent = default swap.
    view: Option<String>,
}

/// REST: the permanent per-project PM log (API-first mirror of `/pm`).
async fn list_pm_log_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let log = crate::pm_log::log_for_project(&state.store, &id);
    Ok(Json(serde_json::to_value(&log).unwrap_or_else(|_| json!([]))))
}

async fn pm_chat_data(
    state: &AppState,
    headers: &HeaderMap,
    draft_id: Option<&str>,
    error: Option<String>,
) -> templates::PmChatData {
    pm_chat_data_for_project(state, headers, draft_id, None, error).await
}

async fn pm_chat_data_for_project(
    state: &AppState,
    headers: &HeaderMap,
    draft_id: Option<&str>,
    log_project: Option<&str>,
    error: Option<String>,
) -> templates::PmChatData {
    let projects = state.store.list_projects().unwrap_or_default();
    let (drafts, mine) = {
        let map = state.pm_drafts.lock().await;
        // Sidebar lists only grills with captured progress; a draft
        // seeded from a non-work opening has none and stays hidden
        // until its grill captures something (see grill_has_progress).
        let mut list: Vec<(String, String)> = map
            .iter()
            .filter(|(_, d)| pm::grill_has_progress(&d.ticket))
            .map(|(id, d)| (id.clone(), d.ticket.title.clone()))
            .collect();
        list.sort_by(|a, b| a.1.cmp(&b.1));
        let mine = draft_id.and_then(|id| map.get(id).cloned());
        (list, mine)
    };
    // Permanent per-project log: the in-flight draft's project, else an
    // explicit pick, else the topbar (cookie) project, else the first.
    let (log, log_project_id, log_project_name) = {
        let pid = mine
            .as_ref()
            .map(|d| d.ticket.project_id.clone())
            .or_else(|| {
                log_project
                    .filter(|id| projects.iter().any(|p| &p.id == id))
                    .map(|s| s.to_string())
            })
            .or_else(|| current_project_id(state, headers))
            .or_else(|| projects.first().map(|p| p.id.clone()));
        match pid {
            Some(pid) => {
                let name = projects.iter().find(|p| p.id == pid).map(|p| p.name.clone()).unwrap_or_else(|| pid.clone());
                let log = crate::pm_log::log_for_project(&state.store, &pid);
                (log, Some(pid), name)
            }
            None => (Vec::new(), None, String::new()),
        }
    };
    let draft = mine.map(|mut d| {
        let project = projects.iter().find(|p| p.id == d.ticket.project_id);
        let project_name = project
            .map(|p| p.name.clone())
            .unwrap_or_else(|| d.ticket.project_id.clone());
        let estimation_type = project
            .map(|p| p.profile.estimation_type.clone())
            .unwrap_or_default();
        pm::refresh_checklist(&mut d.ticket);
        // Checklist met → preview swap, unless the human pressed Back
        // on the preview to keep chatting (forced_chat on the draft).
        let show_preview = d.ticket.can_handoff() && !d.forced_chat;
        templates::PmDraftView {
            id: d.ticket.id.clone(),
            ticket: d.ticket,
            project_name,
            estimation_type,
            history: d.history,
            show_preview,
            forced_chat: d.forced_chat,
        }
    });
    // Sidebar: the log project's created tickets, newest first.
    let tickets = match &log_project_id {
        Some(pid) => {
            let mut ts: Vec<Ticket> = state
                .store
                .list_tickets()
                .unwrap_or_default()
                .into_iter()
                .filter(|t| &t.project_id == pid)
                .collect();
            ts.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            ts.truncate(100);
            ts
        }
        None => Vec::new(),
    };
    templates::PmChatData { error, projects, drafts, draft, log, log_project_id, log_project_name, tickets }
}

async fn pm_chat_page_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PmQuery>,
) -> Result<(HeaderMap, Html<String>), ApiError> {
    require_human(&state, &headers)?;
    let shell = shell_context(&state, &headers);
    // A legacy ?project= pick (bookmarks) also updates the topbar
    // cookie so every page follows it from now on.
    let mut out = HeaderMap::new();
    if let Some(pid) = q.project.as_deref().filter(|id| shell.projects.iter().any(|p| &p.id == id)) {
        out.insert(axum::http::header::SET_COOKIE, project_cookie_header(pid));
    }
    // Preview/chat toggle: ?view=chat forces the chat (Back on the
    // ticket preview), ?view=preview clears it (Review ticket). The
    // flag lives on the draft so HTMX replies stay in chat mode.
    if let (Some(id), Some(v)) = (q.draft.as_deref(), q.view.as_deref()) {
        if v == "chat" || v == "preview" {
            let mut drafts = state.pm_drafts.lock().await;
            if let Some(d) = drafts.get_mut(id) {
                d.forced_chat = v == "chat";
            }
        }
    }
    let data = pm_chat_data_for_project(&state, &headers, q.draft.as_deref(), q.project.as_deref(), None).await;
    Ok((out, Html(templates::pm_chat_page(&data, &shell))))
}

/// Save a PM-chat image into the project's PM bucket
/// (`chat-images/pm-{project_id}/`) and return (image_id, mime).
fn save_pm_image(state: &AppState, project_id: &str, bytes: &[u8]) -> Result<(String, String), ApiError> {
    save_chat_image(state, &format!("pm-{project_id}"), bytes)
}

/// Copy a PM-bucket image into a ticket's chat dir (draft finalize:
/// the grill — images included — becomes the ticket chat's opening).
fn copy_pm_image(
    state: &AppState,
    project_id: &str,
    ticket_id: &str,
    image_id: &str,
    _mime: &str,
) -> Option<(String, String)> {
    let src = chat_images_dir(state).join(format!("pm-{project_id}")).join(image_id);
    let bytes = std::fs::read(&src).ok()?;
    match save_chat_image(state, ticket_id, &bytes) {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!("copying PM image {image_id} into ticket {ticket_id} failed: {e:?}");
            None
        }
    }
}

/// Host-side PM converse via the router pool (LLM-generated PM
/// replies). Returns the parsed structured reply, or `None` when no
/// PM model is reachable/configured — callers fall back to the
/// deterministic grill so the page never breaks. The PM is a pool
/// role like any agent (`AgentRole::Pm` chains), keys stay host-side,
/// and the router's outbound secret scan still guards the payload.
/// Apply a human's "improve this agent" request (routed by the PM
/// converse reply or the deterministic detector): revise the agent's
/// own prompt (and loaded skills when the model suggests changes)
/// through the router pool, store the result as an approved per-agent
/// prompt, and return a one-line confirmation for the PM bubble.
async fn apply_pm_improve(
    state: &AppState,
    project_id: &str,
    agent_name: &str,
    instruction: &str,
    size: u32,
) -> String {
    let agents: Vec<_> = state
        .store
        .list_agents()
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.project_id == project_id)
        .collect();
    let Some(agent) = agents
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(agent_name.trim()))
    else {
        let team = agents
            .iter()
            .map(|a| format!("{} ({})", a.name, a.role.label()))
            .collect::<Vec<_>>()
            .join(", ");
        return format!(
            "I couldn't find an agent called {agent_name} in this project. Team: {}. Tell me the exact name and I'll tune that agent.",
            if team.is_empty() { "none yet".to_string() } else { team }
        );
    };
    match revise_agent_llm(state, agent, instruction, size).await {
        Some((new_prompt, new_skills)) => {
            let version = factory_domain::PromptVersion {
                id: Uuid::new_v4().to_string(),
                agent_role: agent.role.clone(),
                content: new_prompt,
                approved: true,
                approved_at: Some(Utc::now()),
                created_at: Utc::now(),
                agent_id: Some(agent.id.clone()),
            };
            if let Err(e) = state.store.put_prompt(&version) {
                eprintln!("[pm] storing revised prompt failed: {e}");
                return format!(
                    "I revised {}'s prompt but couldn't save it ({e}) — try again, or edit it on the agent page.",
                    agent.name
                );
            }
            let mut agent = agent.clone();
            if !new_skills.is_empty() {
                agent.skills = new_skills;
            }
            let _ = state.store.put_agent(&agent);
            let gist: String = instruction.chars().take(90).collect();
            format!(
                "Done — I've updated {}'s {} prompt ({gist}) and it now loads: {}. Effective from the next run; full text is on the agent page.",
                agent.name,
                agent.role.label(),
                if agent.skills.is_empty() { "no skills".to_string() } else { agent.skills.join(", ") }
            )
        }
        None => format!(
            "I tried to retune {} but the model didn't return a usable revision. Ask me again, or edit the prompt and skills directly on the agent page.",
            agent.name
        ),
    }
}

/// One router-pool call (as the PM) revising an agent's prompt +
/// skills. Returns (new prompt text, validated skill names); skills
/// may be empty meaning "keep current". None when the model gives
/// nothing usable.
async fn revise_agent_llm(
    state: &AppState,
    agent: &factory_domain::Agent,
    instruction: &str,
    size: u32,
) -> Option<(String, Vec<String>)> {
    let current = state
        .store
        .effective_prompt(&agent.id, &agent.role)
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_role_prompt(&agent.role).to_string());
    let catalog_lines: Vec<String> = crate::skills::catalog()
        .iter()
        .map(|s| format!("- {}: {}", s.name, s.description))
        .collect();
    let system = format!(
        "You maintain one software-factory agent's persona prompt and loaded skills. \
Revise them so the agent performs better at what the human asks. Keep the prompt tight and \
concrete (skills carry the depth; do not duplicate skill bodies into the prompt). \
Reply with ONLY a JSON object: {{\"prompt\": \"<the full revised prompt text>\", \"skills\": [<skill names to load, from the catalog below>]}}. \
Catalog:\n{}",
        catalog_lines.join("\n")
    );
    let user = format!(
        "Agent: {} ({})\nCurrently loaded skills: {}\n\nCurrent prompt:\n{}\n\nHuman request:\n{}",
        agent.name,
        agent.role.label(),
        if agent.skills.is_empty() { "(none)".to_string() } else { agent.skills.join(", ") },
        current,
        instruction
    );
    let token = RunTokenInfo {
        run_id: format!("pm-improve-{}", agent.id),
        role: AgentRole::Pm,
        ticket_id: String::new(),
        capabilities: vec!["chat".into()],
    };
    let body = serde_json::json!({
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
        "max_tokens": 8192,
        "temperature": 0.4,
    });
    let before = state.router.ledger.all().len();
    let resp = state.router.chat_completions(&token, size, body).await.ok()?;
    persist_new_usage(state, before);
    let content = resp
        .get("choices")?
        .as_array()?
        .first()?
        .get("message")?
        .get("content")?
        .as_str()?
        .to_string();
    #[derive(Deserialize)]
    struct Revision {
        prompt: Option<String>,
        skills: Option<Vec<String>>,
    }
    let parsed: Option<Revision> = match (content.find('{'), content.rfind('}')) {
        (Some(s), Some(e)) if s < e => serde_json::from_str::<Revision>(&content[s..=e]).ok(),
        _ => None,
    };
    let (mut prompt, mut skills) = match parsed {
        Some(r) => (r.prompt.unwrap_or_default(), r.skills.unwrap_or_default()),
        // Bare prompt as plain text (model ignored the JSON shape).
        None => (content.clone(), Vec::new()),
    };
    prompt = prompt
        .trim()
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim()
        .to_string();
    if prompt.is_empty() || prompt.chars().count() > 16_000 {
        return None;
    }
    skills.retain(|n| crate::skills::by_name(n).is_some());
    skills.dedup();
    Some((prompt, skills))
}

async fn pm_converse_llm(
    state: &AppState,
    ticket: &Ticket,
    history: &[state::ChatTurn],
) -> Option<pm::PmReply> {
    let projects = state.store.list_projects().unwrap_or_default();
    let project = projects.iter().find(|p| p.id == ticket.project_id).cloned();
    let project_name = project
        .as_ref()
        .map(|p| p.name.clone())
        .unwrap_or_else(|| ticket.project_id.clone());
    // The PM's project memory: every ticket, finished included. The
    // prompt builder caps the detailed lists (oldest finished drop
    // out first) while the totals always count everything.
    let context: Vec<Ticket> = state
        .store
        .list_tickets()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.project_id == ticket.project_id)
        .collect();
    let team: Vec<(String, AgentRole)> = state
        .store
        .list_agents()
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.project_id == ticket.project_id)
        .map(|a| (a.name.clone(), a.role.clone()))
        .collect();
    let deploy = project
        .as_ref()
        .map(|p| p.profile.deploy.clone())
        .unwrap_or_default();
    let unreleased = project
        .as_ref()
        .map(|p| crate::deploy::unreleased_tickets(state, p))
        .unwrap_or_default();
    // Draft summary first, ticket memory last: models overweight the
    // end of the prompt, and the PM must answer project-state
    // questions from the ticket lists — not parrot the draft summary
    // back at the human.
    let system = format!(
        "{}\n\n{}",
        pm::draft_state_summary(ticket),
        pm::converse_system_prompt(
            &project_name,
            &factory_domain::project_ref_prefix(&project_name),
            &context,
            &team,
            &deploy,
            &unreleased,
        ),
    );
    let mut messages = vec![serde_json::json!({"role": "system", "content": system})];
    for turn in history.iter().rev().take(20).rev() {
        let (role, content) = match turn {
            state::ChatTurn::Pm(t) => ("assistant", t.clone()),
            state::ChatTurn::You(t) => ("user", t.clone()),
            state::ChatTurn::YouImage { text, image_id, .. } => {
                let note = if text.trim().is_empty() {
                    format!("[image attached: {image_id}]")
                } else {
                    format!("{text} [image attached: {image_id}]")
                };
                ("user", note)
            }
        };
        messages.push(serde_json::json!({"role": role, "content": content}));
    }
    let token = RunTokenInfo {
        run_id: format!("pm-{}", ticket.id),
        role: AgentRole::Pm,
        ticket_id: ticket.id.clone(),
        capabilities: vec!["chat".into()],
    };
    let body = serde_json::json!({
        "messages": messages,
        // Free-tier models are often reasoning models: they spend a
        // large share of the budget thinking before answering, so a
        // small cap truncates to finish_reason=length with null
        // content. 8k output is a normal cap — give the reply room.
        "max_tokens": 8192,
        "temperature": 0.4,
    });
    let before = state.router.ledger.all().len();
    let resp = match state.router.chat_completions(&token, ticket.size.clone(), body).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[pm] converse unavailable ({e:?}); using deterministic grill");
            return None;
        }
    };
    persist_new_usage(state, before);
    let content = match resp
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
    {
        Some(s) => s.to_string(),
        None => {
            eprintln!(
                "[pm] converse: no message content in provider response: {}",
                resp.to_string().chars().take(300).collect::<String>()
            );
            return None;
        }
    };
    match pm::parse_reply(&content) {
        Some(mut r) => {
            // Even a successfully parsed reply gets its bubble text
            // scrubbed: a model that nests JSON inside "text" must
            // never put raw markup in front of the human.
            r.text = r.text.as_deref().and_then(pm::bubble_text);
            // Agent improvement: the structured `improve` field when
            // the model set one, else the deterministic detector on
            // the human's last message (free models ramble; the ask
            // must not get lost).
            let improve_req = r
                .improve
                .take()
                .and_then(|imp| match (imp.agent, imp.instruction) {
                    (Some(a), Some(i)) if !a.trim().is_empty() && !i.trim().is_empty() => {
                        Some((a.trim().to_string(), i.trim().to_string()))
                    }
                    _ => None,
                })
                .or_else(|| {
                    let last_user = history.iter().rev().find_map(|t| match t {
                        state::ChatTurn::You(s) => Some(s.clone()),
                        state::ChatTurn::YouImage { text, .. } => Some(text.clone()),
                        state::ChatTurn::Pm(_) => None,
                    })?;
                    let names: Vec<String> = team.iter().map(|(n, _)| n.clone()).collect();
                    pm::detect_improve_request(&last_user, &names)
                });
            if let Some((agent_name, instruction)) = improve_req {
                let note = apply_pm_improve(state, &ticket.project_id, &agent_name, &instruction, ticket.size.clone()).await;
                r.text = Some(match r.text.take() {
                    Some(t) if !t.trim().is_empty() => format!("{t} {note}"),
                    _ => note,
                });
            }
            // Shipping: the PM stages a preview release when the human
            // asks to ship, and names it (the human never types a
            // release title). Promotion stays a human click on the
            // Deployments tab, and the PM says so instead of faking it.
            if r.stage_release.is_some() {
                if let Some(p) = project.as_ref() {
                    let title = match r
                        .stage_release
                        .take()
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                    {
                        Some(explicit) => explicit,
                        None => name_release(state, p).await,
                    };
                    let note = match crate::deploy::start_preview(state, &p.id, &title) {
                        Ok(rel) => format!(
                            "Preview {} — “{}” — is building on the Deployments tab.",
                            rel.release_ref(&factory_domain::project_ref_prefix(&p.name)),
                            rel.title
                        ),
                        Err(e) => format!("I couldn't stage that release: {e}"),
                    };
                    r.text = Some(match r.text.take() {
                        Some(t) if !t.trim().is_empty() => format!("{t} {note}"),
                        _ => note,
                    });
                }
            } else if r.promote_release {
                r.text = Some(match r.text.take() {
                    Some(t) if !t.trim().is_empty() => format!(
                        "{t} Promoting it to production is your call — open the Deployments tab and press Promote on the preview you approved."
                    ),
                    _ => "Promoting it to production is your call — open the Deployments tab and press Promote on the preview you approved.".to_string(),
                });
            }
            Some(r)
        }
        None => {
            // The model replied in prose despite the JSON instruction —
            // show its words as the PM bubble rather than discarding a
            // real LLM reply (no structured updates this turn). But
            // never dump raw JSON markup into the human's chat: pure
            // JSON salvages only its "text" field, prose+JSON keeps
            // only the prose, broken JSON falls back deterministically.
            eprintln!("[pm] converse: reply was not structured JSON; salvaging text");
            let trimmed = content.trim();
            if trimmed.is_empty() {
                None
            } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
                match v.get("text").and_then(|t| t.as_str()).and_then(pm::bubble_text) {
                    Some(t) => Some(pm::PmReply { text: Some(t), ..Default::default() }),
                    None => None,
                }
            } else {
                pm::bubble_text(trimmed).map(|t| pm::PmReply { text: Some(t), ..Default::default() })
            }
        }
    }
}

/// Deterministic PM bubble when no LLM reply is available: the next
/// frontier question, or a checklist-met confirmation. Returns the
/// bubble text plus the frontier question id it came from (for the
/// permanent log's question tag), if any.
fn pm_fallback_bubble(ticket: &Ticket) -> (String, Option<String>) {
    if ticket.can_handoff() {
        return (
            "That's everything I need — criteria, constraints and the design call are captured, so the PM checklist is met. Accept the preview to create the ticket, then kick off the designer from the ticket page.".into(),
            None,
        );
    }
    match pm::frontier_questions(ticket).into_iter().next() {
        Some(q) => (q.text, Some(q.id)),
        None => ("Tell me a bit more about what should change.".into(), None),
    }
}

/// The one PM-chat composer endpoint. With a `draft_id` the message
/// continues the in-flight grill; without one it opens a new intake:
/// the PM derives the ticket title (first line, ≤80 chars) and
/// description (full message) from the opening text, estimates
/// size/priority itself, then replies — LLM-generated via the router
/// pool when a PM model is configured, deterministic frontier
/// question otherwise. Every rendered bubble is appended to the
/// project's permanent pm_log exactly once.
async fn ui_pm_chat_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut mp: Multipart,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    // Multipart (like the ticket chat composer): text fields plus an
    // optional image file. The project is NOT a form field any more —
    // the topbar cookie decides; a legacy project_id field is still
    // honored when present.
    let mut raw_message = String::new();
    let mut raw_draft_id: Option<String> = None;
    let mut form_project: Option<String> = None;
    let mut image_bytes: Option<Vec<u8>> = None;
    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| err(StatusCode::BAD_REQUEST, e.to_string()))?
    {
        match field.name() {
            Some("message") => raw_message = field.text().await.unwrap_or_default(),
            Some("draft_id") => raw_draft_id = Some(field.text().await.unwrap_or_default()),
            Some("project_id") => form_project = Some(field.text().await.unwrap_or_default()),
            Some("image") => {
                let has_file = field.file_name().map(|n| !n.is_empty()).unwrap_or(false);
                if has_file {
                    let bytes = field
                        .bytes()
                        .await
                        .map_err(|e| err(StatusCode::BAD_REQUEST, e.to_string()))?;
                    if !bytes.is_empty() {
                        image_bytes = Some(bytes.to_vec());
                    }
                }
            }
            _ => {}
        }
    }
    let message = raw_message.trim().to_string();
    let draft_id = raw_draft_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // ── mid-grill: a reply through the same composer ──
    if let Some(id) = draft_id {
        if message.is_empty() && image_bytes.is_none() {
            let data = pm_chat_data(&state, &headers, Some(&id), Some("Write a message first — the PM is listening.".into())).await;
            return Ok(Html(templates::pm_chat_main(&data)));
        }
        // Snapshot the draft and drop the lock for the LLM call.
        let snapshot = {
            let drafts = state.pm_drafts.lock().await;
            drafts.get(&id).cloned()
        };
        let Some(mut draft) = snapshot else {
            let data = pm_chat_data(&state, &headers, None, Some("This grill draft no longer exists (the factory may have restarted) — start again.".into())).await;
            return Ok(Html(templates::pm_chat_main(&data)));
        };
        let project_id = draft.ticket.project_id.clone();
        // Attach the image (if any) to the project PM bucket; a bad
        // file re-renders the chat with an explanation, draft intact.
        let image = match image_bytes {
            Some(b) => match save_pm_image(&state, &project_id, &b) {
                Ok(v) => Some(v),
                Err(e) => {
                    let msg = e.1.get("error").and_then(|v| v.as_str()).unwrap_or("that image could not be attached").to_string();
                    let data = pm_chat_data(&state, &headers, Some(&id), Some(msg)).await;
                    return Ok(Html(templates::pm_chat_main(&data)));
                }
            },
            None => None,
        };
        match &image {
            Some((image_id, image_mime)) => draft.history.push(state::ChatTurn::YouImage {
                text: message.clone(),
                image_id: image_id.clone(),
                image_mime: image_mime.clone(),
            }),
            None => draft.history.push(state::ChatTurn::You(message.clone())),
        }
        append_pm_turn(&state, &project_id, "You", PmLogKind::Message, message.clone(), None, None, image);
        // Conversational discard: "discard this", "forget it" — the
        // draft is dropped right here in chat (no separate panel).
        if pm::detect_discard_request(&message) {
            let goodbye = "No problem — I've dropped that draft. Describe a fresh change whenever you're ready.";
            append_pm_turn(&state, &project_id, "PM", PmLogKind::Message, goodbye.to_string(), None, None, None);
            state.pm_drafts.lock().await.remove(&id);
            let data = pm_chat_data(&state, &headers, None, None).await;
            return Ok(Html(templates::pm_chat_main(&data)));
        }
        let reply = pm_converse_llm(&state, &draft.ticket, &draft.history).await;
        let (bubble, bubble_qid) = match &reply {
            Some(r) => {
                let _ = pm::apply_reply(&mut draft.ticket, r);
                match r.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                    Some(t) => (t.to_string(), None),
                    None => pm_fallback_bubble(&draft.ticket),
                }
            }
            None => {
                // No model configured: a "create it anyway" case goes
                // through the same PM decision as the LLM skip path;
                // otherwise file the message against the current
                // frontier question so the deterministic grill still
                // completes through chat — never a dead end.
                if pm::detect_skip_request(&message) {
                    let decision = pm::evaluate_skip(&draft.ticket, &message);
                    if decision.approved {
                        draft.ticket.override_skip = Some(decision.recorded(&message));
                    }
                    (decision.message, Some("q-skip".to_string()))
                } else {
                    if let Some(q) = pm::frontier_questions(&draft.ticket).into_iter().next() {
                        let _ = pm::apply_answer(&mut draft.ticket, &q.id, &message);
                    }
                    pm_fallback_bubble(&draft.ticket)
                }
            }
        };
        // The PM itself decided the human wants this draft dropped.
        if reply.as_ref().is_some_and(|r| r.discard) {
            let goodbye = "No problem — I've dropped that draft. Describe a fresh change whenever you're ready.";
            append_pm_turn(&state, &project_id, "PM", PmLogKind::Message, goodbye.to_string(), None, None, None);
            state.pm_drafts.lock().await.remove(&id);
            let data = pm_chat_data(&state, &headers, None, None).await;
            return Ok(Html(templates::pm_chat_main(&data)));
        }
        pm::refresh_checklist(&mut draft.ticket);
        draft.history.push(state::ChatTurn::Pm(bubble.clone()));
        append_pm_turn(&state, &project_id, "PM", PmLogKind::Message, bubble, None, bubble_qid.as_deref(), None);
        state.pm_drafts.lock().await.insert(id.clone(), draft);
        let data = pm_chat_data(&state, &headers, Some(&id), None).await;
        return Ok(Html(templates::pm_chat_main(&data)));
    }

    // ── opening message: starts a new grill draft ──
    // Project: legacy form field, else the topbar cookie, else first.
    let projects = state.store.list_projects().unwrap_or_default();
    let project_id = form_project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| current_project_id(&state, &headers))
        .or_else(|| projects.first().map(|p| p.id.clone()))
        .unwrap_or_default();
    if (message.is_empty() && image_bytes.is_none()) || project_id.is_empty() {
        let data = pm_chat_data(&state, &headers, None, Some("Write a message to the PM first (add a project in the top bar if you have none).".into())).await;
        return Ok(Html(templates::pm_chat_main(&data)));
    }
    if !projects.iter().any(|p| p.id == project_id) {
        let data = pm_chat_data(&state, &headers, None, Some("That project no longer exists — pick one in the top bar and try again.".into())).await;
        return Ok(Html(templates::pm_chat_main(&data)));
    }
    // A greeting ("hi pm") opens no ticket: greet back in the same
    // permanent log and let the human describe work when ready. No
    // draft, no estimation narration — just a conversation.
    if image_bytes.is_none() && pm::is_greeting_only(&message) {
        append_pm_turn(&state, &project_id, "You", PmLogKind::Message, message.clone(), None, None, None);
        append_pm_turn(&state, &project_id, "PM", PmLogKind::Message, "Hey! What are we building or fixing today?".to_string(), None, None, None);
        let data = pm_chat_data(&state, &headers, None, None).await;
        return Ok(Html(templates::pm_chat_main(&data)));
    }
    // Attach the opening image (if any) before the draft exists.
    let image = match image_bytes {
        Some(b) => match save_pm_image(&state, &project_id, &b) {
            Ok(v) => Some(v),
            Err(e) => {
                let msg = e.1.get("error").and_then(|v| v.as_str()).unwrap_or("that image could not be attached").to_string();
                let data = pm_chat_data(&state, &headers, None, Some(msg)).await;
                return Ok(Html(templates::pm_chat_main(&data)));
            }
        },
        None => None,
    };
    // Title from the opening message (word-boundary ≤80 chars);
    // description = full message. The human never fills structured
    // fields — the PM derives them.
    let title = pm::title_from_message(&message);
    let mut ticket = Ticket::new(Uuid::new_v4().to_string(), title, project_id.clone(), 5, Priority::Normal);
    let description = if message.is_empty() { "[image attached]".to_string() } else { message.clone() };
    let _ = pm::apply_answer(&mut ticket, "q-description", &description);
    let mut history: Vec<state::ChatTurn> = match &image {
        Some((image_id, image_mime)) => vec![state::ChatTurn::YouImage {
            text: message.clone(),
            image_id: image_id.clone(),
            image_mime: image_mime.clone(),
        }],
        None => vec![state::ChatTurn::You(message.clone())],
    };
    append_pm_turn(&state, &project_id, "You", PmLogKind::Message, message.clone(), None, Some("q-description"), image);

    // The PM estimates size/priority itself from the brief + the
    // project's existing tickets (spec §4) — the human never picks.
    let project_tickets: Vec<Ticket> = state
        .store
        .list_tickets()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.project_id == project_id)
        .collect();
    let est = pm::estimate(&ticket, &project_tickets, "");
    ticket.size = est.size;
    ticket.priority = est.priority;
    pm::refresh_checklist(&mut ticket);

    // First PM reply: LLM-generated when a PM model is configured,
    // deterministic frontier question otherwise.
    let reply = pm_converse_llm(&state, &ticket, &history).await;
    let (bubble, bubble_qid) = match &reply {
        Some(r) => {
            let _ = pm::apply_reply(&mut ticket, r);
            match r.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                Some(t) => (t.to_string(), None),
                None => pm_fallback_bubble(&ticket),
            }
        }
        None => pm_fallback_bubble(&ticket),
    };
    pm::refresh_checklist(&mut ticket);
    history.push(state::ChatTurn::Pm(bubble.clone()));
    append_pm_turn(&state, &project_id, "PM", PmLogKind::Message, bubble, None, bubble_qid.as_deref(), None);
    // A non-work opening (greeting, project question, "check again")
    // must not leave a junk grill behind: honour the PM's discard
    // here too, like the continue path — the exchange stays in the
    // permanent log, but no draft is kept.
    let keep_draft = !reply.as_ref().is_some_and(|r| r.discard);
    let id = ticket.id.clone();
    if keep_draft {
        state
            .pm_drafts
            .lock()
            .await
            .insert(id.clone(), state::PmDraft { ticket, history, forced_chat: false });
    }
    let data = pm_chat_data(&state, &headers, if keep_draft { Some(&id) } else { None }, None).await;
    Ok(Html(templates::pm_chat_main(&data)))
}

/// Persist a grilled draft: checklist (or PM-approved skip) met ->
/// GrillComplete twice (Intake -> NeedsGrilling -> DesignPending),
/// exactly like the ticket-page handoff. Failures keep the draft alive.
async fn finalize_pm_draft(state: &AppState, id: &str) -> Result<Ticket, ApiError> {
    let (mut ticket, history) = {
        let drafts = state.pm_drafts.lock().await;
        match drafts.get(id) {
            Some(d) => (d.ticket.clone(), d.history.clone()),
            None => {
                return Err(err(
                    StatusCode::NOT_FOUND,
                    "grill draft not found (the factory may have restarted)",
                ))
            }
        }
    };
    pm::refresh_checklist(&mut ticket);
    assign_ticket_number(state, &mut ticket);
    if !ticket.can_handoff() {
        return Err(err(
            StatusCode::CONFLICT,
            "PM checklist not met yet — answer the PM's questions (or convince the PM to approve creating it anyway) before creating.",
        ));
    }
    do_grill_complete(state, &mut ticket)?;
    state.pm_drafts.lock().await.remove(id);
    // The grill IS the opening of the ticket's chat: seed it so every
    // agent (and the human, on the ticket page) sees the full exchange.
    let seed: Vec<ChatMessage> = history
        .iter()
        .map(|turn| match turn {
            state::ChatTurn::Pm(text) => new_chat_message(
                &ticket.id,
                "PM",
                None,
                None,
                None,
                ChatKind::Message,
                text.clone(),
                None,
            ),
            state::ChatTurn::You(text) => new_chat_message(
                &ticket.id,
                "You",
                None,
                None,
                None,
                ChatKind::Message,
                text.clone(),
                None,
            ),
            state::ChatTurn::YouImage { text, image_id, image_mime } => {
                // Copy the PM-bucket image into the ticket's chat dir so
                // the seeded ticket-chat turn serves it like any other.
                let image = copy_pm_image(state, &ticket.project_id, &ticket.id, image_id, image_mime);
                new_chat_message(
                    &ticket.id,
                    "You",
                    None,
                    None,
                    None,
                    ChatKind::Message,
                    text.clone(),
                    image,
                )
            }
        })
        .collect();
    let _ = state.store.append_chat_many(&ticket.id, &seed);
    // Permanent PM log: handoff notice linking to the new board ticket.
    let notice = crate::pm_log::ticket_created(&ticket.project_id, &ticket.id, &ticket.title);
    if let Err(e) = crate::pm_log::append(&state.store, &notice) {
        eprintln!("persisting PM log ticket-created turn failed: {e}");
    }
    state.broadcast(&ticket.id, "", "ticket created via PM chat", true);
    Ok(ticket)
}

async fn pm_create_response(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<(HeaderMap, Html<String>), ApiError> {
    match finalize_pm_draft(state, id).await {
        Ok(ticket) => {
            let mut out = HeaderMap::new();
            if let Ok(v) = format!("/tickets/{}", ticket.id).parse() {
                out.insert("HX-Redirect", v);
            }
            let data = pm_chat_data(state, headers, None, None).await;
            Ok((out, Html(templates::pm_chat_main(&data))))
        }
        Err(e) => {
            let msg = e
                .1
                .0
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("could not create the ticket yet")
                .to_string();
            let exists = state.pm_drafts.lock().await.contains_key(id);
            let data = pm_chat_data(state, headers, if exists { Some(id) } else { None }, Some(msg)).await;
            Ok((HeaderMap::new(), Html(templates::pm_chat_main(&data))))
        }
    }
}

async fn ui_pm_chat_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<(HeaderMap, Html<String>), ApiError> {
    require_human(&state, &headers)?;
    pm_create_response(&state, &headers, &id).await
}

/// The human asks the PM to create the ticket anyway; the PM decides
/// (`pm::evaluate_skip`). Approval records a PM-approved skip on the
/// draft (Create ticket then appears, like any grilled ticket);
/// denial posts the PM's refusal as a chat bubble and the grill
/// continues. The human can never bypass the PM.
async fn ui_pm_chat_skip(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<ReasonReq>,
) -> Result<(HeaderMap, Html<String>), ApiError> {
    require_human(&state, &headers)?;
    let case = form.reason.trim().to_string();
    let mut missing = false;
    let mut logged: Option<(String, String, String)> = None;
    {
        let mut drafts = state.pm_drafts.lock().await;
        match drafts.get_mut(&id) {
            Some(d) => {
                let decision = pm::evaluate_skip(&d.ticket, &case);
                let case_text = format!("Can we create it anyway? {case}");
                d.history.push(state::ChatTurn::You(case_text.clone()));
                d.history.push(state::ChatTurn::Pm(decision.message.clone()));
                if decision.approved {
                    d.ticket.override_skip = Some(decision.recorded(&case));
                }
                logged = Some((d.ticket.project_id.clone(), case_text, decision.message.clone()));
            }
            None => missing = true,
        }
    }
    if let Some((project_id, case_text, decision_text)) = logged {
        append_pm_turn(&state, &project_id, "You", PmLogKind::Message, case_text, None, Some("q-skip"), None);
        append_pm_turn(&state, &project_id, "PM", PmLogKind::Message, decision_text, None, Some("q-skip"), None);
    }
    if missing {
        let data = pm_chat_data(
            &state,
            &headers,
            None,
            Some("This grill draft no longer exists (the factory may have restarted) — start again.".into()),
        )
        .await;
        return Ok((HeaderMap::new(), Html(templates::pm_chat_main(&data))));
    }
    let data = pm_chat_data(&state, &headers, Some(&id), None).await;
    Ok((HeaderMap::new(), Html(templates::pm_chat_main(&data))))
}

async fn ui_pm_chat_discard(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    state.pm_drafts.lock().await.remove(&id);
    let data = pm_chat_data(&state, &headers, None, None).await;
    Ok(Html(templates::pm_chat_main(&data)))
}

#[derive(Deserialize)]
struct UiAnswerForm {
    question_id: String,
    answer: String,
}

async fn ui_answer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UiAnswerForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_answer(&state, &mut t, &form.question_id, &form.answer)?;
    ticket_main_html(&state, &id).await
}

async fn ui_grill_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_grill_complete(&state, &mut t)?;
    ticket_main_html(&state, &id).await
}

#[derive(Deserialize)]
struct UiReasonForm {
    reason: String,
}

async fn ui_override_skip(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UiReasonForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    let decision = apply_pm_skip(&state, &mut t, &form.reason)?;
    if decision.approved {
        do_grill_complete(&state, &mut t)?;
    } else {
        log_human_event(&state, &t.id, &format!("PM refused grilling skip: {}", decision.message), false);
    }
    ticket_main_html(&state, &id).await
}

async fn ui_approve_design(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_approve_design(&state, &mut t)?;
    ticket_main_html(&state, &id).await
}

async fn ui_run_designer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let _ = load_ticket(&state, &id)?;
    tokio::spawn(scheduler::run_designer_once(state.clone(), id.clone()));
    ticket_main_html(&state, &id).await
}

async fn ui_pause(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_pause(&state, &t).await?;
    ticket_main_html(&state, &id).await
}

async fn ui_resume(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_resume(&state, &mut t).await?;
    ticket_main_html(&state, &id).await
}

async fn ui_retry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_retry(&state, &mut t)?;
    ticket_main_html(&state, &id).await
}

async fn ui_discard(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_discard(&state, &t)?;
    ticket_main_html(&state, &id).await
}

async fn ui_delete_ticket(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<(HeaderMap, Html<String>), ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_delete_ticket(&state, &t).await?;
    let mut out = HeaderMap::new();
    if let Ok(v) = "/".parse() {
        out.insert("HX-Redirect", v);
    }
    Ok((out, Html(String::new())))
}

async fn ui_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_cancel(&state, &t).await?;
    ticket_main_html(&state, &id).await
}

#[derive(Deserialize)]
struct UiNoteForm {
    text: String,
}

async fn ui_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UiNoteForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let t = load_ticket(&state, &id)?;
    do_note(&state, &t, &form.text).await?;
    ticket_main_html(&state, &id).await
}

/// Ticket-chat composer: text plus an optional example image (mockup,
/// screenshot, …). The image is stored host-side; the message joins
/// the shared history every agent reads, and text steers any running
/// agent at its next step boundary.
async fn ui_chat_send(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    mut mp: Multipart,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let ticket = load_ticket(&state, &id)?;
    let mut text = String::new();
    let mut image_bytes: Option<Vec<u8>> = None;
    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| err(StatusCode::BAD_REQUEST, e.to_string()))?
    {
        match field.name() {
            Some("text") => text = field.text().await.unwrap_or_default(),
            Some("image") => {
                let has_file = field.file_name().map(|n| !n.is_empty()).unwrap_or(false);
                if has_file {
                    let bytes = field
                        .bytes()
                        .await
                        .map_err(|e| err(StatusCode::BAD_REQUEST, e.to_string()))?;
                    if !bytes.is_empty() {
                        image_bytes = Some(bytes.to_vec());
                    }
                }
            }
            _ => {}
        }
    }
    let image = match image_bytes {
        Some(b) => Some(save_chat_image(&state, &id, &b)?),
        None => None,
    };
    do_chat_send(&state, &ticket, &text, image).await?;
    ticket_main_html(&state, &id).await
}

#[derive(Deserialize)]
struct UiTriageForm {
    size: Option<String>,
    priority: Option<String>,
}

async fn ui_triage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UiTriageForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_triage(&state, &mut t, form.size.as_deref(), form.priority.as_deref())?;
    ticket_main_html(&state, &id).await
}

async fn ui_human_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_human_approve(&state, &mut t)?;
    ticket_main_html(&state, &id).await
}

async fn ui_human_discard(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut t = load_ticket(&state, &id)?;
    do_human_discard(&state, &mut t)?;
    ticket_main_html(&state, &id).await
}

#[derive(Deserialize)]
struct UiAddAccountForm {
    name: String,
    endpoint: String,
    api_key: String,
    models: Option<String>,
    /// Setup wizard only: when "/" the first successful add redirects
    /// to the board (HX-Redirect) and failures re-render the setup form
    /// with a banner instead of the Router fragment/JSON error.
    then: Option<String>,
}

async fn ui_add_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<UiAddAccountForm>,
) -> Result<(HeaderMap, Html<String>), ApiError> {
    require_human(&state, &headers)?;
    let to_board = form.then.as_deref() == Some("/");
    let models: Vec<String> = form.models.as_deref().unwrap_or("")
        .split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect();
    match add_account_internal(&state, &form.name, &form.endpoint, &form.api_key, models) {
        Ok(_) => {
            let mut out = HeaderMap::new();
            if to_board {
                if let Ok(v) = "/".parse() {
                    out.insert("HX-Redirect", v);
                }
            }
            Ok((out, router_main_html(&state).await))
        }
        Err(e) => {
            if to_board {
                let msg = e
                    .1
                    .0
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("could not add the account — check the endpoint and key")
                    .to_string();
                Ok((HeaderMap::new(), Html(templates::setup_main(Some(&msg)))))
            } else {
                Err(e)
            }
        }
    }
}

async fn ui_enable_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    set_account_enabled_internal(&state, &id, true)?;
    Ok(router_main_html(&state).await)
}

async fn ui_disable_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    set_account_enabled_internal(&state, &id, false)?;
    Ok(router_main_html(&state).await)
}

async fn ui_test_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let _ = test_account_impl(&state, &id).await?;
    Ok(router_main_html(&state).await)
}

#[derive(Deserialize)]
struct UiCreateProjectForm {
    name: String,
    path: String,
    image: Option<String>,
    test_command: Option<String>,
    lint_command: Option<String>,
    estimation_type: Option<String>,
    git_subdir: Option<String>,
}

async fn ui_create_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<UiCreateProjectForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let req = CreateProjectReq {
        name: form.name,
        path: form.path,
        image: form.image,
        test_command: form.test_command,
        lint_command: form.lint_command,
        estimation_type: form.estimation_type,
        git_subdir: form.git_subdir,
    };
    create_project_internal(&state, &req)?;
    Ok(Html(projects_main_string(&state)?))
}

async fn ui_devops_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let ticket_id = state.store.list_tickets().unwrap_or_default()
        .into_iter()
        .filter(|t| t.project_id == id)
        .max_by_key(|t| t.updated_at)
        .map(|t| t.id);
    if let Some(tid) = ticket_id {
        tokio::spawn(scheduler::run_devops_once(state.clone(), tid));
    }
    Ok(Html(projects_main_string(&state)?))
}

async fn ui_setup_team(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let p = state.store.get_project(&id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "project not found"))?;
    ensure_project_team(&state, &p)?;
    Ok(Html(projects_main_string(&state)?))
}

#[derive(Deserialize)]
struct ImportGitReq {
    subdir: Option<String>,
}

fn load_project(state: &AppState, id: &str) -> Result<Project, ApiError> {
    state
        .store
        .get_project(id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "project not found"))
}

/// The folder scope a git import/sync should scan: the explicit
/// request value when non-blank, else the project's remembered
/// scope, else the whole repo.
fn effective_subdir(requested: Option<&str>, project: &Project) -> String {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => project.profile.git_subdir.clone(),
    }
}

/// An explicit folder scope on an import/sync becomes the project's
/// remembered scope, so later Sync git runs don't need it repeated
/// (and can never silently fall back to the whole repo).
fn remember_scope(
    state: &AppState,
    project: &mut Project,
    requested: Option<&str>,
) -> Result<(), ApiError> {
    let Some(s) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let normalized = crate::git_import::normalize_subdir(s)
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    if project.profile.git_subdir == normalized {
        return Ok(());
    }
    project.profile.git_subdir = normalized;
    state
        .store
        .put_project(project)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// Remember the outcome of the latest git import/sync per project,
/// rendered as the tracking line on its project card.
fn record_git_sync(
    state: &AppState,
    project_id: &str,
    summary: &crate::git_import::ImportSummary,
) {
    let value = json!({
        "at": Utc::now().format("%Y-%m-%d %H:%M").to_string(),
        "tickets_created": summary.tickets_created,
        "commits": summary.commits,
        "mapped": summary.mapped,
        "notes_written": summary.notes_written,
        "notes_failed": summary.notes_failed,
        "clusters_skipped": summary.clusters_skipped,
        "subdir": summary.subdir,
    });
    let _ = state.store.put_handoff(&format!("gitsync:{project_id}"), &value);
}

/// One-line git tracking summary per project for the Projects page:
/// how many commits map to ticket refs, when it last synced, and
/// how many ref notes are stamped in the repo.
fn git_tracking_lines(
    state: &AppState,
    projects: &[Project],
) -> std::collections::HashMap<String, String> {
    let tickets = state.store.list_tickets().unwrap_or_default();
    let mut lines = std::collections::HashMap::new();
    for p in projects {
        let prefix = factory_domain::project_ref_prefix(&p.name);
        let max_number = tickets
            .iter()
            .filter(|t| t.project_id == p.id)
            .map(|t| t.number)
            .max()
            .unwrap_or(0);
        let range = if max_number > 0 && !prefix.is_empty() {
            format!("{prefix}-1…{prefix}-{max_number}")
        } else {
            "no numbered tickets yet".to_string()
        };
        let line = match state
            .store
            .get_handoff(&format!("gitsync:{}", p.id))
            .ok()
            .flatten()
        {
            Some(v) => {
                let mapped = v.get("mapped").and_then(|x| x.as_u64()).unwrap_or(0);
                let at = v.get("at").and_then(|x| x.as_str()).unwrap_or("?");
                let created = v
                    .get("tickets_created")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let notes = v
                    .get("notes_written")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let failed = v
                    .get("notes_failed")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let scope = v
                    .get("subdir")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" · scope {s}"))
                    .unwrap_or_default();
                let notes_txt = if failed > 0 {
                    format!(" · {notes} ref notes stamped in git ({failed} failed)")
                } else if notes > 0 {
                    format!(" · {notes} ref notes stamped in git")
                } else {
                    String::new()
                };
                format!(
                    "Git tracking: {mapped} commits mapped to {range} · last synced {at} \
                     ({created} new tickets){notes_txt}{scope} · `git log --show-notes` shows each commit's ref."
                )
            }
            None => format!(
                "Git tracking: not synced yet ({range}). Sync git files tickets for \
                 commits without one and stamps each commit with its ref as a git note."
            ),
        };
        lines.insert(p.id.clone(), line);
    }
    lines
}

fn projects_main_string(state: &AppState) -> Result<String, ApiError> {
    let projects = state.store.list_projects().map_err(store_err)?;
    let agents = state.store.list_agents().map_err(store_err)?;
    let lines = git_tracking_lines(state, &projects);
    Ok(templates::projects_main(&projects, &agents, &lines))
}

/// Switch a project's estimation scheme and migrate its tickets:
/// sizes already live on the shared numeric scale (canonical
/// S=2/M=5/L=13), so migration snaps any off-scale value to the
/// nearest Fibonacci number and persists the change.
fn set_project_estimation(
    state: &AppState,
    project: &mut Project,
    estimation_type: EstimationType,
) -> Result<usize, ApiError> {
    project.profile.estimation_type = estimation_type;
    state
        .store
        .put_project(project)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut migrated = 0usize;
    for mut t in state
        .store
        .list_tickets()
        .map_err(store_err)?
        .into_iter()
        .filter(|t| t.project_id == project.id)
    {
        let snapped = factory_domain::snap_to_fibonacci_size(t.size);
        if snapped != t.size {
            t.size = snapped;
            state
                .store
                .put_ticket(&t)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            migrated += 1;
        }
    }
    Ok(migrated)
}

/// POST /api/projects/{id}/import-git — import the repo's git history
/// as tickets (clustered, dated, numbered; reruns only add new work).
async fn import_git_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ImportGitReq>,
) -> Result<Json<crate::git_import::ImportSummary>, ApiError> {
    require_human(&state, &headers)?;
    let mut p = load_project(&state, &id)?;
    remember_scope(&state, &mut p, req.subdir.as_deref())?;
    let subdir = effective_subdir(req.subdir.as_deref(), &p);
    let summary = crate::git_import::import_project_history(&state, &p, &subdir)
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    record_git_sync(&state, &id, &summary);
    Ok(Json(summary))
}

/// POST /api/projects/{id}/sync-git — re-scan the repo (the project's
/// remembered folder scope unless overridden) and file tickets for
/// every commit that doesn't have one yet, numbered next in
/// sequence. Already-tracked commits keep their refs; their git
/// notes are backfilled when missing.
async fn sync_git_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<ImportGitReq>>,
) -> Result<Json<crate::git_import::ImportSummary>, ApiError> {
    require_human(&state, &headers)?;
    let req = body.map(|Json(r)| r).unwrap_or(ImportGitReq { subdir: None });
    let mut p = load_project(&state, &id)?;
    remember_scope(&state, &mut p, req.subdir.as_deref())?;
    let subdir = effective_subdir(req.subdir.as_deref(), &p);
    let summary = crate::git_import::import_project_history(&state, &p, &subdir)
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    record_git_sync(&state, &id, &summary);
    Ok(Json(summary))
}

/// POST /api/projects/{id}/git-sync/forget — forget every git-import/// scope for this project (whole repo and folder scopes) plus the
/// last-sync summary. Tickets stay; the next import starts clean and
/// re-numbers from the highest existing ticket. Use after importing
/// the wrong scope or to re-file history differently.
async fn forget_git_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let _ = load_project(&state, &id)?;
    let mut cleared = 0usize;
    for key in state
        .store
        .handoff_keys(&format!("gitimport:{id}"))
        .map_err(store_err)?
    {
        state.store.delete_handoff(&key).map_err(store_err)?;
        cleared += 1;
    }
    let _ = state.store.delete_handoff(&format!("gitsync:{id}"));
    Ok(Json(json!({ "project_id": id, "scopes_forgotten": cleared })))
}

#[derive(Deserialize)]
struct CreateReleaseReq {
    #[serde(default)]
    title: String,
}

/// POST /api/projects/{id}/releases — stage a preview release (merge
/// the integration branch to preview, build, collect artifacts).
async fn create_release_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<CreateReleaseReq>>,
) -> Result<Json<factory_domain::Release>, ApiError> {
    require_human(&state, &headers)?;
    let req = body
        .map(|Json(r)| r)
        .unwrap_or(CreateReleaseReq { title: String::new() });
    let title = if req.title.trim().is_empty() {
        let project = load_project(&state, &id)?;
        name_release(&state, &project).await
    } else {
        req.title
    };
    let release = crate::deploy::start_preview(&state, &id, &title)
        .map_err(|e| err(StatusCode::CONFLICT, e))?;
    Ok(Json(release))
}

/// POST /api/releases/{id}/promote — promote a preview to production.
async fn promote_release_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<factory_domain::Release>, ApiError> {
    require_human(&state, &headers)?;
    let release =
        crate::deploy::promote(&state, &id).map_err(|e| err(StatusCode::CONFLICT, e))?;
    Ok(Json(release))
}

/// GET /api/projects/{id}/releases — release history, newest first.
async fn list_releases_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<factory_domain::Release>>, ApiError> {
    require_human(&state, &headers)?;
    let releases: Vec<factory_domain::Release> = state
        .store
        .list_releases()
        .map_err(store_err)?
        .into_iter()
        .filter(|r| r.project_id == id)
        .collect();
    Ok(Json(releases))
}

/// GET /artifacts/{release_id}/{file} — download a release artifact
/// (an APK, IPA or built tarball) from the factory's artifact store.
async fn artifact_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((release_id, file)): Path<(String, String)>,
) -> Result<axum::response::Response, ApiError> {
    require_human(&state, &headers)?;
    // Never let a crafted name escape the release's folder.
    let file = file.replace('\\', "/");
    if file.contains("..") || file.contains('/') {
        return Err(err(StatusCode::BAD_REQUEST, "invalid artifact name"));
    }
    let path = crate::deploy::artifact_dir(&state, &release_id).join(&file);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| err(StatusCode::NOT_FOUND, "artifact not found"))?;
    let mime = if file.to_ascii_lowercase().ends_with(".apk") {
        "application/vnd.android.package-archive"
    } else if file.to_ascii_lowercase().ends_with(".ipa") {
        "application/octet-stream"
    } else if file.to_ascii_lowercase().ends_with(".zip") {
        "application/zip"
    } else {
        "application/octet-stream"
    };
    let mut res = axum::response::Response::new(axum::body::Body::from(bytes));
    let h = res.headers_mut();
    h.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static(mime),
    );
    if let Ok(v) = axum::http::HeaderValue::from_str(&format!(
        "attachment; filename=\"{file}\""
    )) {
        h.insert(axum::http::header::CONTENT_DISPOSITION, v);
    }
    Ok(res)
}

/// GET /api/projects/{id}/git-ref/{hash} — resolve a commit hash
/// (full or ≥7-char prefix) to the ticket ref tracking it.
async fn git_ref_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, hash)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let p = load_project(&state, &id)?;
    match crate::git_import::lookup_commit(&state, &p, &hash) {
        Some(found) => Ok(Json(json!({
            "hash": found.hash,
            "ref": found.ref_label,
            "ticket_id": found.ticket_id,
            "title": found.title,
            "ticket_url": if found.ticket_id.is_empty() {
                String::new()
            } else {
                format!("/tickets/{}", found.ticket_id)
            },
        }))),
        None => Err(err(
            StatusCode::NOT_FOUND,
            format!("no ticket tracks commit {hash} in this project (run Sync git)"),
        )),
    }
}

#[derive(Deserialize)]
struct SetEstimationReq {
    estimation_type: String,
}

/// POST /api/projects/{id}/estimation — switch the project's
/// estimation scheme ("tshirt" ⇄ "fibonacci"); tickets migrate to
/// the shared numeric scale (S=2, M=5, L=13 canonical).
async fn set_estimation_ep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SetEstimationReq>,
) -> Result<Json<Value>, ApiError> {
    require_human(&state, &headers)?;
    let estimation_type = parse_estimation_type(&req.estimation_type).ok_or_else(|| {
        err(
            StatusCode::BAD_REQUEST,
            "estimation_type must be \"tshirt\" or \"fibonacci\"",
        )
    })?;
    let mut p = load_project(&state, &id)?;
    let migrated = set_project_estimation(&state, &mut p, estimation_type.clone())?;
    Ok(Json(json!({
        "project_id": id,
        "estimation_type": estimation_type_str(&estimation_type),
        "tickets_migrated": migrated,
    })))
}

#[derive(Deserialize)]
struct UiImportGitForm {
    subdir: Option<String>,
}

async fn ui_import_git(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UiImportGitForm>,
) -> Result<(HeaderMap, Html<String>), ApiError> {
    require_human(&state, &headers)?;
    let mut p = load_project(&state, &id)?;
    remember_scope(&state, &mut p, form.subdir.as_deref())?;
    let subdir = effective_subdir(form.subdir.as_deref(), &p);
    let summary = crate::git_import::import_project_history(&state, &p, &subdir)
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    record_git_sync(&state, &id, &summary);
    let mut out = HeaderMap::new();
    // Land on the imported project's board: select it via the topbar
    // cookie and HTMX-redirect when anything actually arrived.
    if let Ok(cookie) =
        HeaderValue::from_str(&format!("{PROJECT_COOKIE}={id}; Path=/; SameSite=Lax"))
    {
        out.insert(axum::http::header::SET_COOKIE, cookie);
    }
    if summary.tickets_created > 0 {
        if let Ok(loc) = HeaderValue::from_str("/") {
            out.insert(axum::http::HeaderName::from_static("HX-Redirect"), loc);
        }
    }
    Ok((out, Html(projects_main_string(&state)?)))
}

#[derive(Deserialize)]
struct UiSyncGitForm {
    subdir: Option<String>,
}

/// POST /ui/projects/{id}/sync-git — the Sync git button: scan the
/// project's remembered folder scope and file tickets for every
/// commit without one (including commits other apps landed since).
async fn ui_sync_git(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UiSyncGitForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut p = load_project(&state, &id)?;
    remember_scope(&state, &mut p, form.subdir.as_deref())?;
    let subdir = effective_subdir(form.subdir.as_deref(), &p);
    let summary = crate::git_import::import_project_history(&state, &p, &subdir)
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    record_git_sync(&state, &id, &summary);
    Ok(Html(projects_main_string(&state)?))
}

#[derive(Deserialize)]
struct UiEstimationForm {
    estimation_type: String,
}

/// POST /ui/projects/{id}/estimation — the per-project estimation
/// switch (project card): flip T-shirt ⇄ Fibonacci, migrating the
/// project's ticket sizes to the shared numeric scale.
async fn ui_set_estimation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UiEstimationForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let estimation_type = parse_estimation_type(&form.estimation_type).ok_or_else(|| {
        err(
            StatusCode::BAD_REQUEST,
            "estimation_type must be tshirt or fibonacci",
        )
    })?;
    let mut p = load_project(&state, &id)?;
    set_project_estimation(&state, &mut p, estimation_type)?;
    Ok(Html(projects_main_string(&state)?))
}

#[derive(Deserialize)]
struct UiDeployForm {
    integration_branch: Option<String>,
    preview_branch: Option<String>,
    prod_branch: Option<String>,
    preview_url: Option<String>,
    preview_command: Option<String>,
    artifact_glob: Option<String>,
}

/// POST /ui/projects/{id}/deploy — save how this project ships:
/// integration/preview/production branches plus the preview build and
/// artifact pattern (e.g. `**/*.apk` for a mobile app).
async fn ui_save_deploy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UiDeployForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let mut p = load_project(&state, &id)?;
    let trimmed = |v: Option<String>, fallback: &str| -> String {
        v.map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback.to_string())
    };
    p.profile.deploy.integration_branch = trimmed(form.integration_branch, "");
    p.profile.deploy.preview_branch = trimmed(form.preview_branch, "preview");
    p.profile.deploy.prod_branch = trimmed(form.prod_branch, "main");
    p.profile.deploy.preview_url = form.preview_url.unwrap_or_default().trim().to_string();
    p.profile.deploy.preview_command = form.preview_command.unwrap_or_default().trim().to_string();
    p.profile.deploy.artifact_glob = form.artifact_glob.unwrap_or_default().trim().to_string();
    state.store.put_project(&p).map_err(store_err)?;
    Ok(Html(projects_main_string(&state)?))
}

/// Ask the PM to name a release. The human never types a release title:
/// the PM reads the finished tickets the release contains (and the
/// commits it brings) and writes the line a reviewer sees. Falls back
/// to the ticket refs when no model can answer.
async fn name_release(state: &AppState, project: &Project) -> String {
    let prefix = factory_domain::project_ref_prefix(&project.name);
    let all = state.store.list_tickets().unwrap_or_default();
    let listed: Vec<(String, String)> = crate::deploy::unreleased_tickets(state, project)
        .into_iter()
        .map(|reference| {
            let title = all
                .iter()
                .find(|t| t.project_id == project.id && t.ticket_ref(&prefix) == reference)
                .map(|t| t.title.clone())
                .unwrap_or_default();
            (reference, title)
        })
        .collect();
    let commits = crate::deploy::pending_commits(project, 15);
    let number = state
        .store
        .list_releases()
        .unwrap_or_default()
        .iter()
        .filter(|r| r.project_id == project.id)
        .map(|r| r.number)
        .max()
        .unwrap_or(0)
        + 1;
    let fallback = || pm::fallback_release_title(number, &listed);
    let system = pm::release_naming_prompt(
        &project.name,
        &listed,
        &commits,
        &project.profile.deploy.preview_branch,
    );
    let token = RunTokenInfo {
        run_id: format!("pm-release-{}", project.id),
        role: AgentRole::Pm,
        ticket_id: String::new(),
        capabilities: vec!["chat".into()],
    };
    let body = serde_json::json!({
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": "Name this release."},
        ],
        "max_tokens": 512,
        "temperature": 0.3,
    });
    let before = state.router.ledger.all().len();
    let Ok(resp) = state.router.chat_completions(&token, 5, body).await else {
        eprintln!("[deploy] release naming unavailable; using ticket titles");
        return fallback();
    };
    persist_new_usage(state, before);
    let content = resp
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or_default();
    pm::parse_release_title(content).unwrap_or_else(fallback)
}

#[derive(Deserialize)]
struct CreateReleaseForm {
    title: Option<String>,
}

fn deployments_view_for_project(
    state: &AppState,
    project_id: &str,
) -> Result<templates::DeploymentsView, ApiError> {
    let project = load_project(state, project_id)?;
    Ok(deployments_view(state, Some(&project)))
}

/// POST /ui/projects/{id}/releases — "Stage preview release": cuts a
/// release from the integration branch, builds the preview and keeps
/// its artifacts. The page polls while the build runs.
async fn ui_create_release(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<CreateReleaseForm>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let project = load_project(&state, &id)?;
    // The PM names the release; the human only presses the button.
    let title = match form.title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
        Some(explicit) => explicit,
        None => name_release(&state, &project).await,
    };
    crate::deploy::start_preview(&state, &id, &title)
        .map_err(|e| err(StatusCode::CONFLICT, e))?;
    Ok(Html(templates::deployments_main(&deployments_view_for_project(
        &state, &id,
    )?)))
}

/// POST /ui/releases/{id}/promote — human sign-off: land the preview's
/// exact commit on the production branch.
async fn ui_promote_release(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let release = crate::deploy::promote(&state, &id)
        .map_err(|e| err(StatusCode::CONFLICT, e))?;
    Ok(Html(templates::deployments_main(&deployments_view_for_project(
        &state,
        &release.project_id,
    )?)))
}

/// POST /ui/releases/{id}/delete — forget a release record (branches
/// and artifacts stay; history is never rewritten).
async fn ui_delete_release(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    let project_id = state
        .store
        .get_release(&id)
        .map_err(store_err)?
        .map(|r| r.project_id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "release not found"))?;
    crate::deploy::delete_release(&state, &id).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    Ok(Html(templates::deployments_main(&deployments_view_for_project(
        &state,
        &project_id,
    )?)))
}

async fn prompts_fragment_html(state: &AppState) -> Result<Html<String>, ApiError> {
    let prompts = state.store.list_prompts().map_err(store_err)?;
    Ok(Html(templates::prompts_fragment(&prompts)))
}

async fn ui_approve_prompt(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    set_prompt_approved(&state, &id, true)?;
    prompts_fragment_html(&state).await
}

async fn ui_rollback_prompt(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Html<String>, ApiError> {
    require_human(&state, &headers)?;
    set_prompt_approved(&state, &id, false)?;
    prompts_fragment_html(&state).await
}

#[cfg(test)]
mod profile_file_tests {
    use super::*;

    fn req(image: Option<&str>, test: Option<&str>, lint: Option<&str>) -> CreateProjectReq {
        CreateProjectReq {
            name: "t".into(),
            path: ".".into(),
            image: image.map(str::to_string),
            test_command: test.map(str::to_string),
            lint_command: lint.map(str::to_string),
            estimation_type: None,
            git_subdir: None,
        }
    }

    #[test]
    fn file_fills_gaps_and_request_wins() {
        let file: FileProfile = toml::from_str(
            r#"
            image = "localhost/agent-factory-rust:v1"
            test_command = "cargo test"
            [budgets]
            default_steps = 20
            [model_policy]
            default_model = "some/model"
            "#,
        )
        .unwrap();
        // Explicit image in the request wins; blank test falls back to the file.
        let p = resolve_profile(&req(Some("localhost/agent-factory-node:v1"), Some(""), None), Some(file));
        assert_eq!(p.image, "localhost/agent-factory-node:v1");
        assert_eq!(p.test_command, "cargo test");
        assert_eq!(p.budgets.default_steps, 20);
        // Untouched budget fields keep the M-tier defaults.
        assert_eq!(p.budgets.default_tokens, 8_000_000);
        assert_eq!(p.model_policy.default_model, "some/model");
    }

    #[test]
    fn defaults_without_file() {
        let p = resolve_profile(&req(None, Some(""), None), None);
        assert_eq!(p.image, "localhost/agent-factory-base:v1");
        assert_eq!(p.test_command, "");
        assert_eq!(p.budgets, factory_domain::BudgetConfig::for_size(5));
    }

    #[test]
    fn zero_budget_fields_mean_unset() {
        let file: FileProfile = toml::from_str(
            "[budgets]\ndefault_steps = 0\ndefault_tokens = 5\nmax_fix_rounds = 0\n",
        )
        .unwrap();
        let p = resolve_profile(&req(None, None, None), Some(file));
        assert_eq!(p.budgets.default_steps, 80); // M default kept
        assert_eq!(p.budgets.default_tokens, 5);
        assert_eq!(p.budgets.max_fix_rounds, 0); // honoured as-is
    }

    #[test]
    fn missing_and_invalid_profile_file() {
        let dir = std::env::temp_dir().join(format!("factory-profile-test-{}", Uuid::new_v4()));
        // No .factory/profile.toml -> no file profile, no error.
        assert!(load_project_file(dir.to_str().unwrap()).unwrap().is_none());
        // Invalid TOML -> 400 naming the file (never a silent fallback).
        let dot = dir.join(".factory");
        std::fs::create_dir_all(&dot).unwrap();
        std::fs::write(dot.join("profile.toml"), "image = [unclosed\n").unwrap();
        let e = load_project_file(dir.to_str().unwrap()).unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_creation_seeds_team_idempotently() {
        let dir = std::env::temp_dir().join(format!("factory-team-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::state::Config {
            bind: "127.0.0.1:4319".parse().unwrap(),
            db_path: dir.join("factory.redb"),
            keys_path: dir.join("router-keys.json"),
            container_mode: crate::podman::ContainerMode::Local,
            agent_bin: std::path::PathBuf::new(),
            access_token: None,
            concurrency: 1,
        };
        let state = crate::bootstrap(config).expect("bootstrap");
        let req = CreateProjectReq {
            name: "self".into(),
            path: dir.to_string_lossy().into_owned(),
            image: Some("localhost/agent-factory-rust:v1".into()),
            test_command: None,
            lint_command: None,
            estimation_type: None,
            git_subdir: None,
        };
        let p = create_project_internal(&state, &req).expect("create project");
        let agents = state.store.list_agents().unwrap();
        assert_eq!(agents.len(), 6, "default team should be seeded on onboarding");
        assert!(agents.iter().filter(|a| a.role == AgentRole::Dev).all(|a| a.stack_fit == vec!["rust".to_string()]));
        // Names are quirky human names (the role column says the job),
        // unique across the roster — never dev-1/hr-1 style labels.
        let mut names: Vec<&str> = agents.iter().map(|a| a.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["Cosmo", "Dex", "Juniper", "Koda", "Pippa", "Tilly"]);
        // Backfill is idempotent — also after a rename (quota is per
        // role, not per name, so a renamed agent is never re-created).
        // Rename "Dex" specifically so the freed name below is stable.
        let mut renamed = agents.iter().find(|a| a.name == "Dex").unwrap().clone();
        renamed.name = "Renamed Dev".into();
        state.store.put_agent(&renamed).unwrap();
        let created = ensure_project_team(&state, &p).unwrap();
        assert!(created.is_empty());
        assert_eq!(state.store.list_agents().unwrap().len(), 6);
        // A second project's team gets *different* names (globally
        // unique), so rosters never show twin-looking agents again.
        let req2 = CreateProjectReq {
            name: "second".into(),
            path: dir.join("second").to_string_lossy().into_owned(),
            image: Some("localhost/agent-factory-rust:v1".into()),
            test_command: None,
            lint_command: None,
            estimation_type: None,
            git_subdir: None,
        };
        let p2 = create_project_internal(&state, &req2).expect("second project");
        let agents2: Vec<Agent> = state
            .store
            .list_agents()
            .unwrap()
            .into_iter()
            .filter(|a| a.project_id == p2.id)
            .collect();
        assert_eq!(agents2.len(), 6);
        let mut names2: Vec<&str> = agents2.iter().map(|a| a.name.as_str()).collect();
        names2.sort();
        // "Dex" was freed by the rename above, so project two's first
        // dev legitimately takes it; the rest differ from project one.
        assert_eq!(names2, vec!["Cleo", "Dex", "Juno", "Orin", "Pepper", "Ziggy"]);
        let mut all_now: Vec<String> = state.store.list_agents().unwrap().iter().map(|a| a.name.to_lowercase()).collect();
        all_now.sort();
        all_now.dedup();
        assert_eq!(all_now.len(), 12, "agent names must be globally unique at all times");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Agents follow the tenant (project) model: the roster shows only
    /// the topbar-selected project's team, agents can be renamed
    /// (uniquely within their project), and deleting a project removes
    /// its agents too.
    #[tokio::test]
    async fn agents_roster_scoped_rename_and_project_delete() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!("factory-agents-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::state::Config {
            bind: "127.0.0.1:4319".parse().unwrap(),
            db_path: dir.join("factory.redb"),
            keys_path: dir.join("router-keys.json"),
            container_mode: crate::podman::ContainerMode::Local,
            agent_bin: std::path::PathBuf::new(),
            access_token: None,
            concurrency: 1,
        };
        let state = crate::bootstrap(config).expect("bootstrap");
        let store = state.store.clone();
        add_account_internal(&state, "t", "https://openrouter.ai/api/v1", "sk-test", vec![]).expect("account");
        let app = build_app(state);

        // Two projects (each auto-seeds its team of 6).
        let mut project_ids = Vec::new();
        for name in ["one", "two"] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/projects")
                        .header("content-type", "application/json")
                        .body(Body::from(format!(r#"{{"name":"{name}","path":"/tmp/{name}"}}"#)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::CREATED);
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            project_ids.push(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let (pa, pb) = (project_ids[0].clone(), project_ids[1].clone());
        let all = store.list_agents().unwrap();
        assert_eq!(all.len(), 12);
        let mut all_names: Vec<&str> = all.iter().map(|a| a.name.as_str()).collect();
        all_names.sort();
        all_names.dedup();
        assert_eq!(all_names.len(), 12, "agent names must be globally unique");

        // Roster scoped to the cookie-selected project: A's team only.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agents")
                    .header("cookie", format!("factory_project={pa}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains("Juniper"), "project A HR must show: {html}");
        assert!(html.contains("Dex"), "project A dev must show");
        assert!(!html.contains("Ziggy"), "project B dev must NOT show on A's roster");
        assert!(!html.contains("Juno"), "project B HR must NOT show on A's roster");

        // Rename: clash within the project is a 409, a fresh name works.
        // (Use the *other* dev's actual name — `find` order is by UUID,
        // so hardcoding "Koda" would flake whenever deva IS Koda.)
        let devs_a: Vec<&Agent> = all.iter().filter(|a| a.project_id == pa && a.role == AgentRole::Dev).collect();
        let deva = devs_a[0];
        let other_dev_name = devs_a[1].name.clone();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/agents/{}/rename", deva.id))
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"name":"{other_dev_name}"}}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT, "duplicate name in project must conflict");
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/agents/{}/rename", deva.id))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"Renamed Dev"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["name"], "Renamed Dev");

        // Delete project B (while the cookie points at it): agents go
        // with it and the cookie is cleared.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/projects/{pb}"))
                    .header("cookie", format!("factory_project={pb}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let cookie = res.headers().get("set-cookie").unwrap().to_str().unwrap().to_string();
        assert!(cookie.contains("Max-Age=0"), "cookie pointing at deleted project must clear: {cookie}");
        assert_eq!(store.list_agents().unwrap().len(), 6, "only project A's agents remain");
        assert_eq!(store.list_projects().unwrap().len(), 1);
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/projects/{pb}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seed_prompts_and_skills_seeds_roles_and_backfills() {
        // Fresh store: every role gets an approved role prompt and
        // pre-skills agents get role-default skills; a hand-edited
        // role prompt is never overwritten on re-seed.
        let dir = std::env::temp_dir().join(format!("factory-seed-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::Store::open(&dir.join("t.redb")).unwrap();
        let agent = Agent {
            id: "a1".into(),
            name: "Dex".into(),
            role: AgentRole::Dev,
            project_id: "p1".into(),
            active: true,
            tools: vec![],
            stack_fit: vec![],
            skills: vec![],
            score: factory_domain::Scorecard { qa_pass_rate: 0.0, tokens_per_success: 0.0, loop_incidents: 0 },
        };
        store.put_agent(&agent).unwrap();
        seed_prompts_and_skills(&store);
        for role in [
            AgentRole::Pm,
            AgentRole::Designer,
            AgentRole::Dev,
            AgentRole::Qa,
            AgentRole::DevOps,
            AgentRole::Hr,
        ] {
            let p = store.active_prompt(&role).unwrap().expect("seeded role prompt");
            assert!(p.len() > 200, "{} seeded prompt too thin", role.as_str());
        }
        let backfilled = store.get_agent("a1").unwrap().unwrap();
        assert_eq!(backfilled.skills, vec!["rust".to_string()]);
        let custom = factory_domain::PromptVersion {
            id: "custom".into(),
            agent_role: AgentRole::Dev,
            content: "Custom dev prompt.".into(),
            approved: true,
            approved_at: Some(Utc::now()),
            created_at: Utc::now(),
            agent_id: None,
        };
        store.put_prompt(&custom).unwrap();
        seed_prompts_and_skills(&store);
        assert_eq!(
            store.active_prompt(&AgentRole::Dev).unwrap().as_deref(),
            Some("Custom dev prompt.")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Agent subpage: personal notebook (budget-capped), editable
    /// prompt, and the agent-curated remember/forget run endpoints.
    #[tokio::test]
    async fn agent_page_experiences_prompt_and_remember() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!("factory-exp-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::state::Config {
            bind: "127.0.0.1:4319".parse().unwrap(),
            db_path: dir.join("factory.redb"),
            keys_path: dir.join("router-keys.json"),
            container_mode: crate::podman::ContainerMode::Local,
            agent_bin: std::path::PathBuf::new(),
            access_token: None,
            concurrency: 1,
        };
        let state = crate::bootstrap(config).expect("bootstrap");
        let store = state.store.clone();
        add_account_internal(&state, "t", "https://openrouter.ai/api/v1", "sk-test", vec![]).expect("account");
        let app = build_app(state);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/projects")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"one","path":"/tmp/one"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let project_id = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let dev = store
            .list_agents()
            .unwrap()
            .into_iter()
            .find(|a| a.role == AgentRole::Dev)
            .expect("seeded dev");

        // JSON add + list round-trip.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/experiences")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"agent_id":"{}","text":"undocumented bug: foo() drops the last field"}}"#, dev.id)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["budget"], 12_000);
        assert!(v["used_chars"].as_u64().unwrap() > 0);

        // Agent subpage shows the notebook and the prompt editor.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/agents/{}", dev.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains("undocumented bug: foo() drops the last field"), "notebook on subpage: {html}");
        assert!(html.contains("Experiences"), "experiences section");
        assert!(html.contains("Prompt"), "prompt section");
        assert!(html.contains(&dev.name), "agent name heading");

        // UI add returns the refreshed fragment.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/ui/experiences/{}/add", dev.id))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("text=second+note"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let frag = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(frag.contains("second note"), "fragment after UI add: {frag}");

        // UI delete removes the first note.
        let first_id = store.experiences_for_agent(&dev.id).unwrap()[0].id.clone();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/ui/experiences/{}/{first_id}/delete", dev.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let frag = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!frag.contains("undocumented bug"), "note gone after delete: {frag}");
        assert!(frag.contains("second note"), "other note survives");

        // Prompt edit saves an approved role prompt + redirects back.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/ui/prompts/{}/edit", dev.id))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("content=You+are+Dex.+Be+quirky."))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let hx = res.headers().get("hx-redirect").unwrap().to_str().unwrap().to_string();
        assert_eq!(hx, format!("/agents/{}", dev.id));
        assert_eq!(
            store.effective_prompt(&dev.id, &AgentRole::Dev).unwrap().as_deref(),
            Some("You are Dex. Be quirky.")
        );
        assert_eq!(
            store.active_prompt(&AgentRole::Dev).unwrap().as_deref(),
            Some(default_role_prompt(&AgentRole::Dev)),
            "agent-page save must not overwrite the shared (seeded) role prompt"
        );

        // Budget is enforced: 12k+ chars fails.
        let big = "x".repeat(12_001);
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/experiences")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"agent_id":"{}","text":"{big}"}}"#, dev.id)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!res.status().is_success(), "over-budget note must fail, got {}", res.status());

        // Agent-curated remember/forget through a run token.
        let ticket = Ticket::new("t-exp", "Learn something", &project_id, 5, Priority::Normal);
        store.put_ticket(&ticket).unwrap();
        let plain = crate::tokens::generate_token();
        let run = factory_domain::Run {
            id: "run-exp-1".into(),
            ticket_id: "t-exp".into(),
            role: AgentRole::Dev,
            agent_id: dev.id.clone(),
            token_hash: crate::tokens::hash_token(&plain),
            status: RunStatus::Running,
            steps: 0,
            input_tokens: 0,
            output_tokens: 0,
            cost: 0.0,
            started_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.put_run(&run).unwrap();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/runs/run-exp-1/remember")
                    .header("authorization", format!("Bearer {plain}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"text":"agent-taught note"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "remember with run token");
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let exp_id = v["experience_id"].as_str().unwrap().to_string();
        assert!(store
            .experiences_for_agent(&dev.id)
            .unwrap()
            .iter()
            .any(|e| e.id == exp_id && e.text == "agent-taught note" && e.project_id == project_id));

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/runs/run-exp-1/forget")
                    .header("authorization", format!("Bearer {plain}"))
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"experience_id":"{exp_id}"}}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "forget with run token");
        assert!(!store.experiences_for_agent(&dev.id).unwrap().iter().any(|e| e.id == exp_id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ui_gates_to_setup_until_provider_account_exists() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!("factory-gate-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::state::Config {
            bind: "127.0.0.1:4319".parse().unwrap(),
            db_path: dir.join("factory.redb"),
            keys_path: dir.join("router-keys.json"),
            container_mode: crate::podman::ContainerMode::Local,
            agent_bin: std::path::PathBuf::new(),
            access_token: None,
            concurrency: 1,
        };
        let state = crate::bootstrap(config).expect("bootstrap");
        let app = build_app(state);

        // No provider yet: board and the other pages redirect to /setup.
        let res = app.clone().oneshot(Request::builder().uri("/").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/setup");
        for uri in ["/pm", "/agents", "/projects", "/tickets/some-id"] {
            let res = app.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::SEE_OTHER, "{uri} must redirect while gated");
        }
        // The setup wizard itself renders, and /router stays reachable.
        let res = app.clone().oneshot(Request::builder().uri("/setup").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("Connect a model provider to start"), "wizard headline missing");
        let res = app.clone().oneshot(Request::builder().uri("/router").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        // HTMX partials get HX-Redirect instead of a 303.
        let res = app.clone().oneshot(
            Request::builder().uri("/partials/board").header("HX-Request", "true").body(Body::empty()).unwrap(),
        ).await.unwrap();
        assert_eq!(res.headers().get("hx-redirect").unwrap(), "/setup");

        // Adding the first account from the wizard redirects to the board…
        let form = "name=test&endpoint=https%3A%2F%2Fopenrouter.ai%2Fapi%2Fv1&api_key=sk-test&then=%2F";
        let res = app.clone().oneshot(
            Request::builder().method("POST").uri("/ui/router/accounts")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form)).unwrap(),
        ).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("hx-redirect").unwrap(), "/");

        // …the board now renders, and /setup bounces back to it.
        let res = app.clone().oneshot(Request::builder().uri("/").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("board-wrap"), "board must render after first account");
        let res = app.clone().oneshot(Request::builder().uri("/setup").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PM chat (grill-before-create): the first chat message creates
    /// only an in-memory draft (title/description derived by the PM
    /// from the message — no form fields); replying through the same
    /// composer grills it to checklist-met, and creating persists a
    /// grilled ticket (DesignPending) and redirects to it. No LLM
    /// account is configured in tests, so the deterministic fallback
    /// files replies against the current frontier question.
    #[tokio::test]
    async fn pm_chat_grills_before_creating() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!("factory-pmchat-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::state::Config {
            bind: "127.0.0.1:4319".parse().unwrap(),
            db_path: dir.join("factory.redb"),
            keys_path: dir.join("router-keys.json"),
            container_mode: crate::podman::ContainerMode::Local,
            agent_bin: std::path::PathBuf::new(),
            access_token: None,
            concurrency: 1,
        };
        let state = crate::bootstrap(config).expect("bootstrap");
        let store = state.store.clone();
        let app = build_app(state);

        // A project for the grilled ticket to belong to (REST create).
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/projects")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"proj","path":"/tmp/proj"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let project_id = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Open the intake as a chat: one free-text message, multipart
        // like the real composer. No title/description/hint fields and
        // no project picker — the project comes from the topbar cookie
        // (the legacy project_id field is still honored here); the PM
        // derives title + description and estimates size/priority.
        let boundary = "PMBOUNDARY";
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"message\"\r\n\r\nExport button downloads a CSV. Customer is waiting on this.\r\n").as_bytes());
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"project_id\"\r\n\r\n{project_id}\r\n").as_bytes());
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/ui/pm-chat/message")
                    .header("content-type", format!("multipart/form-data; boundary={boundary}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains("name=\"draft_id\""), "draft reply composer must be present: {html}");
        assert!(!html.contains("Start grilling"), "no start form — chat is the intake: {html}");
        assert!(!html.contains("name=\"title\""), "no title field — PM derives it: {html}");
        // The PM made its own estimate from the message; it shows on
        // the pinned summary card (never asked of the human, and no
        // estimation narration bubble in the chat).
        assert!(html.contains(">High<"), "PM estimate must show on the summary card: {html}");
        assert!(!html.contains("I'll call it size"), "no estimation narration bubble: {html}");
        assert!(!html.contains("name=\"size\""), "no human size picker: {html}");
        assert!(!html.contains("name=\"priority\""), "no human priority picker: {html}");
        let draft_id = html
            .split("name=\"draft_id\" value=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("draft id in the reply composer's hidden field")
            .to_string();
        // Grill-before-create: the draft is NOT in the store yet.
        assert!(
            store.get_ticket(&draft_id).unwrap().is_none(),
            "draft must not be persisted before creation"
        );
        // …but the opening message is already in the permanent PM log.
        let log = store.pm_log_for_project(&project_id).unwrap();
        assert!(
            log.iter().any(|m| m.author == "You" && m.text.contains("waiting on this")),
            "opening chat message must land in the permanent log: {log:?}"
        );

        // Image attach: opening message with a PNG — logged with the
        // image, and the image itself serves from the PM endpoint.
        let mut png = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(b"factory-test-png-payload");
        let boundary = "PMBOUNDARY";
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"message\"\r\n\r\nHere is the mockup for the export button\r\n").as_bytes());
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"project_id\"\r\n\r\n{project_id}\r\n").as_bytes());
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"mock.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
        body.extend_from_slice(&png);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/ui/pm-chat/message")
                    .header("content-type", format!("multipart/form-data; boundary={boundary}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "image opening message");
        let log = store.pm_log_for_project(&project_id).unwrap();
        let with_image = log
            .iter()
            .find(|m| m.image_id.is_some())
            .expect("pm log turn carrying the attached image");
        assert_eq!(with_image.image_mime.as_deref(), Some("image/png"));
        let image_id = with_image.image_id.clone().unwrap();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/ui/pm-chat/images/{project_id}/{image_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "pm image must serve");
        let served = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        assert!(served.starts_with(&png[..8]), "served bytes must be the uploaded PNG");

        // Topbar project switch: cookie set + bounce back to next.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/ui/project")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("project={project_id}&next=/pm")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let cookie = res.headers().get("set-cookie").unwrap().to_str().unwrap().to_string();
        assert!(cookie.contains(&format!("factory_project={project_id}")), "cookie: {cookie}");
        assert_eq!(res.headers().get("location").unwrap(), "/pm");

        // Try to skip grilling with a thin case: the PM decides, and
        // a one-word case is refused in chat — the draft stays
        // unpersisted and grilling continues.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/ui/pm-chat/{draft_id}/skip"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("reason=no"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains("not much of a case"), "PM must refuse a thin skip case in chat: {html}");
        assert!(
            store.get_ticket(&draft_id).unwrap().is_none(),
            "PM refusal must not persist the draft"
        );

        // Reply through the same composer: with no LLM configured the
        // deterministic fallback files each message against the
        // current frontier question (criteria, then constraints) and
        // the PM bubble asks the next one — the grill completes in chat.
        let mut last_html = String::new();
        for answer in [
            "Export button downloads a CSV file\nExisting tests still pass",
            "No breaking changes",
        ] {
            let boundary = "PMBOUNDARY";
            let mut body: Vec<u8> = Vec::new();
            body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"message\"\r\n\r\n{answer}\r\n").as_bytes());
            body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"draft_id\"\r\n\r\n{draft_id}\r\n").as_bytes());
            body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/ui/pm-chat/message")
                        .header("content-type", format!("multipart/form-data; boundary={boundary}"))
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "message reply");
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            last_html = String::from_utf8(bytes.to_vec()).unwrap();
        }
        assert!(last_html.contains("PM checklist met"), "grill must complete in chat: {last_html}");

        // Create: persisted as a fully grilled ticket, redirect to it.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/ui/pm-chat/{draft_id}/create"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get("hx-redirect").unwrap(),
            format!("/tickets/{draft_id}").as_str()
        );
        let ticket = store
            .get_ticket(&draft_id)
            .unwrap()
            .expect("ticket persisted on create");
        assert_eq!(ticket.stage, Stage::DesignPending);
        assert_eq!(ticket.acceptance_criteria.len(), 2);
        assert!(ticket.pm_checklist_met);
        // PM-estimated triage persisted (opening message says the customer is waiting -> High).
        assert_eq!(ticket.priority, Priority::High);
        assert_eq!(ticket.size, 5);
        // The grill seeded the ticket chat: opening message is history,
        // but the estimate is NOT narrated as a bubble — it lives on
        // the ticket fields (size/priority set above).
        let chat = store.chat_for_ticket(&draft_id).unwrap();
        assert!(
            !chat.iter().any(|m| m.text.contains("I'll call it size")),
            "estimate narration must not appear as a bubble: {chat:?}"
        );
        assert!(
            chat.iter().any(|m| m.author == "You" && m.text.contains("waiting on this")),
            "opening message must be in ticket chat: {chat:?}"
        );
        // The permanent PM log recorded the whole exchange + handoff.
        let log = store.pm_log_for_project(&project_id).unwrap();
        assert!(
            log.iter().any(|m| m.kind == PmLogKind::TicketCreated && m.ticket_id.as_deref() == Some(draft_id.as_str())),
            "TicketCreated turn must be in the permanent log: {log:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ticket_chat_triage_and_images() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!("factory-test-chat-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::state::Config {
            bind: "127.0.0.1:4319".parse().unwrap(),
            db_path: dir.join("factory.redb"),
            keys_path: dir.join("router-keys.json"),
            container_mode: crate::podman::ContainerMode::Local,
            agent_bin: std::path::PathBuf::new(),
            access_token: None,
            concurrency: 1,
        };
        let state = crate::bootstrap(config).expect("bootstrap");
        let store = state.store.clone();
        let app = build_app(state);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/projects")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"proj","path":"/tmp/proj"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let project_id = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let ticket = Ticket::new("t-chat", "Export button", &project_id, 5, Priority::Normal);
        store.put_ticket(&ticket).unwrap();

        // Human re-triage on the ticket page (API here): PM estimate overridden.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tickets/t-chat/triage")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"size":"L","priority":"Urgent"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let t = store.get_ticket("t-chat").unwrap().expect("ticket");
        assert_eq!(t.size, 13);
        assert_eq!(t.priority, Priority::Urgent);
        let chat = store.chat_for_ticket("t-chat").unwrap();
        assert!(chat.iter().any(|m| m.text.contains("Re-triaged")), "re-triage must hit chat: {chat:?}");

        // Human sends a chat message with an example image attached.
        let mut png = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(b"factory-test-png-payload");
        let boundary = "TESTBOUNDARY";
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\nlook at this mockup\r\n").as_bytes(),
        );
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"mock.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&png);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/ui/tickets/t-chat/chat")
                    .header("content-type", format!("multipart/form-data; boundary={boundary}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // The message + image are in the ticket chat (API view).
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/tickets/t-chat/chat")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let msgs: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
        let with_image = msgs
            .iter()
            .find(|m| m.get("image_id").and_then(|v| v.as_str()).is_some())
            .expect("chat message carrying an image");
        assert!(with_image["text"].as_str().unwrap().contains("look at this mockup"));
        let image_id = with_image["image_id"].as_str().unwrap().to_string();

        // ...and the image itself serves for the <img> in the chat.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/ui/tickets/t-chat/images/{image_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let ct = res.headers().get("content-type").unwrap().to_str().unwrap().to_string();
        assert!(ct.contains("image/png"), "served mime: {ct}");
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        assert!(bytes.starts_with(&png[..8]), "served bytes must be the uploaded PNG");

        // A running subagent can fetch the human's example with its run token.
        let plain = crate::tokens::generate_token();
        let run = factory_domain::Run {
            id: "run-chat-1".into(),
            ticket_id: "t-chat".into(),
            role: AgentRole::Qa,
            agent_id: "qa-1".into(),
            token_hash: crate::tokens::hash_token(&plain),
            status: RunStatus::Running,
            steps: 0,
            input_tokens: 0,
            output_tokens: 0,
            cost: 0.0,
            started_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.put_run(&run).unwrap();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/runs/run-chat-1/chat-images/{image_id}"))
                    .header("authorization", format!("Bearer {plain}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "agent fetch of human example");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delete_ticket_removes_ticket_and_history() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!("factory-test-del-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::state::Config {
            bind: "127.0.0.1:4319".parse().unwrap(),
            db_path: dir.join("factory.redb"),
            keys_path: dir.join("router-keys.json"),
            container_mode: crate::podman::ContainerMode::Local,
            agent_bin: std::path::PathBuf::new(),
            access_token: None,
            concurrency: 1,
        };
        let state = crate::bootstrap(config).expect("bootstrap");
        let store = state.store.clone();
        let app = build_app(state);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/projects")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"proj","path":"/tmp/proj"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let project_id = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        let ticket = Ticket::new("t-del", "Junk ticket", &project_id, 2, Priority::Low);
        store.put_ticket(&ticket).unwrap();
        store
            .append_chat(&new_chat_message(
                "t-del",
                "You",
                None,
                None,
                None,
                ChatKind::Message,
                "hello".into(),
                None,
            ))
            .unwrap();
        store
            .put_design(&Design {
                version: 1,
                ticket_id: "t-del".into(),
                kind: DesignKind::Lightweight,
                summary: "spec".into(),
                decisions: vec![],
                api_notes: String::new(),
                visual_mock: None,
                created_at: Utc::now(),
            })
            .unwrap();
        let plain = crate::tokens::generate_token();
        let run = factory_domain::Run {
            id: "run-del-1".into(),
            ticket_id: "t-del".into(),
            role: AgentRole::Dev,
            agent_id: "dev-1".into(),
            token_hash: crate::tokens::hash_token(&plain),
            status: RunStatus::Blocked,
            steps: 1,
            input_tokens: 0,
            output_tokens: 0,
            cost: 0.0,
            started_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.put_run(&run).unwrap();
        store
            .add_event(&RunEvent {
                id: "ev-del-1".into(),
                run_id: "run-del-1".into(),
                kind: RunEventKind::Blocked,
                message: "boom".into(),
                timestamp: Utc::now(),
            })
            .unwrap();
        store
            .put_handoff("run-del-1", &json!({"summary": "did a thing"}))
            .unwrap();

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/tickets/t-del")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "delete endpoint");

        assert!(store.get_ticket("t-del").unwrap().is_none(), "ticket row gone");
        assert!(store.chat_for_ticket("t-del").unwrap().is_empty(), "chat gone");
        assert!(store.latest_design("t-del").unwrap().is_none(), "design gone");
        assert!(store.runs_for_ticket("t-del").unwrap().is_empty(), "runs gone");
        assert!(store.events_for_ticket("t-del").unwrap().is_empty(), "events gone");
        assert!(store.get_handoff("run-del-1").unwrap().is_none(), "handoff gone");
        assert!(
            store
                .run_id_for_token_hash(&crate::tokens::hash_token(&plain))
                .unwrap()
                .is_none(),
            "token index gone"
        );

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/tickets/t-del")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
