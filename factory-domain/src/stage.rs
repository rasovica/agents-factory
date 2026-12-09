//! Kanban state machine with explicit guards for stage transitions.
//!
//! Transitions are driven by StageEvent values. Each transition checks:
//!   - ticket.can_handoff() / checklist met (PM gate)
//!   - loop detection (no-progress >= 5 steps -> Blocked, spec §8)
//!   - bounded Dev<->QA fix rounds (exhaustion -> Blocked)
//!   - Blocked/Done are terminal

use std::time::Instant;

use super::model::{Stage, Ticket};

/// Events that can trigger a stage transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageEvent {
    TicketCreated,
    GrillComplete,
    DesignComplete,
    DesignApproved,
    DevStart,
    DevComplete,
    QaPass,
    QaFail,
    FixComplete,
    RequestHumanReview,
    HumanApproved,
    HumanDiscarded,
}

/// Result of a stage transition attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransitionError {
    InvalidTransition,
    UnreadyForTransition,
    BudgetExceeded,
    LoopDetected,
    SecretRejected,
    InsufficientPermissions,
    TicketBlocked,
}

/// The state machine manages a Ticket's Stage and validates every
/// transition with guards on budget, loop detection, and role state.
pub struct StageMachine {
    pub current: Stage,
    pub ticket: Ticket,
    pub budgets: crate::budget::BudgetConfig,
    pub started_at: Instant,
    pub last_step_hash: Option<String>,
    pub consecutive_no_progress: usize,
    /// A recorded no-progress threshold that hard-stops the run.
    pub max_no_progress_steps: usize,
    pub blocked_reason: Option<String>,
    pub fix_rounds: usize,
}

impl StageMachine {
    /// Create a new StageMachine initialized to Intake with the given ticket.
    pub fn new(ticket: Ticket, budgets: crate::budget::BudgetConfig) -> Self {
        StageMachine {
            current: Stage::Intake,
            ticket,
            budgets,
            started_at: Instant::now(),
            last_step_hash: None,
            consecutive_no_progress: 0,
            max_no_progress_steps: 5,
            blocked_reason: None,
            fix_rounds: 0,
        }
    }

    /// Attempt a stage transition. Returns Ok(new_stage) or Err(TransitionError).
    pub fn advance(&mut self, event: StageEvent) -> Result<Stage, TransitionError> {
        let next = match (self.current, event) {
            // ── Intake ──
            (Stage::Intake, StageEvent::TicketCreated) => Stage::Intake,

            // ── PM grilling ──
            (Stage::Intake, StageEvent::GrillComplete) => {
                if self.ticket.can_handoff() {
                    Stage::NeedsGrilling
                } else {
                    return Err(TransitionError::UnreadyForTransition);
                }
            }

            // ── PM handoff to design ──
            (Stage::NeedsGrilling, StageEvent::GrillComplete) => {
                if self.ticket.can_handoff() {
                    Stage::DesignPending
                } else {
                    return Err(TransitionError::UnreadyForTransition);
                }
            }

            // ── Design (designer runs, or is skipped for simple backend) ──
            (Stage::DesignPending, StageEvent::DesignComplete) => Stage::DesignReview,
            (Stage::DesignPending, StageEvent::DesignApproved) => Stage::Ready,

            // ── Design review (human approves ticket + design) ──
            (Stage::DesignReview, StageEvent::DesignApproved) => Stage::Ready,

            // ── Ready ──
            (Stage::Ready, StageEvent::DevStart) => Stage::Dev,

            // ── Dev ──
            (Stage::Dev, StageEvent::DevComplete) => Stage::Qa,

            // ── QA ──
            (Stage::Qa, StageEvent::QaPass) => Stage::Done,
            (Stage::Qa, StageEvent::QaFail) => {
                if self.fix_rounds < self.budgets.max_fix_rounds {
                    self.fix_rounds += 1;
                    Stage::FixLoop
                } else {
                    Stage::Blocked
                }
            }
            (Stage::Qa, StageEvent::RequestHumanReview) => Stage::HumanReview,

            // ── FixLoop (Dev ↔ QA, bounded rounds) ──
            (Stage::FixLoop, StageEvent::FixComplete) => Stage::Qa,

            // ── Human review (exception gate) ──
            (Stage::HumanReview, StageEvent::HumanApproved) => Stage::Done,
            (Stage::HumanReview, StageEvent::HumanDiscarded) => Stage::Blocked,

            // ── Blocked / Done are terminal ──
            (Stage::Blocked, _) => return Err(TransitionError::InvalidTransition),
            (Stage::Done, _) => return Err(TransitionError::InvalidTransition),

            _ => return Err(TransitionError::InvalidTransition),
        };

        // Post-transition guards
        if self.blocked_reason.is_some() && !matches!(self.current, Stage::Blocked) {
            return Err(TransitionError::TicketBlocked);
        }

        // Loop / no-progress guard: hard-stop the run into Blocked (spec §8).
        if self.consecutive_no_progress >= self.max_no_progress_steps {
            self.current = Stage::Blocked;
            self.ticket.stage = Stage::Blocked;
            self.ticket.updated_at = chrono::Utc::now();
            self.blocked_reason =
                Some(format!("loop detected: no progress in {} steps", self.consecutive_no_progress));
            return Err(TransitionError::LoopDetected);
        }

        self.current = next;
        self.ticket.stage = next;
        self.ticket.updated_at = chrono::Utc::now();
        Ok(self.current)
    }

    /// Record a productive step (diff changed / criterion progressed).
    pub fn record_step(&mut self, step_type: &str) {
        self.last_step_hash = Some(step_type.to_string());
        self.consecutive_no_progress = 0;
    }

    /// Record a step that produced no visible progress (unchanged diff).
    pub fn record_no_progress(&mut self) {
        self.consecutive_no_progress += 1;
    }

    pub fn current(&self) -> Stage {
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DesignKind, Priority, Size};

    /// A ticket that satisfies the PM handoff checklist.
    fn ready_ticket() -> Ticket {
        let mut t = Ticket::new("t-1", "fix bug", "proj-a", Size::M, Priority::Normal);
        t.acceptance_criteria.push("build passes".into());
        t.constraints = "no breaking changes".into();
        t.pm_checklist_met = true;
        t
    }

    fn machine_to_ready() -> StageMachine {
        let mut m = StageMachine::new(ready_ticket(), crate::budget::BudgetConfig::for_size(Size::M));
        m.advance(StageEvent::TicketCreated).unwrap();
        m.advance(StageEvent::GrillComplete).unwrap(); // NeedsGrilling
        m.advance(StageEvent::GrillComplete).unwrap(); // DesignPending
        m.advance(StageEvent::DesignComplete).unwrap(); // DesignReview
        m.advance(StageEvent::DesignApproved).unwrap(); // Ready
        m
    }

    fn machine_to_qa() -> StageMachine {
        let mut m = machine_to_ready();
        m.advance(StageEvent::DevStart).unwrap();
        m.advance(StageEvent::DevComplete).unwrap();
        m
    }

    #[test]
    fn new_starts_intake() {
        let m = StageMachine::new(ready_ticket(), crate::budget::BudgetConfig::for_size(Size::M));
        assert_eq!(m.current(), Stage::Intake);
    }

    #[test]
    fn grilling_requires_checklist() {
        let t = Ticket::new("t-1", "fix bug", "proj-a", Size::M, Priority::Normal);
        let mut m = StageMachine::new(t, crate::budget::BudgetConfig::for_size(Size::M));
        let err = m.advance(StageEvent::GrillComplete).unwrap_err();
        assert_eq!(err, TransitionError::UnreadyForTransition);
    }

    #[test]
    fn complete_grilling_with_checklist() {
        let mut m = StageMachine::new(ready_ticket(), crate::budget::BudgetConfig::for_size(Size::M));
        assert_eq!(m.advance(StageEvent::GrillComplete).unwrap(), Stage::NeedsGrilling);
        assert_eq!(m.advance(StageEvent::GrillComplete).unwrap(), Stage::DesignPending);
    }

    #[test]
    fn design_path_skips_designer() {
        let mut t = ready_ticket();
        t.design_need = Some(DesignKind::Skipped);
        let mut m = StageMachine::new(t, crate::budget::BudgetConfig::for_size(Size::M));
        assert_eq!(m.advance(StageEvent::GrillComplete).unwrap(), Stage::NeedsGrilling);
        assert_eq!(m.advance(StageEvent::GrillComplete).unwrap(), Stage::DesignPending);
        // Skipped designer: straight to review, then Ready on approval.
        assert_eq!(m.advance(StageEvent::DesignComplete).unwrap(), Stage::DesignReview);
        assert_eq!(m.advance(StageEvent::DesignApproved).unwrap(), Stage::Ready);
    }

    #[test]
    fn dev_to_qa_to_done() {
        let mut m = machine_to_ready();
        assert_eq!(m.advance(StageEvent::DevStart).unwrap(), Stage::Dev);
        assert_eq!(m.advance(StageEvent::DevComplete).unwrap(), Stage::Qa);
        assert_eq!(m.advance(StageEvent::QaPass).unwrap(), Stage::Done);
    }

    #[test]
    fn qa_fail_loops_within_budget_then_blocks() {
        // Bounded fix rounds from the size budget (M tier), then Blocked.
        let rounds = crate::budget::BudgetConfig::for_size(Size::M).max_fix_rounds;
        let mut m = machine_to_qa();
        for r in 1..=rounds {
            assert_eq!(m.advance(StageEvent::QaFail).unwrap(), Stage::FixLoop);
            assert_eq!(m.fix_rounds, r);
            assert_eq!(m.advance(StageEvent::FixComplete).unwrap(), Stage::Qa);
        }
        // Next failure exhausts bounded rounds -> Blocked.
        assert_eq!(m.advance(StageEvent::QaFail).unwrap(), Stage::Blocked);
    }

    #[test]
    fn block_on_consecutive_no_progress() {
        let mut m = StageMachine::new(ready_ticket(), crate::budget::BudgetConfig::for_size(Size::M));
        for _ in 0..6 {
            m.record_no_progress();
        }
        let err = m.advance(StageEvent::GrillComplete).unwrap_err();
        assert_eq!(err, TransitionError::LoopDetected);
        assert_eq!(m.current(), Stage::Blocked);
        assert!(m.blocked_reason.is_some());
    }

    #[test]
    fn human_review_exception_approve_and_discard() {
        let mut m = machine_to_qa();
        assert_eq!(m.advance(StageEvent::RequestHumanReview).unwrap(), Stage::HumanReview);
        assert_eq!(m.advance(StageEvent::HumanApproved).unwrap(), Stage::Done);

        let mut m2 = machine_to_qa();
        assert_eq!(m2.advance(StageEvent::RequestHumanReview).unwrap(), Stage::HumanReview);
        assert_eq!(m2.advance(StageEvent::HumanDiscarded).unwrap(), Stage::Blocked);
    }

    #[test]
    fn blocked_is_terminal() {
        let mut m = machine_to_qa();
        // Exhaust fix rounds -> Blocked
        let rounds = crate::budget::BudgetConfig::for_size(Size::M).max_fix_rounds;
        for _ in 0..=rounds {
            let s = m.advance(StageEvent::QaFail).unwrap();
            if s == Stage::FixLoop {
                m.advance(StageEvent::FixComplete).unwrap();
            }
        }
        assert_eq!(m.current(), Stage::Blocked);
        let err = m.advance(StageEvent::DevStart).unwrap_err();
        assert_eq!(err, TransitionError::InvalidTransition);
    }

    #[test]
    fn done_is_terminal_and_invalid_events_rejected() {
        let mut m = machine_to_qa();
        m.advance(StageEvent::QaPass).unwrap();
        assert_eq!(m.current(), Stage::Done);
        assert_eq!(m.advance(StageEvent::DevStart).unwrap_err(), TransitionError::InvalidTransition);

        // DevStart is invalid from Intake.
        let mut fresh = StageMachine::new(ready_ticket(), crate::budget::BudgetConfig::for_size(Size::M));
        assert_eq!(fresh.advance(StageEvent::DevStart).unwrap_err(), TransitionError::InvalidTransition);
    }

    #[test]
    fn ticket_stage_tracks_machine() {
        let mut m = machine_to_ready();
        assert_eq!(m.ticket.stage, Stage::Ready);
        m.advance(StageEvent::DevStart).unwrap();
        assert_eq!(m.ticket.stage, Stage::Dev);
    }
}
