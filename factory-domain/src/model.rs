//! Core data types used across the factory.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::budget::BudgetConfig;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum Size {
    S,
    M,
    L,
}

impl Size {
    pub fn parse(s: &str) -> Option<Size> {
        match s.trim().to_ascii_lowercase().as_str() {
            "s" | "small" => Some(Size::S),
            "m" | "medium" => Some(Size::M),
            "l" | "large" => Some(Size::L),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum Priority {
    Low,
    Normal,
    High,
    Urgent,
}

impl Priority {
    pub fn value(&self) -> u8 {
        match self {
            Priority::Low => 0,
            Priority::Normal => 1,
            Priority::High => 2,
            Priority::Urgent => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum DesignKind {
    Full,
    Lightweight,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Hash, Copy)]
pub enum Stage {
    Intake,
    NeedsGrilling,
    DesignPending,
    DesignReview,
    Ready,
    Dev,
    Qa,
    FixLoop,
    HumanReview,
    Done,
    Blocked,
}

impl Stage {
    pub fn as_str(&self) -> &'static str {
        match self {
            Stage::Intake => "intake",
            Stage::NeedsGrilling => "needs_grilling",
            Stage::DesignPending => "design_pending",
            Stage::DesignReview => "design_review",
            Stage::Ready => "ready",
            Stage::Dev => "dev",
            Stage::Qa => "qa",
            Stage::FixLoop => "fix_loop",
            Stage::HumanReview => "human_review",
            Stage::Done => "done",
            Stage::Blocked => "blocked",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Stage::Done | Stage::Blocked)
    }

    pub fn is_run_stage(&self) -> bool {
        matches!(self, Stage::Dev | Stage::Qa | Stage::FixLoop)
    }

    pub fn board_column(&self) -> BoardColumn {
        match self {
            Stage::Intake | Stage::NeedsGrilling | Stage::DesignPending | Stage::DesignReview => BoardColumn::NeedsYou,
            Stage::Ready => BoardColumn::Ready,
            Stage::Dev | Stage::Qa | Stage::FixLoop => BoardColumn::AgentsWorking,
            Stage::HumanReview => BoardColumn::NeedsYou, // exception review
            Stage::Done => BoardColumn::Done,
            Stage::Blocked => BoardColumn::Blocked,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum BoardColumn {
    NeedsYou,
    Ready,
    AgentsWorking,
    Blocked,
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: String,
    /// Per-project sequential number forming the human tracking ref
    /// (`LD-42`); 0 = not yet assigned (tickets from before refs existed).
    #[serde(default)]
    pub number: u64,
    pub title: String,
    pub description: String,
    pub project_id: String,
    pub size: Size,
    pub priority: Priority,
    pub constraints: String,
    pub non_goals: String,
    pub acceptance_criteria: Vec<String>,
    pub stage: Stage,
    pub design_need: Option<DesignKind>,
    pub pm_checklist_met: bool,
    pub override_skip: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Jira-style key prefix for a project, from its acronym: the first
/// letter of each word of the name ("Laws Diff" -> "LD",
/// "agent-factory" -> "AF"); a lone word contributes its first two
/// letters ("NewAge" -> "NE"). Empty when the name has no usable
/// letters — or is really a bare id that fell through as a name.
pub fn project_ref_prefix(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let Some(first) = words.first() else {
        return String::new();
    };
    if first.len() >= 8 && first.chars().all(|c| c.is_ascii_hexdigit()) {
        return String::new();
    }
    if words.len() == 1 {
        let mut s: String = first.chars().take(2).collect();
        s.make_ascii_uppercase();
        return s;
    }
    let mut s = String::new();
    for w in &words {
        if s.len() >= 4 {
            break;
        }
        if let Some(c) = w.chars().next() {
            s.push(c.to_ascii_uppercase());
        }
    }
    s
}

impl Ticket {
    pub fn new(id: impl Into<String>, title: impl Into<String>, project_id: impl Into<String>, size: Size, priority: Priority) -> Ticket {
        let now = Utc::now();
        Ticket {
            id: id.into(),
            number: 0,
            title: title.into(),
            description: String::new(),
            project_id: project_id.into(),
            size,
            priority,
            constraints: String::new(),
            non_goals: String::new(),
            acceptance_criteria: Vec::new(),
            stage: Stage::Intake,
            design_need: None,
            pm_checklist_met: false,
            override_skip: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Human tracking ref, e.g. "LD-42"; empty until numbered.
    pub fn ticket_ref(&self, prefix: &str) -> String {
        if self.number == 0 || prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}-{}", self.number)
        }
    }

    pub fn can_handoff(&self) -> bool {
        // Human override-skip for trivial tickets (reason recorded, spec §4).
        if let Some(reason) = &self.override_skip {
            if !reason.trim().is_empty() {
                return !self.project_id.trim().is_empty();
            }
        }
        self.pm_checklist_met
            && !self.acceptance_criteria.is_empty()
            && !self.project_id.trim().is_empty()
            && !self.constraints.trim().is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Design {
    pub version: u32,
    pub ticket_id: String,
    pub kind: DesignKind,
    pub summary: String,
    pub decisions: Vec<String>,
    pub api_notes: String,
    pub visual_mock: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub path: String,
    pub profile: Profile,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub image: String,
    pub test_command: String,
    pub lint_command: String,
    pub budgets: BudgetConfig,
    pub model_policy: ModelPolicy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ModelPolicy {
    pub default_model: String,
    pub allowed_models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum AgentRole {
    Pm,
    Designer,
    Dev,
    Qa,
    DevOps,
    Hr,
}

impl AgentRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentRole::Pm => "pm",
            AgentRole::Designer => "designer",
            AgentRole::Dev => "dev",
            AgentRole::Qa => "qa",
            AgentRole::DevOps => "devops",
            AgentRole::Hr => "hr",
        }
    }

    /// Human-facing label ("Dev", "QA", …) for chat cards and chips.
    pub fn label(&self) -> &'static str {
        match self {
            AgentRole::Pm => "PM",
            AgentRole::Designer => "Designer",
            AgentRole::Dev => "Dev",
            AgentRole::Qa => "QA",
            AgentRole::DevOps => "DevOps",
            AgentRole::Hr => "HR",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub role: AgentRole,
    pub project_id: String,
    pub active: bool,
    pub tools: Vec<String>,
    pub stack_fit: Vec<String>,
    /// Skill names loaded for this agent (catalog names from
    /// factory-orchestrator's skills module — proper SKILL.md files).
    /// Assigned by role default when the PM creates the team; editable
    /// on the agent page and via PM chat. Empty for agents created
    /// before skills existed until the seed backfills role defaults.
    #[serde(default)]
    pub skills: Vec<String>,
    pub score: Scorecard,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scorecard {
    pub qa_pass_rate: f64,
    pub tokens_per_success: f64,
    pub loop_incidents: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub ticket_id: String,
    pub role: AgentRole,
    pub agent_id: String,
    pub token_hash: String, // capability-scoped run token (stored hashed at rest)
    pub status: RunStatus,
    pub steps: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub run_id: String,
    pub ticket_id: String,
    pub account_id: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
    pub timestamp: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct AccountUsage {
    pub account_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct ModelUsage {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTokenInfo {
    pub run_id: String,
    pub role: AgentRole,
    pub ticket_id: String,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub api_key_hash: String,
    pub enabled: bool,
    pub models: Vec<String>,
    pub health: AccountHealth,
    pub cooldown_until: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AccountHealth {
    pub consecutive_errors: u32,
    pub last_success: Option<DateTime<Utc>>,
    pub last_failure: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEvent {
    pub id: String,
    pub run_id: String,
    pub kind: RunEventKind,
    pub message: String,
    pub timestamp: DateTime<Utc>,
}

/// What sort of turn a chat message is. `Spawned`/`Finished` bracket a
/// subagent run in the ticket chat; `Message` is an ordinary turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatKind {
    Message,
    Spawned,
    Finished,
}

/// One turn in a ticket's chat (spec §4): the ticket IS a conversation.
/// The PM grill, human steering/examples, and every subagent's
/// comments and finish reports live here, and the full history is
/// handed to each agent run so nobody works blind to the others.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub ticket_id: String,
    /// Display speaker: "You", "PM", or an agent name (e.g. "qa-1").
    pub author: String,
    /// Subagent role for run-linked messages (None for human/PM turns).
    pub role: Option<AgentRole>,
    pub agent_name: Option<String>,
    /// Run this turn belongs to (subagent spawn/comment/finish/image).
    pub run_id: Option<String>,
    pub kind: ChatKind,
    pub text: String,
    /// Attached image file id (under the ticket's chat-images dir).
    pub image_id: Option<String>,
    pub image_mime: Option<String>,
    pub timestamp: DateTime<Utc>,
}

/// What sort of turn a PM-log message is. `Message` is an ordinary
/// human/PM turn (including grill questions and answers); `TicketCreated`
/// marks the handoff notice linking the log to the new board ticket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PmLogKind {
    Message,
    TicketCreated,
}

/// One turn in a project's permanent PM-chat log (`/pm`): human messages,
/// PM grill questions/answers/decisions, and ticket-created notices.
/// Persisted in redb (one log per project) so the whole intake
/// conversation survives restarts. `author` follows the ticket-chat
/// display convention: "You" for the human, "PM" for the PM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PmLogMessage {
    pub id: String,
    pub project_id: String,
    pub author: String,
    pub kind: PmLogKind,
    pub text: String,
    /// Set on `TicketCreated` turns: the ticket this turn created.
    pub ticket_id: Option<String>,
    /// Frontier question this turn asks/answers (e.g. "q-criteria").
    pub question_id: Option<String>,
    /// Attached image file id (under the project's PM chat-images dir).
    #[serde(default)]
    pub image_id: Option<String>,
    #[serde(default)]
    pub image_mime: Option<String>,
    pub timestamp: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunEventKind {
    StageChanged,
    StepStarted,
    StepCompleted,
    TokenUsage,
    BudgetWarning,
    LoopWarning,
    Error,
    Blocked,
    Resumed,
}

/// A single hard-won lesson an agent chose to keep: an undocumented
/// library bug, a codebase quirk, a workaround, personal flare —
/// whatever helps it perform. Written by the agent itself during runs
/// (remember/forget tools), editable by the human on the agent page.
/// Total size across one agent is capped at roughly 10% of a typical
/// model context window, so the notebook stays sharp instead of
/// becoming a dump.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentExperience {
    pub id: String,
    pub agent_id: String,
    pub project_id: String,
    pub text: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Ticket the lesson came from, when known.
    pub source_ticket_id: Option<String>,
}

impl AgentExperience {
    pub fn new(
        id: impl Into<String>,
        agent_id: impl Into<String>,
        project_id: impl Into<String>,
        text: impl Into<String>,
    ) -> AgentExperience {
        let now = Utc::now();
        AgentExperience {
            id: id.into(),
            agent_id: agent_id.into(),
            project_id: project_id.into(),
            text: text.into(),
            created_at: now,
            updated_at: now,
            source_ticket_id: None,
        }
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }
}

/// Per-agent experience budget in characters: ~10% of the working
/// context of a typical 128k-token model, reserved for the agent's
/// own curated notes. Enforced by the store on every write.
pub const EXPERIENCE_CHAR_BUDGET: usize = 12_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptVersion {
    pub id: String,
    pub agent_role: AgentRole,
    pub content: String,
    pub approved: bool,
    pub approved_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// `None` = role-level prompt (every agent with this role, the
    /// seeded default included); `Some(agent_id)` = that one agent's
    /// personal override (e.g. saved from its page, or revised by the
    /// PM on request). Stored prompt JSON from before this field
    /// existed deserializes as `None` (role-level).
    #[serde(default)]
    pub agent_id: Option<String>,
}
