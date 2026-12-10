//! Permanent per-project PM-chat log (`/pm`).
//!
//! One conversation per project, persisted in redb via
//! [`crate::store::Store::append_pm_log`]: human turns, PM grill
//! questions/answers/decisions, and `TicketCreated` notices linking
//! back to the board ticket. Unfinished grill *drafts* stay ephemeral
//! (in-memory `PmDraft`), but every completed turn appended through
//! this module survives restarts.
//! Template/heuristic PM only — no model calls here.

use factory_domain::{PmLogKind, PmLogMessage};
use uuid::Uuid;

use crate::state::ChatTurn;
use crate::store::Store;

/// Display author for the human (ticket-chat convention).
pub const HUMAN_AUTHOR: &str = "You";
/// Display author for the PM.
pub const PM_AUTHOR: &str = "PM";

fn base(project_id: &str, author: &str, kind: PmLogKind, text: String) -> PmLogMessage {
    PmLogMessage {
        id: Uuid::new_v4().to_string(),
        project_id: project_id.to_string(),
        author: author.to_string(),
        kind,
        text,
        ticket_id: None,
        question_id: None,
        image_id: None,
        image_mime: None,
        timestamp: chrono::Utc::now(),
    }
}

/// An ordinary human/PM turn.
pub fn message(project_id: &str, author: &str, text: impl Into<String>) -> PmLogMessage {
    base(project_id, author, PmLogKind::Message, text.into())
}

/// A grill turn tied to a frontier question (e.g. `q-criteria`).
pub fn question_turn(
    project_id: &str,
    author: &str,
    text: impl Into<String>,
    question_id: &str,
) -> PmLogMessage {
    let mut m = base(project_id, author, PmLogKind::Message, text.into());
    m.question_id = Some(question_id.to_string());
    m
}

/// The handoff notice posted when a grilled draft becomes a ticket.
pub fn ticket_created(project_id: &str, ticket_id: &str, ticket_title: &str) -> PmLogMessage {
    let mut m = base(
        project_id,
        PM_AUTHOR,
        PmLogKind::TicketCreated,
        format!("Created ticket “{ticket_title}” — it is on the board now."),
    );
    m.ticket_id = Some(ticket_id.to_string());
    m
}

/// Append one completed turn (best-effort is caller's problem to log;
/// store failures are returned, never swallowed silently here).
pub fn append(store: &Store, msg: &PmLogMessage) -> Result<(), String> {
    store
        .append_pm_log(msg)
        .map_err(|e| format!("persisting PM log turn: {e}"))
}

/// Append a batch of completed turns in order.
pub fn append_many(store: &Store, msgs: &[PmLogMessage]) -> Result<(), String> {
    if msgs.is_empty() {
        return Ok(());
    }
    store
        .append_pm_log_many(&msgs[0].project_id, msgs)
        .map_err(|e| format!("persisting PM log turns: {e}"))
}

/// Map an in-memory grill-draft history turn to its log author/text.
pub fn turn_parts(turn: &ChatTurn) -> (&'static str, &str) {
    match turn {
        ChatTurn::Pm(text) => (PM_AUTHOR, text.as_str()),
        ChatTurn::You(text) => (HUMAN_AUTHOR, text.as_str()),
        ChatTurn::YouImage { text, .. } => (HUMAN_AUTHOR, text.as_str()),
    }
}

/// Convert a whole draft history to log turns (used at finalisation to
/// back-fill any turns that were not appended turn-by-turn).
pub fn history_turns(project_id: &str, history: &[ChatTurn]) -> Vec<PmLogMessage> {
    history
        .iter()
        .map(|t| {
            let (author, text) = turn_parts(t);
            message(project_id, author, text)
        })
        .collect()
}

/// The persisted log for a project (empty when nothing logged yet).
pub fn log_for_project(store: &Store, project_id: &str) -> Vec<PmLogMessage> {
    store.pm_log_for_project(project_id).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir()
            .join(format!("factory-pm-log-{tag}-{}", Uuid::new_v4()))
            .join("test.redb")
    }

    #[test]
    fn pm_log_survives_reopen() {
        // Criterion 1: turns persist in redb across a restart (reopen).
        let path = tmp_path("restart");
        {
            let store = Store::open(&path).unwrap();
            append(&store, &message("proj-a", HUMAN_AUTHOR, "Fix the login bug")).unwrap();
            append(
                &store,
                &question_turn("proj-a", PM_AUTHOR, "How will we know it is done?", "q-criteria"),
            )
            .unwrap();
            append(&store, &message("proj-a", HUMAN_AUTHOR, "Login succeeds with a valid password")).unwrap();
            append(&store, &ticket_created("proj-a", "t-42", "Fix the login bug")).unwrap();
            // A different project's log stays separate.
            append(&store, &message("proj-b", HUMAN_AUTHOR, "Other project turn")).unwrap();
            assert_eq!(log_for_project(&store, "proj-a").len(), 4);
        }
        // Simulated restart: fresh Store handle on the same file.
        let store = Store::open(&path).unwrap();
        let log = log_for_project(&store, "proj-a");
        assert_eq!(log.len(), 4);
        assert_eq!(log[0].author, "You");
        assert_eq!(log[0].text, "Fix the login bug");
        assert_eq!(log[1].author, "PM");
        assert_eq!(log[1].question_id.as_deref(), Some("q-criteria"));
        assert_eq!(log[2].author, "You");
        assert_eq!(log[3].kind, PmLogKind::TicketCreated);
        assert_eq!(log[3].ticket_id.as_deref(), Some("t-42"));
        assert_eq!(log_for_project(&store, "proj-b").len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn history_turns_map_authors() {
        let turns = history_turns(
            "p1",
            &[
                ChatTurn::Pm("estimate".into()),
                ChatTurn::You("ok".into()),
            ],
        );
        assert_eq!(turns.iter().map(|m| m.author.as_str()).collect::<Vec<_>>(), vec!["PM", "You"]);
        assert!(turns.iter().all(|m| m.kind == PmLogKind::Message));
    }

}
