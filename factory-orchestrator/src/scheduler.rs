//! Scheduler + run pipeline (spec §5, §8).
//!
//! Concurrency = 1: the orchestrator auto-pulls Ready tickets (priority,
//! then FIFO). Each ticket runs a sequential pipeline:
//!   Dev container -> QA container (always separate) -> bounded fix rounds
//!   -> Done (+merge) | Human review (exception) | Blocked (preserved).
//! Size-tiered step/token/time/no-progress caps hard-stop sub-runs; a
//! loop-cap block gets one fresh retry with a different dev, then stays
//! Blocked for the human. Blocked preserves worktree+branch+logs+diff.

use std::collections::HashMap;
use std::time::Duration;

use chrono::Utc;
use factory_domain::{
    AgentRole, ChatKind, ChatMessage, Priority, Run, RunEvent, RunEventKind, RunStatus, Stage,
    StageEvent, StageMachine, Ticket,
};
use uuid::Uuid;

use crate::gitdrv;
use crate::hr;
use crate::podman::{self, AgentSpawn};
use crate::state::AppState;
use crate::store::Store;
use crate::tokens;

const TICK_POLL_MS: u64 = 1000;

pub async fn spawn_scheduler(state: AppState) {
    tokio::spawn(async move {
        loop {
            let busy = state.busy_ticket.lock().await.clone();
            // Global pause (tray/board control): start no new tickets while
            // paused; a running pipeline still finishes its current ticket.
            let paused = *state.global_paused.lock().await;
            if busy.is_none() && !paused {
                if let Some(ticket) = next_ready(&state.store) {
                    {
                        let mut b = state.busy_ticket.lock().await;
                        *b = Some(ticket.id.clone());
                    }
                    let st = state.clone();
                    let tid = ticket.id.clone();
                    tokio::spawn(async move {
                        run_pipeline(&st, &tid).await;
                        let mut b = st.busy_ticket.lock().await;
                        *b = None;
                    });
                }
            }
            tokio::time::sleep(Duration::from_millis(TICK_POLL_MS)).await;
        }
    });
}

pub fn next_ready(store: &Store) -> Option<Ticket> {
    let mut ready: Vec<Ticket> = store
        .list_tickets()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.stage == Stage::Ready)
        .collect();
    ready.sort_by(|a, b| {
        b.priority
            .value()
            .cmp(&a.priority.value())
            .then_with(|| a.created_at.cmp(&b.created_at))
    });
    ready.into_iter().next()
}

pub fn effective_budget(state: &AppState, ticket: &Ticket) -> factory_domain::BudgetConfig {
    // Size tiers are the per-ticket budget (§8); a project's profile
    // budget acts as a floor, never a ceiling — otherwise pinning a
    // profile (e.g. the self-host profile copied from the M tier)
    // silently makes every ticket run with M budgets and re-triaging
    // a ticket to L would change nothing.
    let tier = factory_domain::BudgetConfig::for_size(ticket.size.clone());
    if let Ok(Some(project)) = state.store.get_project(&ticket.project_id) {
        let p = &project.profile.budgets;
        if p.default_steps > 0 {
            return factory_domain::BudgetConfig {
                default_steps: p.default_steps.max(tier.default_steps),
                default_tokens: p.default_tokens.max(tier.default_tokens),
                default_wall_clock_secs: p
                    .default_wall_clock_secs
                    .max(tier.default_wall_clock_secs),
                max_fix_rounds: p.max_fix_rounds.max(tier.max_fix_rounds),
            };
        }
    }
    tier
}

fn stack_of(state: &AppState, ticket: &Ticket) -> String {
    if let Ok(Some(p)) = state.store.get_project(&ticket.project_id) {
        for s in ["node", "python", "rust", "go"] {
            if p.profile.image.contains(s) {
                return s.to_string();
            }
        }
    }
    "base".to_string()
}

fn agent_name_of(state: &AppState, agent_id: &str) -> String {
    state
        .store
        .get_agent(agent_id)
        .ok()
        .flatten()
        .map(|a| a.name)
        .unwrap_or_else(|| agent_id.to_string())
}

/// One turn in the ticket chat (spec §4): the PM's spawn notices and
/// each subagent's finish report. Persisted + broadcast like events.
#[allow(clippy::too_many_arguments)]
fn post_chat_turn(
    state: &AppState,
    ticket_id: &str,
    author: &str,
    role: Option<AgentRole>,
    agent_name: Option<String>,
    run_id: Option<String>,
    kind: ChatKind,
    text: &str,
) {
    let msg = ChatMessage {
        id: Uuid::new_v4().to_string(),
        ticket_id: ticket_id.to_string(),
        author: author.to_string(),
        role,
        agent_name,
        run_id: run_id.clone(),
        kind,
        text: text.to_string(),
        image_id: None,
        image_mime: None,
        timestamp: Utc::now(),
    };
    let _ = state.store.append_chat(&msg);
    state.broadcast(ticket_id, run_id.as_deref().unwrap_or(""), text, true);
}

/// Shared ticket history handed to every sub-run (spec §4: all agents
/// get the ticket's conversation). Recent turns only, size-capped;
/// image attachments are listed by id so agents can fetch them.
fn chat_history_text(state: &AppState, ticket_id: &str) -> String {
    let msgs = state.store.chat_for_ticket(ticket_id).unwrap_or_default();
    if msgs.is_empty() {
        return String::new();
    }
    let start = msgs.len().saturating_sub(60);
    let mut out = String::from(
        "Ticket conversation so far — you, the PM, the human and other subagents all read this same thread. \
         [image: id] marks an attached image; kanban_fetch_image downloads it into your worktree:\n",
    );
    for m in &msgs[start..] {
        let who = match &m.role {
            Some(r) => format!("{} ({})", m.author, r.label()),
            None => m.author.clone(),
        };
        let text: String = m.text.chars().take(600).collect();
        out.push_str(&format!("- {who}: {text}"));
        if let Some(img) = &m.image_id {
            out.push_str(&format!(" [image: {img}]"));
        }
        out.push('\n');
        if out.len() > 24_000 {
            break;
        }
    }
    out
}

fn log_event(state: &AppState, ticket_id: &str, run_id: &str, kind: RunEventKind, message: &str, milestone: bool) {
    let ev = RunEvent {
        id: Uuid::new_v4().to_string(),
        run_id: run_id.to_string(),
        kind,
        message: message.to_string(),
        timestamp: Utc::now(),
    };
    let _ = state.store.add_event(&ev);
    state.broadcast(ticket_id, run_id, message, milestone);
}

fn advance(state: &AppState, ticket: &mut Ticket, event: StageEvent, fix_rounds: usize) -> Result<Stage, String> {
    let budget = effective_budget(state, ticket);
    let mut machine = StageMachine::new(ticket.clone(), budget);
    machine.current = ticket.stage;
    machine.fix_rounds = fix_rounds;
    match machine.advance(event.clone()) {
        Ok(stage) => {
            *ticket = machine.ticket.clone();
            ticket.stage = stage;
            let _ = state.store.put_ticket(ticket);
            Ok(stage)
        }
        Err(e) => Err(format!("{:?}", e)),
    }
}

enum SubRunOutcome {
    Handoff { passed: bool, summary: String },
    Blocked { reason: String },
    TimedOut { what: String },
    Cancelled,
}

struct SubRunInfo {
    run: Run,
    outcome: SubRunOutcome,
}

async fn run_subrun(
    state: &AppState,
    ticket: &Ticket,
    role: AgentRole,
    agent_id: &str,
    human_note: &str,
) -> SubRunInfo {
    let project = state
        .store
        .get_project(&ticket.project_id)
        .ok()
        .flatten();
    let budget = effective_budget(state, ticket);
    // Submission-artifact snapshots for roles without run:handoff
    // (Designer submits a design, DevOps a profile proposal): a new
    // artifact during the run is their handoff (see outcome below).
    let design_before = state
        .store
        .latest_design(&ticket.id)
        .ok()
        .flatten()
        .map(|d| d.version)
        .unwrap_or(0);
    let profile_before: Option<String> = project.as_ref().and_then(|p| {
        state
            .store
            .get_handoff(&format!("profile:{}", p.id))
            .ok()
            .flatten()
            .map(|v| v.to_string())
    });
    let run_id = Uuid::new_v4().to_string();
    let plain_token = tokens::generate_token();
    let mut run = Run {
        id: run_id.clone(),
        ticket_id: ticket.id.clone(),
        role: role.clone(),
        agent_id: agent_id.to_string(),
        token_hash: tokens::hash_token(&plain_token),
        status: RunStatus::Running,
        steps: 0,
        input_tokens: 0,
        output_tokens: 0,
        cost: 0.0,
        started_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let _ = state.store.put_run(&run);
    let display_name = agent_name_of(state, agent_id);
    log_event(
        state,
        &ticket.id,
        &run_id,
        RunEventKind::StepStarted,
        &format!("{} run started (agent {})", role.as_str(), agent_id),
        true,
    );

    // Worktree (Dev creates; QA/Designer mount the same).
    let worktree = match &project {
        Some(p) => match gitdrv::ensure_worktree(std::path::Path::new(&p.path), &ticket.id) {
            Ok(w) => w,
            Err(e) => {
                run.status = RunStatus::Blocked;
                let _ = state.store.put_run(&run);
                post_chat_turn(
                    state,
                    &ticket.id,
                    &display_name,
                    Some(role.clone()),
                    Some(display_name.clone()),
                    Some(run_id.clone()),
                    ChatKind::Finished,
                    &format!("Blocked: worktree setup failed: {e}"),
                );
                return SubRunInfo {
                    run,
                    outcome: SubRunOutcome::Blocked { reason: format!("worktree setup failed: {e}") },
                };
            }
        },
        None => std::path::PathBuf::from("."),
    };

    let prompt_override = state.store.effective_prompt(&agent_id, &role).ok().flatten().unwrap_or_default();
    // In Podman mode the worktree is bind-mounted at /work inside the
    // container (podman.rs sets --workdir /work); the agent must use the
    // container-visible path — the host path does not exist in there.
    let resolved_mode = state.config.container_mode.clone().resolve().await;
    let agent_worktree = if resolved_mode == podman::ContainerMode::Podman {
        "/work".to_string()
    } else {
        worktree.display().to_string()
    };
    let mut env = HashMap::new();
    env.insert("FACTORY_ROLE".into(), role.as_str().to_string());
    env.insert("FACTORY_TICKET_ID".into(), ticket.id.clone());
    env.insert("FACTORY_RUN_ID".into(), run_id.clone());
    env.insert("FACTORY_RUN_TOKEN".into(), plain_token);
    env.insert("FACTORY_WORKTREE".into(), agent_worktree.clone());
    env.insert("FACTORY_API_URL".into(), format!("http://{}", state.config.bind));
    env.insert("FACTORY_MAX_STEPS".into(), budget.default_steps.to_string());
    if !human_note.trim().is_empty() {
        env.insert("FACTORY_HUMAN_NOTES".into(), human_note.to_string());
    }
    // Shared ticket history: every subagent reads the same conversation.
    let history = chat_history_text(state, &ticket.id);
    if !history.is_empty() {
        env.insert("FACTORY_TICKET_HISTORY".into(), history);
    }
    if !prompt_override.trim().is_empty() {
        env.insert("FACTORY_PROMPT_OVERRIDE".into(), prompt_override);
    }
    // Loaded skills (deep SKILL.md instruction bodies, PM-assigned by
    // role default or per-agent): injected whole, capped (see
    // crate::skills::render_env). Unknown names are skipped there.
    let agent_skills = state
        .store
        .get_agent(&agent_id)
        .ok()
        .flatten()
        .map(|a| a.skills)
        .unwrap_or_default();
    if !agent_skills.is_empty() {
        let rendered = crate::skills::render_env(&agent_skills);
        if rendered.contains("## Skill:") {
            env.insert("FACTORY_SKILLS".into(), rendered);
        }
    }
    // The agent's own notebook (~10% of a model context, curated by the
    // agent itself): injected so lessons from past tickets compound.
    // Lines carry the experience id in brackets so `forget` can target
    // a specific note during the run.
    let experiences = state.store.experiences_for_agent(&agent_id).unwrap_or_default();
    if !experiences.is_empty() {
        let lines: Vec<String> = experiences
            .iter()
            .map(|e| format!("- [{}] {}", e.id, e.text))
            .collect();
        env.insert(
            "FACTORY_EXPERIENCES".into(),
            format!("Your personal notes from past tickets (yours to curate — use remember/forget):\n{}", lines.join("\n")),
        );
    }
    if let Some(p) = &project {
        if !p.profile.test_command.is_empty() {
            env.insert("FACTORY_TEST_COMMAND".into(), p.profile.test_command.clone());
        }
        if !p.profile.lint_command.is_empty() {
            env.insert("FACTORY_LINT_COMMAND".into(), p.profile.lint_command.clone());
        }
    }

    let image = project
        .as_ref()
        .map(|p| p.profile.image.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost/agent-factory-base:v1".to_string());
    let spec = AgentSpawn {
        image,
        container_name: format!("factory-{}", &run_id[..8.min(run_id.len())]),
        worktree: worktree.clone(),
        env: env.clone(),
        agent_args: vec![
            "--role".into(),
            role.as_str().into(),
            "--ticket-id".into(),
            ticket.id.clone(),
            "--run-id".into(),
            run_id.clone(),
            "--worktree".into(),
            agent_worktree.clone(),
            "--api".into(),
            format!("http://{}", state.config.bind),
            "--token".into(),
            env.get("FACTORY_RUN_TOKEN").cloned().unwrap_or_default(),
            "--max-steps".into(),
            budget.default_steps.to_string(),
        ],
        agent_bin: state.config.agent_bin.clone(),
    };

    // The PM spawns this subagent into the ticket chat; clicking its
    // card shows the live run (steps/tokens/latest actions).
    post_chat_turn(
        state,
        &ticket.id,
        "PM",
        Some(role.clone()),
        Some(display_name.clone()),
        Some(run_id.clone()),
        ChatKind::Spawned,
        &format!(
            "{display_name} ({}) joined the ticket — spawned by the PM.",
            role.label()
        ),
    );

    let child = match podman::spawn_agent(&state.config.container_mode, &spec).await {
        Ok(c) => c,
        Err(e) => {
            // Graceful failure with a clear error recorded on the run/ticket.
            run.status = RunStatus::Blocked;
            run.updated_at = Utc::now();
            let _ = state.store.put_run(&run);
            log_event(state, &ticket.id, &run_id, RunEventKind::Error, &format!("spawn failed: {e}"), true);
            post_chat_turn(
                state,
                &ticket.id,
                &display_name,
                Some(role.clone()),
                Some(display_name.clone()),
                Some(run_id.clone()),
                ChatKind::Finished,
                &format!("Blocked: agent spawn failed: {e}"),
            );
            return SubRunInfo {
                run,
                outcome: SubRunOutcome::Blocked { reason: format!("agent spawn failed: {e}") },
            };
        }
    };
    {
        // Keyed by ticket: concurrent one-shot runs (designer) must never
        // overwrite another run's child handle (shared-slot race orphaned
        // wait loops and left tickets stuck in DesignPending).
        let mut map = state.children.lock().await;
        map.insert(ticket.id.clone(), child);
    }

    let wall = Duration::from_secs(budget.default_wall_clock_secs.max(1));
    let wait_res = tokio::time::timeout(wall, async {
        loop {
            // cancellation check
            if state.cancelled.lock().await.contains(&ticket.id) {
                if let Some(mut c) = state.children.lock().await.remove(&ticket.id) {
                    let _ = c.kill().await;
                }
                return None;
            }
            let mut done = false;
            {
                let mut map = state.children.lock().await;
                if let Some(c) = map.get_mut(&ticket.id) {
                    match c.try_wait() {
                        Ok(Some(_status)) => done = true,
                        Ok(None) => {}
                        Err(_) => done = true,
                    }
                } else {
                    // Entry removed by the cancel endpoint (child killed there).
                    done = true;
                }
            }
            if done {
                return Some(());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;

    let was_timeout = wait_res.is_err();
    let was_cancelled_inner = matches!(wait_res, Ok(None));

    // Detach this run's child handle (reaped by try_wait above or killed below).
    {
        let mut map = state.children.lock().await;
        if let Some(mut c) = map.remove(&ticket.id) {
            match wait_res {
                Ok(Some(())) => {
                    let _ = c.wait().await;
                }
                Ok(None) => {
                    // cancelled: killed above
                }
                Err(_) => {
                    let _ = c.kill().await;
                }
            }
        }
    }

    // Outcome from store (agent posts block/handoff via kanban tools).
    let stored_run = state.store.get_run(&run_id).ok().flatten().unwrap_or_else(|| run.clone());
    let handoff = state.store.get_handoff(&run_id).ok().flatten();
    run = stored_run;

    let outcome = if was_cancelled_inner || state.cancelled.lock().await.contains(&ticket.id) {
        // clear cancellation for next pipeline
        state.cancelled.lock().await.remove(&ticket.id);
        SubRunOutcome::Cancelled
    } else if was_timeout {
        run.status = RunStatus::Blocked;
        run.updated_at = Utc::now();
        let _ = state.store.put_run(&run);
        log_event(
            state,
            &ticket.id,
            &run_id,
            RunEventKind::Blocked,
            &format!("wall-clock budget exhausted ({}s)", wall.as_secs()),
            true,
        );
        SubRunOutcome::TimedOut { what: "wall-clock".into() }
    } else if run.status == RunStatus::Blocked {
        let reason = state
            .store
            .events_for_run(&run_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.kind == RunEventKind::Blocked)
            .last()
            .map(|e| e.message)
            .unwrap_or_else(|| "blocked by agent".into());
        SubRunOutcome::Blocked { reason }
    } else if let Some(h) = &handoff {
        let passed = h.get("passed").and_then(|v| v.as_bool()).unwrap_or(true);
        let summary = h
            .get("summary")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        SubRunOutcome::Handoff { passed, summary }
    } else if run.role == AgentRole::Designer {
        // Designer has no run:handoff cap by design (it must not move
        // cards); its submission artifact is the versioned design.
        match state.store.latest_design(&ticket.id).ok().flatten() {
            Some(d) if d.version > design_before => SubRunOutcome::Handoff {
                passed: true,
                summary: format!("design v{} submitted: {}", d.version, d.summary),
            },
            _ => SubRunOutcome::Blocked {
                reason: "designer exited without submitting a design".into(),
            },
        }
    } else if run.role == AgentRole::DevOps {
        let now = project.as_ref().and_then(|p| {
            state
                .store
                .get_handoff(&format!("profile:{}", p.id))
                .ok()
                .flatten()
                .map(|v| v.to_string())
        });
        if now.is_some() && now != profile_before {
            SubRunOutcome::Handoff {
                passed: true,
                summary: "profile proposed for human confirmation".into(),
            }
        } else {
            SubRunOutcome::Blocked {
                reason: "devops exited without proposing a profile".into(),
            }
        }
    } else {
        // Child exited without handoff/block: treat tool-less exit as blocked.
        run.status = RunStatus::Blocked;
        run.updated_at = Utc::now();
        let _ = state.store.put_run(&run);
        SubRunOutcome::Blocked { reason: "agent exited without handoff".into() }
    };

    // Finalise run status.
    match &outcome {
        SubRunOutcome::Handoff { .. } => run.status = RunStatus::Succeeded,
        SubRunOutcome::Blocked { .. } | SubRunOutcome::TimedOut { .. } | SubRunOutcome::Cancelled => {
            run.status = RunStatus::Blocked
        }
    }
    run.updated_at = Utc::now();
    let _ = state.store.put_run(&run);
    // Finish report in the ticket chat, signed by the worker itself.
    let fin_text = match &outcome {
        SubRunOutcome::Handoff { summary, .. } => {
            if summary.trim().is_empty() {
                "Finished and handed off.".to_string()
            } else {
                format!("Finished: {summary}")
            }
        }
        SubRunOutcome::Blocked { reason } => format!("Blocked: {reason}"),
        SubRunOutcome::TimedOut { what } => format!("Stopped: {what} budget exhausted."),
        SubRunOutcome::Cancelled => "Stopped: cancelled by you.".to_string(),
    };
    post_chat_turn(
        state,
        &ticket.id,
        &display_name,
        Some(role.clone()),
        Some(display_name.clone()),
        Some(run_id.clone()),
        ChatKind::Finished,
        &fin_text,
    );
    SubRunInfo { run, outcome }
}

fn pick_agent(state: &AppState, ticket: &Ticket, role: AgentRole, exclude: Option<&str>) -> Option<String> {
    let agents = state.store.list_agents().unwrap_or_default();
    let stack = stack_of(state, ticket);
    let of_role: Vec<_> = agents.clone().into_iter().filter(|a| a.role == role).collect();
    if !of_role.is_empty() {
        if let Some(assign) = hr::best_fit(&of_role, ticket, &stack, exclude) {
            return Some(assign.agent_id);
        }
    }
    // Fallbacks: any dev for QA/designer separation is still a *separate run*;
    // never reuse the excluded agent id.
    let any: Vec<_> = agents
        .into_iter()
        .filter(|a| a.active && a.project_id == ticket.project_id)
        .filter(|a| exclude.map(|id| a.id != id).unwrap_or(true))
        .collect();
    any.first().map(|a| a.id.clone())
}

fn is_risky(state: &AppState, ticket: &Ticket) -> bool {
    if ticket.size == 13 {
        return true;
    }
    if let Ok(Some(p)) = state.store.get_project(&ticket.project_id) {
        let wt = gitdrv::worktree_path(std::path::Path::new(&p.path), &ticket.id);
        if wt.is_dir() && gitdrv::change_size(&wt) > 300 {
            return true;
        }
    }
    false
}

fn update_agent_score(state: &AppState, agent_id: &str, qa_passed: bool, tokens: u64, loop_incident: bool) {
    if let Ok(Some(mut agent)) = state.store.get_agent(agent_id) {
        agent.score = hr::update_scorecard(&agent.score, qa_passed, tokens, loop_incident);
        let _ = state.store.put_agent(&agent);
    }
}

fn set_blocked(state: &AppState, ticket: &mut Ticket, run_id: &str, reason: &str) {
    ticket.stage = Stage::Blocked;
    ticket.updated_at = Utc::now();
    let _ = state.store.put_ticket(ticket);
    let mut msg = format!("Blocked: {reason}");
    if let Ok(Some(p)) = state.store.get_project(&ticket.project_id) {
        let wt = gitdrv::worktree_path(std::path::Path::new(&p.path), &ticket.id);
        if wt.is_dir() {
            msg.push_str(&format!(
                "\nPreserved worktree: {}\nBranch: {}\nDiff:\n{}",
                wt.display(),
                gitdrv::branch_for_ticket(&ticket.id),
                gitdrv::diff_stat(&wt)
            ));
        }
    }
    log_event(state, &ticket.id, run_id, RunEventKind::Blocked, &msg, true);
}

pub(crate) fn merge_and_finish(state: &AppState, ticket: &Ticket, run_id: &str) {
    if let Ok(Some(p)) = state.store.get_project(&ticket.project_id) {
        let target = p.profile.deploy.integration_branch.clone();
        match gitdrv::merge_branch(std::path::Path::new(&p.path), &ticket.id, Some(&target)) {
            Ok(_) => log_event(
                state,
                &ticket.id,
                run_id,
                RunEventKind::StageChanged,
                &format!("merged to {}", if target.is_empty() { "mirror main" } else { &target }),
                true,
            ),
            Err(e) => log_event(state, &ticket.id, run_id, RunEventKind::Error, &format!("merge failed: {e}"), true),
        }
    }
}

async fn run_pipeline(state: &AppState, ticket_id: &str) {
    let mut ticket = match state.store.get_ticket(ticket_id).ok().flatten() {
        Some(t) => t,
        None => return,
    };
    let mut fix_rounds: usize = 0;
    let mut retried_fresh = false;
    let mut last_dev_id: Option<String> = None;
    let mut qa_note = String::new();

    loop {
        // Refresh from store (human may have paused/cancelled/edited).
        ticket = state.store.get_ticket(ticket_id).ok().flatten().unwrap_or(ticket.clone());

        if state.cancelled.lock().await.contains(ticket_id) {
            state.cancelled.lock().await.remove(ticket_id);
            set_blocked(state, &mut ticket, "", "cancelled by human");
            return;
        }

        match ticket.stage {
            Stage::Ready => {
                let _ = advance(state, &mut ticket, StageEvent::DevStart, fix_rounds);
            }
            Stage::Dev | Stage::FixLoop => {
                let is_fix = ticket.stage == Stage::FixLoop;
                let dev_id = pick_agent(state, &ticket, AgentRole::Dev, None)
                    .unwrap_or_else(|| "dev-pool".to_string());
                let info = run_subrun(state, &ticket, AgentRole::Dev, &dev_id, &qa_note).await;
                qa_note.clear();
                match info.outcome {
                    SubRunOutcome::Handoff { summary, .. } => {
                        last_dev_id = Some(dev_id.clone());
                        log_event(state, &ticket.id, &info.run.id, RunEventKind::StageChanged, &format!("Dev handed off: {summary}"), true);
                        let ev = if is_fix { StageEvent::FixComplete } else { StageEvent::DevComplete };
                        if advance(state, &mut ticket, ev, fix_rounds).is_err() {
                            set_blocked(state, &mut ticket, &info.run.id, "stage advance failed after Dev handoff");
                            return;
                        }
                    }
                    SubRunOutcome::Blocked { reason } | SubRunOutcome::TimedOut { what: reason } => {
                        let loopish = reason.contains("loop") || reason.contains("budget") || reason.contains("no progress");
                        update_agent_score(state, &dev_id, false, 0, loopish);
                        if loopish && !retried_fresh {
                            retried_fresh = true;
                            log_event(state, &ticket.id, &info.run.id, RunEventKind::Resumed, "one fresh retry with a different dev", true);
                            // Requeue as Ready; next loop picks a different dev via exclude below.
                            ticket.stage = Stage::Ready;
                            let _ = state.store.put_ticket(&ticket);
                            // Force different dev next round by excluding last:
                            let alt = pick_agent(state, &ticket, AgentRole::Dev, Some(&dev_id));
                            if let Some(alt_id) = alt {
                                let info2 = run_subrun(state, &ticket, AgentRole::Dev, &alt_id, "").await;
                                match info2.outcome {
                                    SubRunOutcome::Handoff { summary, .. } => {
                                        last_dev_id = Some(alt_id);
                                        log_event(state, &ticket.id, &info2.run.id, RunEventKind::StageChanged, &format!("Dev (retry) handed off: {summary}"), true);
                                        ticket.stage = Stage::Dev;
                                        let _ = advance(state, &mut ticket, StageEvent::DevComplete, fix_rounds);
                                        continue;
                                    }
                                    SubRunOutcome::Blocked { reason: r2 } => {
                                        set_blocked(state, &mut ticket, &info2.run.id, &r2);
                                        return;
                                    }
                                    SubRunOutcome::TimedOut { what } => {
                                        set_blocked(state, &mut ticket, &info2.run.id, &format!("{what} cap"));
                                        return;
                                    }
                                    SubRunOutcome::Cancelled => {
                                        set_blocked(state, &mut ticket, &info2.run.id, "cancelled by human");
                                        return;
                                    }
                                }
                            }
                            set_blocked(state, &mut ticket, &info.run.id, &reason);
                            return;
                        }
                        set_blocked(state, &mut ticket, &info.run.id, &reason);
                        return;
                    }
                    SubRunOutcome::Cancelled => {
                        set_blocked(state, &mut ticket, &info.run.id, "cancelled by human");
                        return;
                    }
                }
                continue;
            }
            Stage::Qa => {
                let qa_id = pick_agent(state, &ticket, AgentRole::Qa, last_dev_id.as_deref())
                    .unwrap_or_else(|| "qa-pool".to_string());
                let info = run_subrun(state, &ticket, AgentRole::Qa, &qa_id, "").await;
                match info.outcome {
                    SubRunOutcome::Handoff { passed, summary } => {
                        let dev_tokens = state
                            .store
                            .runs_for_ticket(&ticket.id)
                            .unwrap_or_default()
                            .iter()
                            .filter(|r| r.role == AgentRole::Dev)
                            .map(|r| r.input_tokens + r.output_tokens)
                            .sum();
                        if let Some(dev) = &last_dev_id {
                            update_agent_score(state, dev, passed, dev_tokens, false);
                        }
                        if passed {
                            if is_risky(state, &ticket) {
                                let _ = advance(state, &mut ticket, StageEvent::RequestHumanReview, fix_rounds);
                                log_event(state, &ticket.id, &info.run.id, RunEventKind::StageChanged, "QA passed but large/high-risk diff -> Human review (exception)", true);
                                return;
                            }
                            let _ = advance(state, &mut ticket, StageEvent::QaPass, fix_rounds);
                            merge_and_finish(state, &ticket, &info.run.id);
                            log_event(state, &ticket.id, &info.run.id, RunEventKind::StageChanged, "Done (QA pass, low risk)", true);
                            return;
                        } else {
                            qa_note = summary;
                            fix_rounds += 1;
                            // Machine decides FixLoop vs Blocked from its own counter;
                            // seed it with the rounds already consumed.
                            let stage = advance(state, &mut ticket, StageEvent::QaFail, fix_rounds - 1);
                            match stage {
                                Ok(Stage::FixLoop) => {
                                    log_event(state, &ticket.id, &info.run.id, RunEventKind::StageChanged, &format!("QA failed -> fix round {fix_rounds}"), true);
                                    continue;
                                }
                                _ => {
                                    set_blocked(state, &mut ticket, &info.run.id, "QA failed and fix rounds exhausted");
                                    return;
                                }
                            }
                        }
                    }
                    SubRunOutcome::Blocked { reason } => {
                        set_blocked(state, &mut ticket, &info.run.id, &format!("QA blocked: {reason}"));
                        return;
                    }
                    SubRunOutcome::TimedOut { what } => {
                        set_blocked(state, &mut ticket, &info.run.id, &format!("QA {what} cap"));
                        return;
                    }
                    SubRunOutcome::Cancelled => {
                        set_blocked(state, &mut ticket, &info.run.id, "cancelled by human");
                        return;
                    }
                }
            }
            _ => {
                // Not a runnable stage (human gates handled elsewhere).
                return;
            }
        }
    }
}

// ─────────────────────── one-shot Designer / DevOps runs ───────────────────────

/// Run a single Designer sub-run for a ticket in DesignPending.
/// Triggered by the human from the ticket page (design gate, spec §4).
pub async fn run_designer_once(state: AppState, ticket_id: String) {
    // One designer sub-run per ticket at a time: a double-click would
    // replace the children-map entry mid-flight and orphan the first
    // run's wait loop (same ticket could then poll the new child).
    if state.children.lock().await.contains_key(&ticket_id) {
        return;
    }
    let ticket = match state.store.get_ticket(&ticket_id).ok().flatten() {
        Some(t) => t,
        None => return,
    };
    let designer_id = pick_agent(&state, &ticket, AgentRole::Designer, None)
        .unwrap_or_else(|| "designer-pool".to_string());
    let info = run_subrun(&state, &ticket, AgentRole::Designer, &designer_id, "").await;
    match info.outcome {
        SubRunOutcome::Handoff { .. } => {
            let mut t = state.store.get_ticket(&ticket_id).ok().flatten().unwrap_or(ticket);
            let _ = advance(&state, &mut t, StageEvent::DesignComplete, 0);
        }
        SubRunOutcome::Blocked { reason } => {
            log_event(&state, &ticket_id, &info.run.id, RunEventKind::Blocked, &format!("Designer blocked: {reason}"), true);
        }
        _ => {}
    }
}

/// DevOps onboarding: inspect repo, propose initial profile (human confirms).
pub async fn run_devops_once(state: AppState, ticket_id: String) {
    let ticket = match state.store.get_ticket(&ticket_id).ok().flatten() {
        Some(t) => t,
        None => return,
    };
    let devops_id = pick_agent(&state, &ticket, AgentRole::DevOps, None)
        .unwrap_or_else(|| "devops-pool".to_string());
    let _info = run_subrun(&state, &ticket, AgentRole::DevOps, &devops_id, "").await;
}

#[allow(dead_code)]
fn _priority_rank(p: &Priority) -> u8 {
    p.value()
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_domain::{BudgetConfig, Profile, Project};

    fn test_state(dir: &std::path::Path) -> AppState {
        let config = crate::state::Config {
            bind: "127.0.0.1:4319".parse().unwrap(),
            db_path: dir.join("factory.redb"),
            keys_path: dir.join("router-keys.json"),
            container_mode: crate::podman::ContainerMode::Local,
            agent_bin: std::path::PathBuf::new(),
            access_token: None,
            concurrency: 1,
        };
        crate::bootstrap(config).expect("bootstrap")
    }

    #[test]
    fn profile_budget_is_a_floor_not_a_ceiling() {
        let dir = std::env::temp_dir().join(format!("factory-test-budget-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = test_state(&dir);

        // Project pinned to the M tier by its profile (self-host case).
        let profile = Profile {
            image: "localhost/agent-factory-rust:v1".into(),
            test_command: "cargo test".into(),
            lint_command: String::new(),
            budgets: BudgetConfig::for_size(5),
            model_policy: factory_domain::ModelPolicy::default(),
            estimation_type: factory_domain::EstimationType::TShirt,
            git_subdir: String::new(),
            deploy: factory_domain::DeployConfig::default(),
        };
        state
            .store
            .put_project(&Project {
                id: "p1".into(),
                name: "proj".into(),
                path: dir.to_string_lossy().into_owned(),
                profile,
            })
            .unwrap();

        // An L ticket re-triaged up must actually get the L budget.
        let mut ticket = Ticket::new("t1", "big", "p1", 13, Priority::Normal);
        let b = effective_budget(&state, &ticket);
        assert_eq!(b.default_steps, 160, "L tier steps must win over the M profile");
        assert_eq!(b.default_tokens, 20_000_000);
        assert_eq!(b.max_fix_rounds, 4);

        // An S ticket keeps at least the profile floor.
        ticket.size = 2;
        let b = effective_budget(&state, &ticket);
        assert_eq!(b.default_steps, 80, "profile floor applies to smaller tiers");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
