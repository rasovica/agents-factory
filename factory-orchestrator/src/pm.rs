//! PM agent — host-side orchestrator service (spec §4).
//!
//! No container, no filesystem: it grills the human in the ticket page with
//! frontier questions and recommended answers, one round at a time,
//! updating the draft live. It may hand off only when its checklist is met —
//! or when the PM itself approves a skip: the human makes their case in
//! chat and the PM decides whether the ticket may be created with missing
//! detail (waived checklist items are recorded on the ticket). The human
//! can never bypass the PM.
//!
//! The human never fills in size/priority/constraints/criteria forms:
//! the PM holds the project context (its tickets and priorities) and
//! estimates size and priority itself, then proposes constraints and
//! testable criteria for confirmation. The human may re-triage size or
//! priority on the ticket page afterwards.
//! It classifies design need *with human confirmation*:
//!   UI/visual           -> full Designer
//!   complex backend     -> lightweight technical-spec Designer
//!   simple backend/bug  -> Designer skipped

use serde::{Deserialize, Serialize};

use factory_domain::{AgentRole, DeployConfig, DesignKind, Priority, Stage, Ticket};

/// The PM's own triage call for a new ticket: the human never estimates
/// size/priority on a form — the PM reads the title/description (plus an
/// optional hint) against the project's existing tickets and puts a
/// number on it. The human can re-triage on the ticket page afterwards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Estimate {
    pub size: u32,
    pub priority: Priority,
    /// One-sentence justification, shown to the human in the PM chat.
    pub why: String,
}

/// Estimate size + priority for a fresh ticket from its text, an
/// optional human hint ("customer is waiting"), and the project's
/// current tickets (the PM holds that context so the human doesn't
/// have to). Deterministic heuristics — no model call, no surprise.
pub fn estimate(ticket: &Ticket, project_tickets: &[Ticket], hint: &str) -> Estimate {
    let hay = format!("{} {}", ticket.title, ticket.description).to_ascii_lowercase();
    let hint_l = hint.to_ascii_lowercase();
    let combined = format!("{hay} {hint_l}");

    // ── size ──
    let large_words = [
        "redesign", "migrat", "rewrite", "platform", "end-to-end", "end to end",
        "all pages", "whole app", "from scratch", "overhaul",
    ];
    let small_words = [
        "typo", "label", "rename", "one line", "one-line", "css", "icon",
        "spelling", "cosmetic", "colour", "color change",
    ];
    let desc_len = ticket.description.chars().count();
    let n_criteria = ticket.acceptance_criteria.len();
    let (size, size_why) = if large_words.iter().any(|w| hay.contains(w)) {
        (13, "the wording sounds like multi-area work")
    } else if small_words.iter().any(|w| hay.contains(w)) && n_criteria < 4 {
        (2, "it reads like a small, contained change")
    } else if desc_len > 600 || n_criteria >= 5 {
        (13, "the brief is detailed enough that this is probably several steps")
    } else if desc_len > 80 || n_criteria >= 2 {
        (5, "it looks like a normal, contained change")
    } else {
        (5, "nothing suggests it's tiny or huge yet — 5 is the safe middle")
    };

    // ── priority ──
    let urgent_words = [
        "urgent", "outage", "data loss", "data-loss", "security breach",
        "cannot log in", "can't log in", "blocker", "production is down",
    ];
    let high_words = [
        "broken", "failing", "customer is waiting", "customer waiting",
        "asap", "as soon as possible", "important",
    ];
    let open: Vec<&Ticket> = project_tickets
        .iter()
        .filter(|t| t.id != ticket.id && t.stage != Stage::Done)
        .collect();
    let open_urgent = open.iter().filter(|t| t.priority == Priority::Urgent).count();
    let (priority, prio_why) = if urgent_words.iter().any(|w| combined.contains(w)) {
        (Priority::Urgent, "the wording says something is on fire")
    } else if high_words.iter().any(|w| combined.contains(w)) {
        (Priority::High, "it sounds user-visible or time-sensitive")
    } else if open_urgent > 0 {
        (
            Priority::Normal,
            "this project already has urgent work queued ahead of it",
        )
    } else {
        (Priority::Normal, "nothing suggests it should jump the queue")
    };

    let why = format!("I'll call it size {size}, priority {priority:?}: {size_why}, and {prio_why}.");
    Estimate { size, priority, why }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    pub text: String,
    /// Suggested answer pre-filled in the form; human can edit or accept.
    pub recommended: String,
    pub field: String,
}

/// Classify design need from ticket text (human confirms via the question).
pub fn classify_design(text: &str) -> DesignKind {
    let t = text.to_ascii_lowercase();
    let ui_words = [
        "ui", "ux", "screen", "page", "button", "form", "visual", "mock", "layout",
        "component", "frontend", "front-end", "dashboard", "view", "interface",
    ];
    let backend_words = [
        "api", "endpoint", "schema", "database", "db", "auth", "migration",
        "webhook", "queue", "service", "backend",
    ];
    let has_ui = ui_words.iter().any(|w| t.contains(w));
    let has_backend = backend_words.iter().any(|w| t.contains(w));
    if has_ui {
        DesignKind::Full
    } else if has_backend {
        DesignKind::Lightweight
    } else {
        DesignKind::Skipped
    }
}

fn is_testable(criterion: &str) -> bool {
    criterion.trim().len() >= 8
}

/// Recompute the PM checklist on the ticket in place.
/// Checklist (spec §4): criteria testable, project/size/constraints set.
pub fn refresh_checklist(ticket: &mut Ticket) {
    let criteria_ok = !ticket.acceptance_criteria.is_empty()
        && ticket.acceptance_criteria.iter().all(|c| is_testable(c));
    ticket.pm_checklist_met = criteria_ok
        && !ticket.project_id.trim().is_empty()
        && !ticket.constraints.trim().is_empty();
}

/// Frontier questions for the current draft (one round at a time is a UI
/// concern; the API returns the full frontier and the page asks in order).
pub fn frontier_questions(ticket: &Ticket) -> Vec<Question> {
    let mut qs = Vec::new();
    if ticket.description.trim().is_empty() {
        qs.push(Question {
            id: "q-description".into(),
            text: format!("What should change for “{}”? Describe the problem and the wanted outcome.", ticket.title),
            recommended: format!("As a user of this project, I want {} so that the current pain is removed.", ticket.title.to_ascii_lowercase()),
            field: "description".into(),
        });
    }
    if ticket.acceptance_criteria.is_empty()
        || !ticket.acceptance_criteria.iter().all(|c| is_testable(c))
    {
        qs.push(Question {
            id: "q-criteria".into(),
            text: "How will we know this ticket is done? One testable criterion per line.".into(),
            recommended: format!(
                "Running the project's test command passes with the new behaviour for: {}\n{} is visible/working in the relevant flow",
                ticket.title.to_ascii_lowercase(),
                ticket.title
            ),
            field: "acceptance_criteria".into(),
        });
    }
    if ticket.constraints.trim().is_empty() {
        qs.push(Question {
            id: "q-constraints".into(),
            text: "What must not change (constraints)?".into(),
            recommended: "No breaking changes to existing APIs or data; keep the diff scoped to this ticket.".into(),
            field: "constraints".into(),
        });
    }
    if ticket.non_goals.trim().is_empty() {
        qs.push(Question {
            id: "q-nongoals".into(),
            text: "What is explicitly out of scope?".into(),
            recommended: "No unrelated refactors, no new dependencies without approval.".into(),
            field: "non_goals".into(),
        });
    }
    if ticket.design_need.is_none() {
        let hay = format!("{} {} {}", ticket.title, ticket.description, ticket.constraints);
        let kind = classify_design(&hay);
        let (label, why) = match kind {
            DesignKind::Full => ("full", "this looks like UI/visual work"),
            DesignKind::Lightweight => ("lightweight", "this looks like complex backend (new API/data)"),
            DesignKind::Skipped => ("skipped", "this looks like simple backend"),
        };
        qs.push(Question {
            id: "q-design".into(),
            text: format!("Design needed? My recommendation: **{label}** because {why}. Confirm or change (full / lightweight / skipped)."),
            recommended: label.into(),
            field: "design_need".into(),
        });
    }
    qs
}

/// Apply a human answer to the draft ticket and refresh the checklist.
pub fn apply_answer(ticket: &mut Ticket, question_id: &str, answer: &str) -> Result<(), String> {
    let a = answer.trim();
    match question_id {
        "q-description" => ticket.description = a.to_string(),
        "q-criteria" => {
            ticket.acceptance_criteria = a
                .lines()
                .map(|l| l.trim().trim_start_matches(['-', '•', '*']).trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
        }
        "q-constraints" => ticket.constraints = a.to_string(),
        "q-nongoals" => ticket.non_goals = a.to_string(),
        "q-design" => {
            let low = a.to_ascii_lowercase();
            ticket.design_need = Some(if low.contains("full") {
                DesignKind::Full
            } else if low.contains("light") {
                DesignKind::Lightweight
            } else {
                DesignKind::Skipped
            });
        }
        other => return Err(format!("unknown question id: {other}")),
    }
    refresh_checklist(ticket);
    Ok(())
}

/// Outcome of the PM deciding a skip request (see `evaluate_skip`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkipDecision {
    pub approved: bool,
    /// Checklist items the PM waived (empty when denied).
    pub waived: Vec<String>,
    /// PM bubble text explaining the decision to the human.
    pub message: String,
}

impl SkipDecision {
    /// Text recorded on the ticket when the PM approves a skip: the
    /// decision, the waived items and the human's case, in one line.
    pub fn recorded(&self, justification: &str) -> String {
        format!(
            "PM-approved skip — waived: {}; case: {}",
            self.waived.join(", "),
            justification.trim()
        )
    }
}

/// The PM — not the human — decides whether a ticket may be created
/// before its checklist is met. The human makes their case in chat; the
/// PM approves only when the ticket still describes something concrete
/// (a description exists) and the case is substantive. Approval waives
/// the still-missing checklist items by name; denial tells the human
/// exactly what is missing and the grill continues.
pub fn evaluate_skip(ticket: &Ticket, justification: &str) -> SkipDecision {
    let case = justification.trim();
    if ticket.description.trim().is_empty() {
        return SkipDecision {
            approved: false,
            waived: vec![],
            message: "I can't create a ticket about nothing — first tell me what should change.".into(),
        };
    }
    if case.chars().count() < 30 {
        return SkipDecision {
            approved: false,
            waived: vec![],
            message: "That's not much of a case. Tell me why creating it now is safe — e.g. a trivial change, or criteria you'll write before Dev starts.".into(),
        };
    }
    let mut waived: Vec<String> = Vec::new();
    if ticket.acceptance_criteria.is_empty()
        || !ticket.acceptance_criteria.iter().all(|c| is_testable(c))
    {
        waived.push("testable acceptance criteria".into());
    }
    if ticket.constraints.trim().is_empty() {
        waived.push("constraints".into());
    }
    let waived_text = if waived.is_empty() {
        "nothing — your checklist is already met".to_string()
    } else {
        waived.join(", ")
    };
    SkipDecision {
        approved: true,
        message: format!("Approved. I'll create it now with {waived_text} waived — recorded on the ticket."),
        waived,
    }
}

/// One LLM-generated PM reply (the converse step): the chat text the
/// human sees plus optional structured draft updates distilled from
/// the conversation. The orchestrator applies updates through the same
/// deterministic `apply_answer`/`evaluate_skip` paths as the form flow —
/// checklist and finalize semantics never depend on model output shape
/// beyond these named fields.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct PmReply {
    /// Chat bubble text for the human (question, confirmation, …).
    pub text: Option<String>,
    /// Testable acceptance criteria, one per line (→ q-criteria).
    /// Models often emit a JSON array here despite the string example
    /// in the prompt — accept both shapes.
    #[serde(default, deserialize_with = "de_string_or_lines")]
    pub criteria: Option<String>,
    /// Constraints (→ q-constraints).
    #[serde(default, deserialize_with = "de_string_or_lines")]
    pub constraints: Option<String>,
    /// Explicit non-goals (→ q-nongoals).
    #[serde(default, deserialize_with = "de_string_or_lines")]
    pub non_goals: Option<String>,
    /// Design need: full / lightweight / skipped (→ q-design).
    pub design_need: Option<String>,
    /// The human's case for creating the ticket with missing detail;
    /// the PM decides via `evaluate_skip` (→ q-skip).
    pub skip_case: Option<String>,
    /// Improve one agent (human: "make Dex better at X"): the PM
    /// names the agent and the instruction; the orchestrator revises
    /// that agent's own prompt/skills host-side. Not a ticket field.
    #[serde(default)]
    pub improve: Option<PmImprove>,
    /// Human wants this draft abandoned ("discard it", "forget it"):
    /// the orchestrator drops the draft conversationally.
    #[serde(default)]
    pub discard: bool,
    /// Stage a preview release (human asked to ship / "make a preview").
    /// The PM names the release from the tickets it contains; the
    /// optional string is only the PM's own short title offer, and
    /// empty/absent means "name it for me". The orchestrator merges
    /// the integration branch onto the preview branch, builds it and
    /// keeps artifacts.
    #[serde(default, deserialize_with = "de_opt_string")]
    pub stage_release: Option<String>,
    /// Promote the newest preview release to production. Only ever set
    /// when the human explicitly approved that promotion in this turn.
    #[serde(default)]
    pub promote_release: bool,
}

/// Accept a string, null, or a JSON array/object scalar field without
/// failing the whole reply (free models are creative).
fn de_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = Option<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a string or null")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
            Ok(if v { Some(String::new()) } else { None })
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            d: D2,
        ) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(V)
        }
    }
    deserializer.deserialize_any(V)
}

/// "Improve this agent" request carried by a PM reply.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct PmImprove {
    /// Exact agent name (as listed in the team context).
    pub agent: Option<String>,
    /// What to change, in the human's words.
    pub instruction: Option<String>,
}

/// Accept either a single string or an array of strings (joined by
/// newlines) for a PmReply text field — free models vary which shape
/// they emit, and one mismatched field must not fail the whole reply.
#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrLines {
    One(String),
    Many(Vec<String>),
}

fn de_string_or_lines<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<StringOrLines>::deserialize(deserializer)?.map(|v| match v {
        StringOrLines::One(s) => s,
        StringOrLines::Many(v) => v.join("\n"),
    }))
}

/// System prompt for the host-side PM converse call. Carries the
/// project context the PM owns (its tickets) so the human never has
/// to supply estimation context themselves. The PM's ticket memory
/// is bounded: totals always count everything, in-flight tickets are
/// listed in full (capped), and finished tickets are listed newest
/// first (capped) — older finished work drops out of the detailed
/// list as newer work lands, so history can grow without the prompt
/// growing with it.
pub fn converse_system_prompt(
    project_name: &str,
    ref_prefix: &str,
    context_tickets: &[Ticket],
    team: &[(String, AgentRole)],
    deploy: &DeployConfig,
    unreleased: &[String],
) -> String {
    const IN_FLIGHT_CAP: usize = 25;
    const FINISHED_CAP: usize = 30;
    let newest_first = |a: &&Ticket, b: &&Ticket| {
        b.updated_at.cmp(&a.updated_at).then(b.number.cmp(&a.number))
    };
    let mut in_flight: Vec<&Ticket> = context_tickets
        .iter()
        .filter(|t| t.stage != Stage::Done)
        .collect();
    let mut finished: Vec<&Ticket> = context_tickets
        .iter()
        .filter(|t| t.stage == Stage::Done)
        .collect();
    in_flight.sort_by(newest_first);
    finished.sort_by(newest_first);
    let short_title = |t: &Ticket| -> String {
        let mut s: String = t.title.chars().take(80).collect();
        if t.title.chars().count() > 80 {
            s.push('…');
        }
        s
    };
    let with_ref = |t: &Ticket| -> String {
        let reference = t.ticket_ref(ref_prefix);
        if reference.is_empty() {
            short_title(t)
        } else {
            format!("{reference} {}", short_title(t))
        }
    };
    let mut ctx = String::new();
    if context_tickets.is_empty() {
        ctx.push_str("Project tickets: (none yet)\n");
    } else {
        ctx.push_str(&format!(
            "Project tickets: {} total ({} finished, {} still open).\n",
            context_tickets.len(),
            finished.len(),
            in_flight.len()
        ));
        if in_flight.is_empty() {
            ctx.push_str("In flight: (nothing — every ticket is finished)\n");
        } else {
            ctx.push_str("In flight:\n");
            for t in in_flight.iter().take(IN_FLIGHT_CAP) {
                ctx.push_str(&format!(
                    "- {} [{:?}] (size {}, priority {:?})\n",
                    with_ref(t),
                    t.stage,
                    t.size,
                    t.priority
                ));
            }
            if in_flight.len() > IN_FLIGHT_CAP {
                ctx.push_str(&format!(
                    "- …and {} more in flight\n",
                    in_flight.len() - IN_FLIGHT_CAP
                ));
            }
        }
        if !finished.is_empty() {
            ctx.push_str("Recently finished (newest first):\n");
            for t in finished.iter().take(FINISHED_CAP) {
                ctx.push_str(&format!(
                    "- {} (finished {})\n",
                    with_ref(t),
                    t.updated_at.format("%Y-%m-%d")
                ));
            }
            if finished.len() > FINISHED_CAP {
                ctx.push_str(&format!(
                    "- …and {} older finished tickets (not listed; the totals above still count them)\n",
                    finished.len() - FINISHED_CAP
                ));
            }
        }
    }
    let mut team_ctx = String::from("Project team (agents you can improve on request):\n");
    if team.is_empty() {
        team_ctx.push_str("- (no agents yet — the team is created with the project)\n");
    } else {
        for (name, role) in team.iter().take(20) {
            team_ctx.push_str(&format!("- {} ({})\n", name, role.label()));
        }
    }
    // How this project ships. The PM owns the release cadence: work
    // lands on the integration branch, the PM stages a preview (with
    // real artifacts to look at), and only a human promotes it.
    let integration = if deploy.integration_branch.trim().is_empty() {
        "the repo's current branch"
    } else {
        deploy.integration_branch.trim()
    };
    let preview_branch = if deploy.preview_branch.trim().is_empty() {
        "preview"
    } else {
        deploy.preview_branch.trim()
    };
    let prod_branch = if deploy.prod_branch.trim().is_empty() {
        "main"
    } else {
        deploy.prod_branch.trim()
    };
    let artifacts = if deploy.artifact_glob.trim().is_empty() && deploy.preview_url.trim().is_empty() {
        "no artifacts configured yet — ask what a reviewer should open or install"
    } else if deploy.artifact_glob.trim().is_empty() {
        "the preview URL on the project"
    } else {
        deploy.artifact_glob.trim()
    };
    let mut ship_ctx = String::from("How this project ships:\n");
    ship_ctx.push_str(&format!(
        "- Finished tickets merge to the integration branch `{integration}`.\n\
- You stage releases: `{integration}` → `{preview_branch}`, which builds and keeps artifacts ({artifacts}). Reviewers open or install that preview.\n\
- `{prod_branch}` is production. Promoting a release is the human's decision on the Deployments tab — you never claim something is live, and you never promote on your own initiative.\n"
    ));
    if unreleased.is_empty() {
        ship_ctx.push_str("- Nothing finished is waiting for a release right now.\n");
    } else {
        ship_ctx.push_str(&format!(
            "- Finished but not yet released: {}\n",
            unreleased.iter().take(20).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    format!(
        "You are the PM of the software factory project \"{project_name}\". You talk with the human \
in chat to turn a rough idea into a testable ticket. Talk like a person, not a form: respond to \
what the human actually said. If they greet you or make small talk, greet back warmly and ask what \
they're working on — don't jump into estimation or checklist talk before they've described any \
work. Never narrate size, priority, or checklist state in your reply text; the UI shows that and \
estimation is internal (never ask the human to pick size/priority). When the human describes work: \
acknowledge briefly, then ask ONE focused question at a time about what's still missing (testable \
acceptance criteria and constraints are the minimum). Distil their answers into the structured \
fields below (criteria one per line, plain and testable). If the human argues the ticket is \
detailed enough already or asks to create it anyway, put their case in skip_case. If the human \
wants to abandon this draft (\"discard\", \"forget it\", \"never mind\"), set discard to true and \
say a brief natural goodbye to the draft. If this conversation has not started a grill yet (the draft has captured nothing) and the human's message does not describe work — a greeting, small talk, a question about this project's state or history such as what to work on next, or a meta instruction like \"check again\" — answer it helpfully from the ticket lists below and set discard to true, so no draft is kept for messages that are not work. Never set discard to drop a grill already under way unless the human asks to abandon it. When the human asks what to work on next, what was done, or how fast work moves: answer from the ticket lists — a brief read of what is finished (themes, and pace from the finished dates) and what is still open — then recommend ONE concrete next piece of work grounded in those lists and offer to grill it now. Answer the question asked; a summary alone is not an answer, and do not open with a greeting when the human asked something direct. If the checklist is already met, briefly confirm in one \
short sentence what you captured and ask nothing more — never tell the human to create anything or \
click anything; the Accept/Back controls are right there in the UI. You also own this team's prompts and skills: when the human asks you to improve, teach, fix, or retune an agent (by the exact name from the team list), set \"improve\" with that agent's name and the instruction in their words, and confirm briefly in text — the factory applies the revision (prompt and skill changes), so never just talk about it. When a team is created its agents are loaded with stack-aware default skills (grilling for your own discipline; Rust for Dev on Rust projects, TypeScript for Dev on Node projects; verification + security review for QA; design-craft for Designer; containers for DevOps; prompt stewardship for HR; deployments for shipping) — keep those current in your head when advising. You also own shipping: when the human says the work is done or asks for a preview, set \"stage_release\" and the factory stages it (integration branch → preview, built with real artifacts: an APK/IPA for a mobile app, a preview site for a web app) — say plainly what a reviewer will open or install. You name the release yourself from the tickets and commits it contains, in words a user would recognise; the human never types a release title. Only set \"promote_release\" when the human explicitly approves that preview going live, and never call anything live on your own. The ticket lists below are your memory of this project — totals, what is in flight, and the most recently finished (older finished tickets drop out of the list as newer ones land, while the totals still count them). When the human asks what to work on next, what was done, or how fast work moves, answer from those lists instead of asking as if the project were empty.\n\
{ctx}{team_ctx}{ship_ctx}\n\
Reply with ONLY a JSON object, no prose outside it:\n\
{{\"text\": \"<what the human sees>\", \"criteria\": \"<optional, one per line>\", \
\"constraints\": \"<optional>\", \"non_goals\": \"<optional>\", \
\"design_need\": \"<optional: full|lightweight|skipped>\", \"skip_case\": \"<optional>\", \"discard\": \"<optional: true if the human wants this draft dropped>\", \"stage_release\": \"<optional: true when the human asks to ship/preview; you write the release title>\", \"promote_release\": \"<optional: true only when the human approved going live>\", \"improve\": {{\"agent\": \"<optional: exact agent name>\", \"instruction\": \"<optional: what to change>\"}}}}\n\
Omit fields you are not setting this turn. Keep \"text\" short and natural."
    )
}

/// Compact state summary of the draft ticket for the PM prompt: what
/// the checklist still needs and what is already captured.
pub fn draft_state_summary(ticket: &Ticket) -> String {
    let mut s = format!(
        "Draft ticket state — title: \"{}\". Size {}, priority {:?}. Checklist met: {}.",
        ticket.title, ticket.size, ticket.priority, ticket.can_handoff()
    );
    if ticket.acceptance_criteria.is_empty() {
        s.push_str(" No acceptance criteria captured yet.");
    } else {
        s.push_str(" Criteria so far:");
        for c in &ticket.acceptance_criteria {
            s.push_str(&format!("\n- {c}"));
        }
    }
    if ticket.constraints.trim().is_empty() {
        s.push_str(" Constraints: none captured yet.");
    } else {
        s.push_str(&format!(" Constraints: {}", ticket.constraints));
    }
    s
}

/// Whether a grill draft has captured anything beyond the seed
/// description. Sidebar "Grills in progress" lists only drafts with
/// progress: a draft seeded from a non-work opening message (a
/// greeting, "check again", a project-state question) has none and
/// stays hidden until its grill actually captures criteria,
/// constraints, non-goals, a design call, or a skip — deterministic,
/// unlike relying on the model to set `discard`.
pub fn grill_has_progress(ticket: &Ticket) -> bool {
    !ticket.acceptance_criteria.is_empty()
        || !ticket.constraints.trim().is_empty()
        || !ticket.non_goals.trim().is_empty()
        || ticket.design_need.is_some()
        || ticket.override_skip.is_some()
}

/// System prompt for the PM call that names a release. The human never
/// types a release title: the PM reads the tickets and commits the
/// release contains and writes the line a reviewer sees.
pub fn release_naming_prompt(
    project_name: &str,
    tickets: &[(String, String)],
    commits: &[(String, String)],
    preview_branch: &str,
) -> String {
    let mut listing = String::new();
    if tickets.is_empty() {
        listing.push_str("Finished tickets in this release: (none tracked)\n");
    } else {
        listing.push_str("Finished tickets in this release:\n");
        for (reference, title) in tickets.iter().take(30) {
            listing.push_str(&format!("- {reference}: {title}\n"));
        }
    }
    if !commits.is_empty() {
        listing.push_str("\nCommits the release brings:\n");
        for (sha, subject) in commits.iter().take(30) {
            listing.push_str(&format!("- {sha} {subject}\n"));
        }
    }
    format!(
        "You are the PM of the software factory project \"{project_name}\", writing the title for a \
release that is about to be built on the `{preview_branch}` branch for review.\n\n\
{listing}\n\
Write the one line a reviewer reads before opening the preview: what actually changed, in the \
words a user of the product would recognise. Rules: at most 60 characters, no ticket refs, no \
commit hashes, no branch names, no dates, no \"Release\" prefix, no version numbers, no trailing \
period, sentence case. If the tickets are unrelated, name the two or three biggest themes rather \
than listing everything. Never invent work that is not in the list.\n\
Reply with ONLY a JSON object: {{\"title\": \"<the line>\"}}"
    )
}

/// Read a release title out of the model's reply: the JSON `title`
/// field when present, else the first non-empty line. Trimmed, quotes
/// and a leading "Release"/"R<n>:" stripped, capped at 80 chars.
pub fn parse_release_title(content: &str) -> Option<String> {
    let raw = if let Some(start) = content.find('{') {
        let end = content.rfind('}')?;
        if start < end {
            let value: serde_json::Value = serde_json::from_str(&content[start..=end]).ok()?;
            value
                .get("title")
                .and_then(|t| t.as_str())
                .map(str::to_string)?
        } else {
            return None;
        }
    } else {
        content.lines().map(str::trim).find(|l| !l.is_empty())?.to_string()
    };
    let mut title = raw.trim().trim_matches(['"', '\'', '`', ' ']).to_string();
    for prefix in ["release title:", "title:", "release:"] {
        if let Some(rest) = title.to_ascii_lowercase().strip_prefix(prefix) {
            let keep = title.len() - rest.len();
            title = title[keep..].trim().to_string();
        }
    }
    // "R3: …" / "LD-R3 — …" prefixes are ours, not the title. Split on
    // the colon (or em dash) — never on a bare hyphen, which titles use.
    if let Some((head, tail)) = title.split_once([':', '—']) {
        let head_trim = head.trim();
        let looks_like_ref = !head_trim.is_empty()
            && head_trim.len() <= 12
            && head_trim
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-' || c.is_ascii_uppercase());
        if looks_like_ref && !tail.trim().is_empty() {
            title = tail.trim().to_string();
        }
    }
    title = title.trim_end_matches('.').trim().to_string();
    if title.is_empty() || title.chars().count() > 80 {
        if title.chars().count() > 80 {
            let cut: String = title.chars().take(80).collect();
            title = cut.trim_end().to_string();
        } else {
            return None;
        }
    }
    Some(title)
}

/// Deterministic title when no model answers: the release's tickets,
/// named by their refs and the first ticket's subject.
pub fn fallback_release_title(number: u64, tickets: &[(String, String)]) -> String {
    match (tickets.first(), tickets.last(), tickets.len()) {
        (Some((first_ref, first_title)), Some((last_ref, _)), n) if n > 1 => {
            format!(
                "{first_ref}–{last_ref}: {} (+{} more)",
                first_title,
                n - 1
            )
        }
        (Some((r, t)), _, _) => format!("{r}: {t}"),
        _ => format!("Release {number}"),
    }
}

/// Ticket title derived from the opening chat message: first line,
/// trimmed, ≤80 chars, cut at a word boundary when truncated.
pub fn title_from_message(message: &str) -> String {
    let first = message.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return "Untitled ticket".into();
    }
    if first.chars().count() <= 80 {
        return first.to_string();
    }
    let cut: String = first.chars().take(80).collect();
    match cut.rfind(' ') {
        Some(i) if i >= 40 => format!("{}…", cut[..i].trim_end()),
        _ => format!("{cut}…"),
    }
}

/// Extract a `PmReply` from raw model output: the model is instructed
/// to emit a bare JSON object, but tolerate code fences / surrounding
/// prose by taking the outermost {...} span.
pub fn parse_reply(content: &str) -> Option<PmReply> {
    let start = content.find('{')?;
    let end = content.rfind('}')?;
    if start >= end {
        return None;
    }
    serde_json::from_str::<PmReply>(&content[start..=end]).ok()
}

/// Chat-safe bubble text from raw model output: model JSON (or a code
/// fence around it) is never shown to the human. Cuts the text at the
/// first `{` or code fence — anything from there on is markup, not
/// conversation. Returns None when nothing chat-like remains (pure
/// JSON replies), so callers fall back to the deterministic bubble.
pub fn bubble_text(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    let mut end = t.len();
    if let Some(i) = t.find('{') {
        end = end.min(i);
    }
    if let Some(i) = t.find("```") {
        end = end.min(i);
    }
    let prose = t[..end].trim().trim_end_matches(':').trim();
    if prose.is_empty() {
        None
    } else {
        Some(prose.to_string())
    }
}

/// Deterministic "improve this agent" detector (fallback when the
/// converse model rambles): the human's message names a team agent
/// and uses improve-ish language. Returns (agent name, the message)
/// as the instruction. Team names are distinctive coined words, so a
/// plain case-insensitive contains is acceptable here.
pub fn detect_improve_request(message: &str, team_names: &[String]) -> Option<(String, String)> {
    let lower = message.to_lowercase();
    const KEYWORDS: &[&str] = &[
        "improve",
        "better at",
        "better with",
        "fix ",
        "prompt",
        "performance",
        "teach",
        "retune",
        "tune ",
        "skill",
    ];
    if !KEYWORDS.iter().any(|k| lower.contains(k)) {
        return None;
    }
    for name in team_names {
        if lower.contains(name.to_lowercase().as_str()) {
            return Some((name.clone(), message.to_string()));
        }
    }
    None
}

/// True when the message is nothing but a greeting ("hi", "hey pm",
/// "good morning") — no work described yet. Intake uses it to avoid
/// filing a greeting as the ticket description; the PM just greets back.
pub fn is_greeting_only(message: &str) -> bool {
    let t = message.trim().to_ascii_lowercase();
    let words: Vec<&str> = t
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() || words.len() > 4 {
        return false;
    }
    const GREET: &[&str] = &["hi", "hello", "hey", "yo", "hiya", "hallo", "morning", "afternoon", "evening", "good"];
    if !GREET.contains(&words[0]) {
        return false;
    }
    words.iter().all(|w| GREET.contains(w) || *w == "pm" || *w == "there")
}

/// Deterministic "drop this draft" detector: abandon-it phrases in
/// the human's message ("discard this", "forget it"). Cheap path so
/// discarding works even when the converse model rambles.
pub fn detect_discard_request(message: &str) -> bool {
    let lower = message.trim().to_ascii_lowercase();
    const PHRASES: &[&str] = &[
        "discard",
        "forget it",
        "never mind",
        "nevermind",
        "drop it",
        "drop this",
        "scrap that",
        "cancel that",
    ];
    // Abandon-first phrasing ("discard this", "forget it") always
    // counts; otherwise only short messages (so "add a discard
    // button" describing work doesn't nuke the draft).
    if PHRASES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    lower.split_whitespace().count() <= 5 && PHRASES.iter().any(|p| lower.contains(p))
}

/// Deterministic "create it anyway" detector for the no-model
/// fallback: the human argues the ticket is detailed enough — the
/// whole message becomes the skip case for `evaluate_skip`.
pub fn detect_skip_request(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "create it anyway",
        "create anyway",
        "detailed enough",
        "just create it",
        "good enough as is",
        "enough detail",
        "skip the questions",
        "skip the grilling",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

/// Apply structured updates from a PM reply to the draft ticket.
/// Returns the question ids that were applied (for log tagging).
pub fn apply_reply(ticket: &mut Ticket, reply: &PmReply) -> Vec<&'static str> {
    let mut applied = Vec::new();
    for (qid, val) in [
        ("q-criteria", &reply.criteria),
        ("q-constraints", &reply.constraints),
        ("q-nongoals", &reply.non_goals),
        ("q-design", &reply.design_need),
    ] {
        if let Some(v) = val {
            if !v.trim().is_empty() {
                let _ = apply_answer(ticket, qid, v);
                applied.push(qid);
            }
        }
    }
    if let Some(case) = &reply.skip_case {
        let case = case.trim();
        if !case.is_empty() {
            let decision = evaluate_skip(ticket, case);
            if decision.approved {
                ticket.override_skip = Some(decision.recorded(case));
            }
            applied.push("q-skip");
        }
    }
    refresh_checklist(ticket);
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_domain::Priority;

    fn draft() -> Ticket {
        Ticket::new("t-1", "Add export button", "proj-a", 5, Priority::Normal)
    }

    #[test]
    fn frontier_asks_about_missing_pieces() {
        let t = draft();
        let qs = frontier_questions(&t);
        let ids: Vec<&str> = qs.iter().map(|q| q.id.as_str()).collect();
        assert!(ids.contains(&"q-criteria"));
        assert!(ids.contains(&"q-constraints"));
        assert!(ids.contains(&"q-description"));
        // every question must carry a recommended answer (spec: frontier
        // questions *with recommended answers*)
        assert!(qs.iter().all(|q| !q.recommended.trim().is_empty()));
    }

    #[test]
    fn design_classification() {
        assert_eq!(classify_design("build a settings page with a form"), DesignKind::Full);
        assert_eq!(classify_design("new REST endpoint with schema migration"), DesignKind::Lightweight);
        assert_eq!(classify_design("fix off-by-one in parser"), DesignKind::Skipped);
    }

    #[test]
    fn applying_answers_makes_ticket_handoff_ready() {
        let mut t = draft();
        apply_answer(&mut t, "q-description", "Users cannot export data.").unwrap();
        apply_answer(&mut t, "q-criteria", "Export button downloads a CSV\nExisting tests still pass").unwrap();
        apply_answer(&mut t, "q-constraints", "No breaking changes").unwrap();
        assert!(t.can_handoff());
        assert!(t.pm_checklist_met);
    }

    #[test]
    fn pm_refuses_skip_without_description() {
        // No description: the PM will not create a ticket about nothing,
        // however persuasive the case sounds.
        let t = draft();
        let d = evaluate_skip(&t, "this is a very convincing and detailed case for skipping");
        assert!(!d.approved);
        assert!(d.waived.is_empty());
    }

    #[test]
    fn pm_refuses_skip_with_thin_case() {
        let mut t = draft();
        apply_answer(&mut t, "q-description", "Users cannot export data.").unwrap();
        let d = evaluate_skip(&t, "trivial ticket");
        assert!(!d.approved, "a one-liner is not a case: {d:?}");
    }

    #[test]
    fn pm_approves_skip_and_names_waived_items() {
        let mut t = draft();
        apply_answer(&mut t, "q-description", "Users cannot export data.").unwrap();
        let case = "One-line CSS fix; I will write the criteria on the PR before Dev starts.";
        let d = evaluate_skip(&t, case);
        assert!(d.approved, "substantive case with a description should pass: {d:?}");
        assert_eq!(d.waived, vec!["testable acceptance criteria", "constraints"]);
        let recorded = d.recorded(case);
        assert!(recorded.contains("PM-approved skip"), "recorded text must name the PM: {recorded}");
        assert!(recorded.contains("testable acceptance criteria"));
        assert!(recorded.contains(case));
    }

    #[test]
    fn pm_estimates_size_and_priority_itself() {
        // The human never estimates: vague brief -> safe M/Normal.
        let mut t = draft();
        let e = estimate(&t, &[], "");
        assert_eq!(e.size, 5);
        assert_eq!(e.priority, Priority::Normal);
        assert!(e.why.contains("size 5"), "why must name the call: {}", e.why);

        // Tiny wording -> S.
        t.title = "Fix typo in footer label".into();
        let e = estimate(&t, &[], "");
        assert_eq!(e.size, 2, "{e:?}");

        // Big wording -> L.
        t.title = "Redesign the whole app".into();
        let e = estimate(&t, &[], "");
        assert_eq!(e.size, 13, "{e:?}");

        // Hint moves priority, not the human's form fields.
        t.title = "Add export button".into();
        let e = estimate(&t, &[], "customer is waiting on this");
        assert_eq!(e.priority, Priority::High, "{e:?}");
        let e = estimate(&t, &[], "production outage, urgent");
        assert_eq!(e.priority, Priority::Urgent, "{e:?}");

        // Project context: existing urgent work queues ahead.
        let mut other = draft();
        other.id = "t-2".into();
        other.priority = Priority::Urgent;
        let e = estimate(&t, &[other], "");
        assert_eq!(e.priority, Priority::Normal, "{e:?}");
        assert!(e.why.contains("already has urgent"), "PM must cite project context: {}", e.why);
    }

    #[test]
    fn short_criterion_is_not_testable() {
        let mut t = draft();
        apply_answer(&mut t, "q-criteria", "ok").unwrap();
        apply_answer(&mut t, "q-constraints", "none").unwrap();
        assert!(!t.can_handoff());
    }

    #[test]
    fn detect_improve_request_matches_agent_and_keyword() {
        let team = vec!["Dex".to_string(), "Tilly".to_string()];
        let hit = detect_improve_request("please improve Dex, his prompts are weak on error handling", &team);
        assert_eq!(hit.map(|(n, _)| n), Some("Dex".to_string()));
        assert!(detect_improve_request("make the board nicer", &team).is_none());
        assert!(
            detect_improve_request("improve the build speed", &team).is_none(),
            "keyword without a team name must not fire"
        );
    }

    #[test]
    fn greeting_discard_skip_detectors() {
        assert!(is_greeting_only("hi"));
        assert!(is_greeting_only("Hi pm"));
        assert!(is_greeting_only("hey there!"));
        assert!(is_greeting_only("good morning"));
        assert!(!is_greeting_only("hi, please add a dark mode toggle"));
        assert!(!is_greeting_only("add a button that exports CSV"));
        assert!(!is_greeting_only(""));

        assert!(detect_discard_request("discard this draft"));
        assert!(detect_discard_request("forget it, never mind"));
        assert!(!detect_discard_request("the discard feature should log an event"));

        assert!(detect_skip_request("it's detailed enough, create it anyway"));
        assert!(detect_skip_request("just create it"));
        assert!(!detect_skip_request("please create a ticket for the login bug"));
    }

    #[test]
    fn parse_reply_reads_improve_field() {
        let r = parse_reply(r#"{"text": "On it.", "improve": {"agent": "Dex", "instruction": "better error handling"}}"#)
            .expect("reply parses");
        let imp = r.improve.expect("improve parsed");
        assert_eq!(imp.agent.as_deref(), Some("Dex"));
        assert_eq!(imp.instruction.as_deref(), Some("better error handling"));
    }

    #[test]
    fn parse_reply_tolerates_fences_and_prose() {
        let bare = parse_reply(r#"{"text":"hi?","criteria":"A\nB"}"#).unwrap();
        assert_eq!(bare.text.as_deref(), Some("hi?"));
        assert_eq!(bare.criteria.as_deref(), Some("A\nB"));
        let fenced = parse_reply("```json\n{\"text\":\"yo\"}\n```").unwrap();
        assert_eq!(fenced.text.as_deref(), Some("yo"));
        let prose = parse_reply("Sure! {\"text\":\"ok\",\"constraints\":\"none\"} done.").unwrap();
        assert_eq!(prose.constraints.as_deref(), Some("none"));
        assert!(parse_reply("no json here").is_none());
        assert!(parse_reply("").is_none());
        // Observed live shape: criteria as a JSON array (not the
        // string example in the prompt) — must still parse + file.
        let arr = parse_reply(
            r#"{"text":"VERIFY2: add dark mode toggle","criteria":["Toggle switches theme instantly","Choice persists after restart","No flash on load"],"constraints":"CSS-only change"}"#,
        )
        .expect("array-shaped criteria must parse");
        assert_eq!(
            arr.criteria.as_deref(),
            Some("Toggle switches theme instantly\nChoice persists after restart\nNo flash on load")
        );
        assert_eq!(arr.constraints.as_deref(), Some("CSS-only change"));
    }

    #[test]
    fn bubble_text_never_shows_raw_json() {
        // Pure JSON reply: nothing chat-like remains.
        assert_eq!(bubble_text(r#"{"text":"hi","criteria":["a"]}"#), None);
        // Fenced JSON: nothing chat-like remains.
        assert_eq!(bubble_text("```json\n{\"text\":\"hi\"}\n```"), None);
        // Prose + trailing JSON: keep only the prose.
        assert_eq!(
            bubble_text("Got it — noted.\n{\"text\":\"x\",\"constraints\":\"y\"}").as_deref(),
            Some("Got it — noted.")
        );
        // Plain prose passes through untouched.
        assert_eq!(bubble_text("What should the toggle be called?").as_deref(), Some("What should the toggle be called?"));
        assert_eq!(bubble_text("   \n "), None);
    }

    #[test]
    fn apply_reply_fills_checklist_through_deterministic_paths() {
        let mut t = draft();
        apply_answer(&mut t, "q-description", "Users cannot export data.").unwrap();
        let reply = PmReply {
            text: Some("Got it.".into()),
            criteria: Some("Export button downloads a CSV\nExisting tests still pass".into()),
            constraints: Some("No breaking changes".into()),
            ..Default::default()
        };
        let applied = apply_reply(&mut t, &reply);
        assert!(applied.contains(&"q-criteria") && applied.contains(&"q-constraints"), "{applied:?}");
        assert_eq!(t.acceptance_criteria.len(), 2);
        assert!(t.can_handoff() && t.pm_checklist_met);
    }

    #[test]
    fn apply_reply_skip_case_goes_through_pm_decision() {
        let mut t = draft();
        apply_answer(&mut t, "q-description", "Users cannot export data.").unwrap();
        // Thin case: PM refuses, nothing recorded.
        let thin = PmReply { skip_case: Some("trivial".into()), ..Default::default() };
        apply_reply(&mut t, &thin);
        assert!(t.override_skip.is_none());
        // Substantive case: approved and recorded with waived items.
        let case = "One-line CSS fix; I will write the criteria on the PR before Dev starts.";
        let reply = PmReply { skip_case: Some(case.into()), ..Default::default() };
        apply_reply(&mut t, &reply);
        let recorded = t.override_skip.expect("PM-approved skip recorded");
        assert!(recorded.contains("PM-approved skip"), "{recorded}");
    }

    #[test]
    fn title_derived_from_opening_message() {
        assert_eq!(title_from_message("Fix the login bug"), "Fix the login bug");
        assert_eq!(title_from_message("   \nsecond line"), "Untitled ticket");
        assert_eq!(title_from_message("First line here\nrest of the message"), "First line here");
        // Long single line: truncated at a word boundary, never mid-word.
        let long = "VERIFY2: add a dark mode toggle to the settings page so users can switch themes whenever they like";
        assert!(long.chars().count() > 80, "test fixture must exceed the cap");
        let t = title_from_message(long);
        assert!(t.chars().count() <= 81, "bounded: {t}");
        assert!(t.ends_with('…'), "truncation marked: {t}");
        let stem = &t[..t.len() - "…".len()];
        assert!(long.starts_with(stem), "prefix of source: {t}");
        assert_eq!(long[stem.len()..].chars().next(), Some(' '), "cut at word boundary: {t}");
        assert!(!t.contains("  "), "no double spaces: {t}");
    }

    #[test]
    fn converse_prompt_carries_project_context() {
        let mut other = draft();
        other.id = "t-9".into();
        other.title = "Fix login redirect loop".into();
        other.priority = Priority::High;
        let deploy = DeployConfig::default();
        let prompt = converse_system_prompt(
            "agent-factory",
            "AF",
            &[other],
            &[("Dex".into(), AgentRole::Dev)],
            &deploy,
            &["AF-12".to_string()],
        );
        assert!(prompt.contains("Dex (Dev)"), "team must be in PM context");
        assert!(prompt.contains("\"improve\""), "PM must know the improve field");
        assert!(prompt.contains("agent-factory"), "project named: {prompt}");
        assert!(prompt.contains("Fix login redirect loop"), "PM sees project tickets: {prompt}");
        assert!(prompt.contains("ONLY a JSON object"), "JSON contract stated: {prompt}");
        // Shipping context: branches, artifacts, and what is waiting.
        assert!(prompt.contains("stage_release"), "PM must know it stages releases: {prompt}");
        assert!(prompt.contains("integration branch `dev`"), "integration branch named: {prompt}");
        assert!(prompt.contains("into `preview`") || prompt.contains("→ `preview`"), "preview branch named: {prompt}");
        assert!(prompt.contains("`main` is production"), "production branch named: {prompt}");
        assert!(prompt.contains("AF-12"), "PM sees unreleased refs: {prompt}");
        assert!(
            prompt.contains("does not describe work"),
            "PM told not to keep drafts for non-work messages: {prompt}"
        );
        assert!(
            prompt.contains("recommend ONE concrete next piece of work"),
            "PM told to recommend, not just summarise: {prompt}"
        );
        assert!(
            prompt.contains("human's decision"),
            "promotion stays a human call: {prompt}"
        );
        let summary = draft_state_summary(&draft());
        assert!(summary.contains("Checklist met: false"), "draft state summarised: {summary}");
    }

    #[test]
    fn converse_prompt_remembers_finished_work_within_a_cap() {
        // 40 finished + 1 in flight: the totals count everything, the
        // newest finished are listed with refs and dates, and the
        // oldest finished drop out of the detailed list.
        let mut tickets = Vec::new();
        for n in 1..=40u64 {
            let mut t = Ticket::new(
                format!("t-{n}"),
                format!("Finished thing {n}"),
                "p-1",
                2,
                Priority::Normal,
            );
            t.number = n;
            t.stage = Stage::Done;
            tickets.push(t);
        }
        let mut open = draft();
        open.number = 41;
        tickets.push(open);
        let prompt = converse_system_prompt(
            "Laws Diff",
            "LD",
            &tickets,
            &[],
            &DeployConfig::default(),
            &[],
        );
        assert!(
            prompt.contains("41 total (40 finished, 1 still open)"),
            "totals count all tickets: {prompt}"
        );
        assert!(prompt.contains("LD-40"), "newest finished listed: {prompt}");
        assert!(
            prompt.contains("older finished tickets"),
            "omitted tail noted: {prompt}"
        );
        assert!(
            !prompt.contains("Finished thing 1 (finished"),
            "oldest finished dropped from detail: {prompt}"
        );
        assert!(
            prompt.contains("Add export button"),
            "in-flight ticket listed: {prompt}"
        );
        assert!(
            prompt.contains("answer from those lists"),
            "PM told to use its memory: {prompt}"
        );
    }

    #[test]
    fn pm_reply_parses_release_fields() {
        let r = parse_reply(
            r#"{"text": "Staging it now.", "stage_release": "Dark mode toggle"}"#,
        )
        .expect("reply parses");
        assert_eq!(r.stage_release.as_deref(), Some("Dark mode toggle"));
        assert!(!r.promote_release);
        let p = parse_reply(r#"{"text": "Go ahead.", "promote_release": true}"#).unwrap();
        assert!(p.promote_release);
        assert!(p.stage_release.is_none());
        // Fuzzy shapes must not break the whole reply.
        let odd = parse_reply(r#"{"text": "ok", "stage_release": null}"#).unwrap();
        assert!(odd.stage_release.is_none());
        // Boolean true also triggers staging (PM writes the title itself):
        // it deserialises to an empty marker the server turns into a
        // PM-named release.
        let flag = parse_reply(r#"{"text": "ok", "stage_release": true}"#).unwrap();
        assert!(flag.stage_release.is_some());
    }

    #[test]
    fn release_title_parsing_is_fuzzy() {
        assert_eq!(
            parse_release_title(r#"{"title": "Category filter and header polish"}"#).as_deref(),
            Some("Category filter and header polish")
        );
        assert_eq!(
            parse_release_title("Category filter and header polish").as_deref(),
            Some("Category filter and header polish")
        );
        assert_eq!(
            parse_release_title("\"Dark mode toggle.\"").as_deref(),
            Some("Dark mode toggle")
        );
        assert_eq!(
            parse_release_title("Release title: Dark mode toggle").as_deref(),
            Some("Dark mode toggle")
        );
        assert_eq!(
            parse_release_title("LD-R3: Dark mode toggle").as_deref(),
            Some("Dark mode toggle")
        );
        assert!(parse_release_title("").is_none());
        assert!(parse_release_title("   \n  ").is_none());
    }

    #[test]
    fn fallback_release_title_uses_refs() {
        assert_eq!(fallback_release_title(1, &[]), "Release 1");
        assert_eq!(
            fallback_release_title(2, &[("LD-42".into(), "Add dark mode".into())]),
            "LD-42: Add dark mode"
        );
        let title = fallback_release_title(
            3,
            &[
                ("LD-40".into(), "First thing".into()),
                ("LD-41".into(), "Second thing".into()),
                ("LD-42".into(), "Third thing".into()),
            ],
        );
        assert!(title.starts_with("LD-40–LD-42:"), "{title}");
        assert!(title.contains("(+2 more)"), "{title}");
    }

    #[test]
    fn grill_progress_ignores_seeded_drafts() {
        // Seed state: description applied from the opening message,
        // nothing captured yet — must not show as a grill in progress.
        let mut t = draft();
        t.description = "check again".into();
        assert!(!grill_has_progress(&t), "seed-only draft has no progress");
        // Any captured field counts as a real grill under way.
        t.acceptance_criteria = vec!["it works".into()];
        assert!(grill_has_progress(&t));
        let mut t2 = draft();
        t2.constraints = "No breaking changes".into();
        assert!(grill_has_progress(&t2));
        let mut t3 = draft();
        t3.design_need = Some(DesignKind::Skipped);
        assert!(grill_has_progress(&t3));
        let mut t4 = draft();
        t4.override_skip = Some("trivial".into());
        assert!(grill_has_progress(&t4));
    }
}
