//! Shared domain model for agent-factory.
//! Plain serde data types shared between every crate. Stored in redb,
//! exchanged over the REST API and used by the orchestrator, router,
//! agent and CLI.

pub mod model;
pub mod stage;
pub mod budget;
pub mod loopdetect;
pub mod secrets;

pub use model::*;
pub use stage::*;
pub use budget::*;
pub use loopdetect::*;
pub use secrets::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_new_starts_in_intake() {
        let t = Ticket::new("t-1", "fix bug", "proj-a", Size::M, Priority::Normal);
        assert_eq!(t.stage, Stage::Intake);
        assert!(!t.can_handoff());
    }

    #[test]
    fn can_handoff_requires_checklist() {
        let mut t = Ticket::new("t-1", "fix bug", "proj-a", Size::M, Priority::Normal);
        t.acceptance_criteria.push("build passes".into());
        t.constraints = "no breaking changes".into();
        assert!(!t.can_handoff());
        t.pm_checklist_met = true;
        assert!(t.can_handoff());
    }

    #[test]
    fn budget_for_size_differs() {
        let s = BudgetConfig::for_size(Size::S);
        let l = BudgetConfig::for_size(Size::L);
        assert!(l.default_steps > s.default_steps);
        assert!(l.default_tokens > s.default_tokens);
        assert!(l.max_fix_rounds >= s.max_fix_rounds);
    }
}
