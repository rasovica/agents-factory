//! PM agent — host-side orchestrator service (spec §4).
//!
//! No container, no filesystem: it grills the human in the ticket page with
//! frontier questions and recommended answers, one round at a time,
//! updating the draft live. It may hand off only when its checklist is met —
//! or when the PM itself approves a skip: the human makes their case in
//! chat and the PM decides whether the ticket may be created with missing
//! detail (waived checklist items are recorded on the ticket). The human
//! can never bypass the PM.
//! It classifies design need *with human confirmation*:
//!   UI/visual           -> full Designer
//!   complex backend     -> lightweight technical-spec Designer
//!   simple backend/bug  -> Designer skipped

use serde::{Deserialize, Serialize};

use factory_domain::{DesignKind, Ticket};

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

#[cfg(test)]
mod tests {
    use super::*;
    use factory_domain::{Priority, Size};

    fn draft() -> Ticket {
        Ticket::new("t-1", "Add export button", "proj-a", Size::M, Priority::Normal)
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
    fn short_criterion_is_not_testable() {
        let mut t = draft();
        apply_answer(&mut t, "q-criteria", "ok").unwrap();
        apply_answer(&mut t, "q-constraints", "none").unwrap();
        assert!(!t.can_handoff());
    }
}
