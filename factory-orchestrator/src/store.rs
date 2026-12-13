//! redb persistence (spec §2): tickets, designs, projects, agents,
//! runs/events, prompt versions, account metadata, usage ledger.
//!
//! Values are stored as JSON bytes. Run tokens are stored hashed only,
//! with a token-hash -> run-id index for fast capability checks.

use std::path::Path;

use chrono::{DateTime, Utc};
use redb::{Database, ReadableTable, TableDefinition};

use factory_domain::{
    Account, Agent, AgentExperience, ChatMessage, Design, PmLogMessage, Project, PromptVersion,
    Release, Run, RunEvent, Ticket, UsageRecord, EXPERIENCE_CHAR_BUDGET,
};

const TICKETS: TableDefinition<&str, &[u8]> = TableDefinition::new("tickets");
const DESIGNS: TableDefinition<&str, &[u8]> = TableDefinition::new("designs");
const PROJECTS: TableDefinition<&str, &[u8]> = TableDefinition::new("projects");
const AGENTS: TableDefinition<&str, &[u8]> = TableDefinition::new("agents");
const RUNS: TableDefinition<&str, &[u8]> = TableDefinition::new("runs");
const EVENTS: TableDefinition<&str, &[u8]> = TableDefinition::new("run_events");
const PROMPTS: TableDefinition<&str, &[u8]> = TableDefinition::new("prompt_versions");
const ACCOUNTS: TableDefinition<&str, &[u8]> = TableDefinition::new("accounts");
const USAGE: TableDefinition<&str, &[u8]> = TableDefinition::new("usage");
const TOKEN_INDEX: TableDefinition<&str, &[u8]> = TableDefinition::new("token_index");
const HANDOFFS: TableDefinition<&str, &[u8]> = TableDefinition::new("handoffs");
/// ticket_id -> Vec<ChatMessage> JSON (the ticket's conversation).
const CHAT: TableDefinition<&str, &[u8]> = TableDefinition::new("ticket_chat");
/// project_id -> Vec<PmLogMessage> JSON (the permanent per-project PM log).
const PM_LOG: TableDefinition<&str, &[u8]> = TableDefinition::new("pm_log");
/// agent_id -> Vec<AgentExperience> JSON (the agent's own notebook).
const EXPERIENCES: TableDefinition<&str, &[u8]> = TableDefinition::new("agent_experiences");
/// release_id -> Release JSON (the deployments tab: previews and
/// their promotion to production).
const RELEASES: TableDefinition<&str, &[u8]> = TableDefinition::new("releases");

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("redb: {0}")]
    Redb(String),
    #[error("serde: {0}")]
    Serde(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("experience budget exceeded ({used} of {limit} chars)")]
    BudgetExceeded { used: usize, limit: usize },
}

type Result<T> = std::result::Result<T, StoreError>;

fn enc<T: serde::Serialize>(v: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(v).map_err(|e| StoreError::Serde(e.to_string()))
}

fn dec<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|e| StoreError::Serde(e.to_string()))
}

pub struct Store {
    db: Database,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let db = Database::create(path).map_err(|e| StoreError::Redb(e.to_string()))?;
        // Create all tables up-front so reads never fail on missing tables.
        let write = db.begin_write().map_err(|e| StoreError::Redb(e.to_string()))?;
        {
            let _ = write.open_table(TICKETS).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(DESIGNS).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(PROJECTS).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(AGENTS).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(RUNS).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(EVENTS).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(PROMPTS).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(ACCOUNTS).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(USAGE).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(TOKEN_INDEX).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(HANDOFFS).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(CHAT).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(PM_LOG).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(EXPERIENCES).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = write.open_table(RELEASES).map_err(|e| StoreError::Redb(e.to_string()))?;
        }
        write.commit().map_err(|e| StoreError::Redb(e.to_string()))?;
        Ok(Store { db })
    }

    fn put(&self, table: TableDefinition<&str, &[u8]>, key: &str, value: &[u8]) -> Result<()> {
        let write = self.db.begin_write().map_err(|e| StoreError::Redb(e.to_string()))?;
        {
            let mut t = write.open_table(table).map_err(|e| StoreError::Redb(e.to_string()))?;
            t.insert(key, value).map_err(|e| StoreError::Redb(e.to_string()))?;
        }
        write.commit().map_err(|e| StoreError::Redb(e.to_string()))?;
        Ok(())
    }

    fn get(&self, table: TableDefinition<&str, &[u8]>, key: &str) -> Result<Option<Vec<u8>>> {
        let read = self.db.begin_read().map_err(|e| StoreError::Redb(e.to_string()))?;
        let t = read.open_table(table).map_err(|e| StoreError::Redb(e.to_string()))?;
        match t.get(key).map_err(|e| StoreError::Redb(e.to_string()))? {
            Some(v) => Ok(Some(v.value().to_vec())),
            None => Ok(None),
        }
    }

    fn list(&self, table: TableDefinition<&str, &[u8]>) -> Result<Vec<(String, Vec<u8>)>> {
        let read = self.db.begin_read().map_err(|e| StoreError::Redb(e.to_string()))?;
        let t = read.open_table(table).map_err(|e| StoreError::Redb(e.to_string()))?;
        let mut out = Vec::new();
        let iter = t.iter().map_err(|e| StoreError::Redb(e.to_string()))?;
        for item in iter {
            let (k, v) = item.map_err(|e| StoreError::Redb(e.to_string()))?;
            out.push((k.value().to_string(), v.value().to_vec()));
        }
        Ok(out)
    }

    fn delete(&self, table: TableDefinition<&str, &[u8]>, key: &str) -> Result<()> {
        let write = self.db.begin_write().map_err(|e| StoreError::Redb(e.to_string()))?;
        {
            let mut t = write.open_table(table).map_err(|e| StoreError::Redb(e.to_string()))?;
            let _ = t.remove(key).map_err(|e| StoreError::Redb(e.to_string()))?;
        }
        write.commit().map_err(|e| StoreError::Redb(e.to_string()))?;
        Ok(())
    }

    // ── tickets ──
    pub fn put_ticket(&self, t: &Ticket) -> Result<()> {
        self.put(TICKETS, &t.id, &enc(t)?)
    }
    pub fn get_ticket(&self, id: &str) -> Result<Option<Ticket>> {
        Ok(match self.get(TICKETS, id)? {
            Some(b) => Some(dec(&b)?),
            None => None,
        })
    }
    pub fn list_tickets(&self) -> Result<Vec<Ticket>> {
        let mut v: Vec<Ticket> = self
            .list(TICKETS)?
            .into_iter()
            .map(|(_, b)| dec::<Ticket>(&b))
            .collect::<Result<Vec<_>>>()?;
        v.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(v)
    }

    // ── designs ──
    pub fn put_design(&self, d: &Design) -> Result<()> {
        self.put(DESIGNS, &format!("{}:{:06}", d.ticket_id, d.version), &enc(d)?)
    }
    pub fn latest_design(&self, ticket_id: &str) -> Result<Option<Design>> {
        let prefix = format!("{ticket_id}:");
        let mut best: Option<Design> = None;
        for (k, b) in self.list(DESIGNS)? {
            if k.starts_with(&prefix) {
                let d: Design = dec(&b)?;
                if best.as_ref().map(|x| x.version).unwrap_or(0) < d.version {
                    best = Some(d);
                }
            }
        }
        Ok(best)
    }
    pub fn design_count(&self, ticket_id: &str) -> Result<usize> {
        let prefix = format!("{ticket_id}:");
        Ok(self.list(DESIGNS)?.iter().filter(|(k, _)| k.starts_with(&prefix)).count())
    }

    // ── projects / agents ──
    pub fn put_project(&self, p: &Project) -> Result<()> {
        self.put(PROJECTS, &p.id, &enc(p)?)
    }
    pub fn get_project(&self, id: &str) -> Result<Option<Project>> {
        Ok(match self.get(PROJECTS, id)? {
            Some(b) => Some(dec(&b)?),
            None => None,
        })
    }
    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let mut v: Vec<Project> = self
            .list(PROJECTS)?
            .into_iter()
            .map(|(_, b)| dec::<Project>(&b))
            .collect::<Result<Vec<_>>>()?;
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }
    /// Hard-delete a project and everything scoped to it: its tickets
    /// (cascaded via `delete_ticket`), its agents, and its PM log.
    /// The caller handles on-disk artifacts (chat images).
    pub fn delete_project(&self, project_id: &str) -> Result<()> {
        for t in self.list_tickets()?.into_iter().filter(|t| t.project_id == project_id) {
            self.delete_ticket(&t.id)?;
        }
        for a in self.list_agents()?.into_iter().filter(|a| a.project_id == project_id) {
            self.delete(EXPERIENCES, &a.id)?;
            self.delete(AGENTS, &a.id)?;
        }
        self.delete(PM_LOG, project_id)?;
        self.delete(PROJECTS, project_id)
    }

    pub fn put_agent(&self, a: &Agent) -> Result<()> {
        self.put(AGENTS, &a.id, &enc(a)?)
    }
    pub fn get_agent(&self, id: &str) -> Result<Option<Agent>> {
        Ok(match self.get(AGENTS, id)? {
            Some(b) => Some(dec(&b)?),
            None => None,
        })
    }
    pub fn list_agents(&self) -> Result<Vec<Agent>> {
        let mut v: Vec<Agent> = self
            .list(AGENTS)?
            .into_iter()
            .map(|(_, b)| dec::<Agent>(&b))
            .collect::<Result<Vec<_>>>()?;
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }

    // ── agent experiences (per-agent notebook, budget-capped) ──

    pub fn experiences_for_agent(&self, agent_id: &str) -> Result<Vec<AgentExperience>> {
        Ok(match self.get(EXPERIENCES, agent_id)? {
            Some(b) => dec(&b)?,
            None => Vec::new(),
        })
    }

    /// Total characters an agent has used of its experience budget.
    pub fn experiences_used_chars(&self, agent_id: &str) -> usize {
        self.experiences_for_agent(agent_id)
            .map(|v| v.iter().map(|e| e.char_len()).sum())
            .unwrap_or(0)
    }

    fn experiences_check_budget(&self, agent_id: &str, replacing_id: Option<&str>, new_len: usize) -> Result<()> {
        let used: usize = self
            .experiences_for_agent(agent_id)?
            .iter()
            .filter(|e| Some(e.id.as_str()) != replacing_id)
            .map(|e| e.char_len())
            .sum();
        let total = used + new_len;
        if total > EXPERIENCE_CHAR_BUDGET {
            return Err(StoreError::BudgetExceeded { used: total, limit: EXPERIENCE_CHAR_BUDGET });
        }
        Ok(())
    }

    /// Add (or replace by id) one experience, enforcing the budget.
    pub fn add_experience(&self, exp: &AgentExperience) -> Result<()> {
        self.experiences_check_budget(&exp.agent_id, Some(&exp.id), exp.char_len())?;
        let mut v = self.experiences_for_agent(&exp.agent_id)?;
        match v.iter_mut().find(|e| e.id == exp.id) {
            Some(slot) => *slot = exp.clone(),
            None => v.push(exp.clone()),
        }
        self.put(EXPERIENCES, &exp.agent_id, &enc(&v)?)
    }

    /// Rewrite one experience's text (budget-checked). False if absent.
    pub fn update_experience(&self, agent_id: &str, exp_id: &str, text: &str) -> Result<bool> {
        let new_len = text.chars().count();
        self.experiences_check_budget(agent_id, Some(exp_id), new_len)?;
        let mut v = self.experiences_for_agent(agent_id)?;
        match v.iter_mut().find(|e| e.id == exp_id) {
            Some(slot) => {
                slot.text = text.to_string();
                slot.updated_at = Utc::now();
                self.put(EXPERIENCES, agent_id, &enc(&v)?)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Remove one experience. False if absent.
    pub fn delete_experience(&self, agent_id: &str, exp_id: &str) -> Result<bool> {
        let mut v = self.experiences_for_agent(agent_id)?;
        let before = v.len();
        v.retain(|e| e.id != exp_id);
        if v.len() == before {
            return Ok(false);
        }
        self.put(EXPERIENCES, agent_id, &enc(&v)?)?;
        Ok(true)
    }

    // ── runs ──
    pub fn put_run(&self, r: &Run) -> Result<()> {
        let bytes = enc(r)?;
        // single transaction-ish: write run, then token index
        self.put(RUNS, &r.id, &bytes)?;
        self.put(TOKEN_INDEX, &r.token_hash, r.id.as_bytes())?;
        Ok(())
    }
    pub fn get_run(&self, id: &str) -> Result<Option<Run>> {
        Ok(match self.get(RUNS, id)? {
            Some(b) => Some(dec(&b)?),
            None => None,
        })
    }
    pub fn run_id_for_token_hash(&self, hash: &str) -> Result<Option<String>> {
        Ok(match self.get(TOKEN_INDEX, hash)? {
            Some(b) => Some(String::from_utf8_lossy(&b).into_owned()),
            None => None,
        })
    }
    pub fn list_runs(&self) -> Result<Vec<Run>> {
        let mut v: Vec<Run> = self
            .list(RUNS)?
            .into_iter()
            .map(|(_, b)| dec::<Run>(&b))
            .collect::<Result<Vec<_>>>()?;
        v.sort_by(|a, b| a.started_at.cmp(&b.started_at));
        Ok(v)
    }
    pub fn runs_for_ticket(&self, ticket_id: &str) -> Result<Vec<Run>> {
        Ok(self.list_runs()?.into_iter().filter(|r| r.ticket_id == ticket_id).collect())
    }

    // ── events ──
    pub fn add_event(&self, e: &RunEvent) -> Result<()> {
        self.put(EVENTS, &e.id, &enc(e)?)
    }
    pub fn add_event_simple(&self, run_id: &str, message: impl Into<String>) -> Result<()> {
        self.add_event(&RunEvent {
            id: uuid::Uuid::new_v4().to_string(),
            run_id: run_id.to_string(),
            kind: factory_domain::RunEventKind::StepStarted,
            message: message.into(),
            timestamp: Utc::now(),
        })
    }
    pub fn events_for_run(&self, run_id: &str) -> Result<Vec<RunEvent>> {
        let mut v: Vec<RunEvent> = self
            .list(EVENTS)?
            .into_iter()
            .map(|(_, b)| dec::<RunEvent>(&b))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|e| e.run_id == run_id)
            .collect();
        v.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
        Ok(v)
    }
    pub fn events_for_ticket(&self, ticket_id: &str) -> Result<Vec<RunEvent>> {
        let run_ids: std::collections::HashSet<String> =
            self.runs_for_ticket(ticket_id)?.into_iter().map(|r| r.id).collect();
        let mut v: Vec<RunEvent> = self
            .list(EVENTS)?
            .into_iter()
            .map(|(_, b)| dec::<RunEvent>(&b))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|e| run_ids.contains(&e.run_id))
            .collect();
        v.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
        Ok(v)
    }

    // ── ticket chat ──
    /// Append one turn to a ticket's conversation (insertion order kept).
    pub fn append_chat(&self, msg: &ChatMessage) -> Result<()> {
        let mut v = self.chat_for_ticket(&msg.ticket_id)?;
        v.push(msg.clone());
        self.put(CHAT, &msg.ticket_id, &enc(&v)?)
    }
    /// Append many turns at once (seeding a ticket from a PM-chat grill).
    pub fn append_chat_many(&self, ticket_id: &str, msgs: &[ChatMessage]) -> Result<()> {
        if msgs.is_empty() {
            return Ok(());
        }
        let mut v = self.chat_for_ticket(ticket_id)?;
        v.extend(msgs.iter().cloned());
        self.put(CHAT, ticket_id, &enc(&v)?)
    }
    pub fn chat_for_ticket(&self, ticket_id: &str) -> Result<Vec<ChatMessage>> {
        Ok(match self.get(CHAT, ticket_id)? {
            Some(b) => dec(&b)?,
            None => Vec::new(),
        })
    }

    // ── permanent per-project PM log ──
    /// Append one turn to a project's PM log (insertion order kept).
    /// Completed turns persist in redb and survive restarts.
    pub fn append_pm_log(&self, msg: &PmLogMessage) -> Result<()> {
        let mut v = self.pm_log_for_project(&msg.project_id)?;
        v.push(msg.clone());
        self.put(PM_LOG, &msg.project_id, &enc(&v)?)
    }
    /// Append many turns at once (e.g. seeding a project's log).
    pub fn append_pm_log_many(&self, project_id: &str, msgs: &[PmLogMessage]) -> Result<()> {
        if msgs.is_empty() {
            return Ok(());
        }
        let mut v = self.pm_log_for_project(project_id)?;
        v.extend(msgs.iter().cloned());
        self.put(PM_LOG, project_id, &enc(&v)?)
    }
    pub fn pm_log_for_project(&self, project_id: &str) -> Result<Vec<PmLogMessage>> {
        Ok(match self.get(PM_LOG, project_id)? {
            Some(b) => dec(&b)?,
            None => Vec::new(),
        })
    }

    /// Hard-delete a ticket and everything scoped to it: the ticket row,
    /// its chat, designs (`{ticket}:{version}` keys), runs (+ handoffs +
    /// token-index entries), and events belonging to those runs. The
    /// caller handles on-disk artifacts (worktree, chat images).
    pub fn delete_ticket(&self, ticket_id: &str) -> Result<()> {
        let run_ids: Vec<String> = self
            .runs_for_ticket(ticket_id)?
            .into_iter()
            .map(|r| r.id)
            .collect();
        let run_set: std::collections::HashSet<&str> =
            run_ids.iter().map(|s| s.as_str()).collect();
        let mut event_keys = Vec::new();
        for (k, b) in self.list(EVENTS)? {
            if let Ok(e) = dec::<RunEvent>(&b) {
                if run_set.contains(e.run_id.as_str()) {
                    event_keys.push(k);
                }
            }
        }
        let mut token_keys = Vec::new();
        for (k, b) in self.list(TOKEN_INDEX)? {
            if run_set.contains(String::from_utf8_lossy(&b).as_ref()) {
                token_keys.push(k);
            }
        }
        let prefix = format!("{ticket_id}:");
        let mut design_keys = Vec::new();
        for (k, _) in self.list(DESIGNS)? {
            if k.starts_with(&prefix) {
                design_keys.push(k);
            }
        }
        for k in event_keys {
            self.delete(EVENTS, &k)?;
        }
        for k in token_keys {
            self.delete(TOKEN_INDEX, &k)?;
        }
        for id in &run_ids {
            self.delete(HANDOFFS, id)?;
            self.delete(RUNS, id)?;
        }
        for k in design_keys {
            self.delete(DESIGNS, &k)?;
        }
        self.delete(CHAT, ticket_id)?;
        self.delete(TICKETS, ticket_id)?;
        Ok(())
    }

    // ── prompt versions ──
    pub fn put_prompt(&self, p: &PromptVersion) -> Result<()> {
        self.put(PROMPTS, &p.id, &enc(p)?)
    }
    pub fn get_prompt(&self, id: &str) -> Result<Option<PromptVersion>> {
        Ok(match self.get(PROMPTS, id)? {
            Some(b) => Some(dec(&b)?),
            None => None,
        })
    }
    pub fn list_prompts(&self) -> Result<Vec<PromptVersion>> {
        let mut v: Vec<PromptVersion> = self
            .list(PROMPTS)?
            .into_iter()
            .map(|(_, b)| dec::<PromptVersion>(&b))
            .collect::<Result<Vec<_>>>()?;
        v.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(v)
    }
    /// Latest approved prompt content for a role (HR gate, spec §6).
    /// Role-level only (`agent_id` None) — per-agent overrides are
    /// resolved by `effective_prompt`.
    pub fn active_prompt(&self, role: &factory_domain::AgentRole) -> Result<Option<String>> {
        Ok(self
            .latest_approved_prompt(&|p| &p.agent_role == role && p.agent_id.is_none())?
            .map(|p| p.content))
    }

    /// The prompt a specific agent actually runs with: its own latest
    /// approved override if it has one, else the role-level prompt.
    pub fn effective_prompt(
        &self,
        agent_id: &str,
        role: &factory_domain::AgentRole,
    ) -> Result<Option<String>> {
        if let Some(p) = self.latest_approved_prompt(&|p| {
            p.agent_id.as_deref() == Some(agent_id) && &p.agent_role == role
        })? {
            return Ok(Some(p.content));
        }
        self.active_prompt(role)
    }

    fn latest_approved_prompt(
        &self,
        pred: &dyn Fn(&PromptVersion) -> bool,
    ) -> Result<Option<PromptVersion>> {
        let mut best: Option<PromptVersion> = None;
        for p in self.list_prompts()? {
            if pred(&p) && p.approved {
                let take = match (&best, &p.approved_at) {
                    (None, _) => true,
                    (Some(b), Some(at)) => b.approved_at.map(|bat| at >= &bat).unwrap_or(true),
                    _ => false,
                };
                if take {
                    best = Some(p);
                }
            }
        }
        Ok(best)
    }

    // ── account metadata (never keys) ──
    pub fn put_account(&self, a: &Account) -> Result<()> {
        self.put(ACCOUNTS, &a.id, &enc(a)?)
    }
    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        let mut v: Vec<Account> = self
            .list(ACCOUNTS)?
            .into_iter()
            .map(|(_, b)| dec::<Account>(&b))
            .collect::<Result<Vec<_>>>()?;
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }

    // ── usage ──
    pub fn add_usage(&self, u: &UsageRecord) -> Result<()> {
        self.put(USAGE, &uuid::Uuid::new_v4().to_string(), &enc(u)?)
    }
    pub fn list_usage(&self) -> Result<Vec<UsageRecord>> {
        let mut v: Vec<UsageRecord> = self
            .list(USAGE)?
            .into_iter()
            .map(|(_, b)| dec::<UsageRecord>(&b))
            .collect::<Result<Vec<_>>>()?;
        v.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
        Ok(v)
    }

    // ── handoffs (runId -> JSON {passed?, summary, criteria?}) ──
    pub fn put_handoff(&self, run_id: &str, value: &serde_json::Value) -> Result<()> {
        self.put(HANDOFFS, run_id, &enc(value)?)
    }
    pub fn get_handoff(&self, run_id: &str) -> Result<Option<serde_json::Value>> {
        Ok(match self.get(HANDOFFS, run_id)? {
            Some(b) => Some(dec(&b)?),
            None => None,
        })
    }

    pub fn delete_handoff(&self, key: &str) -> Result<()> {
        self.delete(HANDOFFS, key)
    }

    /// Handoff keys starting with `prefix` (e.g. a project's git-import
    /// state lives under `gitimport:{id}` and `gitimport:{id}:{scope}`).
    pub fn handoff_keys(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self
            .list(HANDOFFS)?
            .into_iter()
            .map(|(k, _)| k)
            .filter(|k| k.starts_with(prefix))
            .collect())
    }

    pub fn delete_run_artifacts(&self, _run_id: &str) -> Result<()> {
        Ok(())
    }

    pub fn touch_ticket(&self, id: &str) -> Result<Option<Ticket>> {
        match self.get_ticket(id)? {
            Some(mut t) => {
                t.updated_at = Utc::now();
                self.put_ticket(&t)?;
                Ok(Some(t))
            }
            None => Ok(None),
        }
    }

    pub fn ticket_created_at(&self, id: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(self.get_ticket(id)?.map(|t| t.created_at))
    }

    // ── releases (deployments) ──
    pub fn put_release(&self, r: &Release) -> Result<()> {
        self.put(RELEASES, &r.id, &enc(r)?)
    }
    pub fn get_release(&self, id: &str) -> Result<Option<Release>> {
        Ok(match self.get(RELEASES, id)? {
            Some(b) => Some(dec(&b)?),
            None => None,
        })
    }
    pub fn list_releases(&self) -> Result<Vec<Release>> {
        let mut out: Vec<Release> = self
            .list(RELEASES)?
            .into_iter()
            .map(|(_, b)| dec(&b))
            .collect::<Result<Vec<_>>>()?;
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(out)
    }
    pub fn delete_release(&self, id: &str) -> Result<()> {
        self.delete(RELEASES, id)
    }

    #[allow(dead_code)]
    fn _unused(&self) {
        let _ = self.delete(RUNS, "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_domain::Priority;

    fn tmp_db() -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("factory-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("test.redb");
        let store = Store::open(&path).unwrap();
        (path, store)
    }

    #[test]
    fn ticket_round_trip() {
        let (path, store) = tmp_db();
        let mut t = Ticket::new("t-1", "fix bug", "p1", 5, Priority::High);
        t.acceptance_criteria = vec!["a".into(), "b".into()];
        store.put_ticket(&t).unwrap();
        let got = store.get_ticket("t-1").unwrap().unwrap();
        assert_eq!(got, t);
        assert_eq!(store.list_tickets().unwrap().len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn token_index_round_trip() {
        let (path, store) = tmp_db();
        let run = Run {
            id: "r1".into(),
            ticket_id: "t1".into(),
            role: factory_domain::AgentRole::Dev,
            agent_id: "a1".into(),
            token_hash: "hash123".into(),
            status: factory_domain::RunStatus::Running,
            steps: 0,
            input_tokens: 0,
            output_tokens: 0,
            cost: 0.0,
            started_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.put_run(&run).unwrap();
        assert_eq!(store.run_id_for_token_hash("hash123").unwrap(), Some("r1".into()));
        assert_eq!(store.get_run("r1").unwrap().unwrap().ticket_id, "t1");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn design_versions_and_events() {
        let (path, store) = tmp_db();
        for v in [1u32, 2] {
            store
                .put_design(&Design {
                    version: v,
                    ticket_id: "t1".into(),
                    kind: factory_domain::DesignKind::Full,
                    summary: format!("v{v}"),
                    decisions: vec![],
                    api_notes: String::new(),
                    visual_mock: None,
                    created_at: Utc::now(),
                })
                .unwrap();
        }
        assert_eq!(store.latest_design("t1").unwrap().unwrap().version, 2);
        store
            .add_event_simple("r1", "hello")
            .unwrap();
        assert_eq!(store.events_for_run("r1").unwrap().len(), 1);
        let _ = std::fs::remove_file(&path);
    }
}
