//! HR subsystem (spec §6): scorecards, deterministic best-fit assignment,
//! and versioned prompt proposals that take effect only on human approval.

use chrono::Utc;

use factory_domain::{Agent, AgentRole, PromptVersion, Scorecard, Size, Ticket};

pub struct Assignment {
    pub agent_id: String,
    pub exploration: bool,
    pub reason: String,
}

fn stack_match(agent: &Agent, stack: &str) -> f64 {
    if agent.stack_fit.iter().any(|s| s.eq_ignore_ascii_case(stack)) {
        1.0
    } else if agent.stack_fit.is_empty() {
        0.3
    } else {
        0.0
    }
}

pub fn score(agent: &Agent, stack: &str) -> f64 {
    2.0 * agent.score.qa_pass_rate
        + stack_match(agent, stack)
        - ((agent.score.tokens_per_success / 1_000_000.0).min(1.0) * 0.5)
        - (agent.score.loop_incidents as f64 * 0.2)
}

/// Deterministic best-fit assignment from scorecards.
/// Occasional exploration on small tickets (stable hash of ticket id):
/// picks the least-tried active agent (lowest QA pass rate) so unproven
/// agents still get measured runs.
pub fn best_fit(
    agents: &[Agent],
    ticket: &Ticket,
    stack: &str,
    exclude_id: Option<&str>,
) -> Option<Assignment> {
    let mut candidates: Vec<&Agent> = agents
        .iter()
        .filter(|a| a.active && a.project_id == ticket.project_id)
        .filter(|a| exclude_id.map(|id| a.id != id).unwrap_or(true))
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let explore = ticket.size == Size::S && hash_str(&ticket.id) % 10 == 0;
    if explore && candidates.len() > 1 {
        candidates.sort_by(|a, b| {
            a.score
                .qa_pass_rate
                .partial_cmp(&b.score.qa_pass_rate)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let pick = candidates[0];
        return Some(Assignment {
            agent_id: pick.id.clone(),
            exploration: true,
            reason: "exploration: least-tried agent on a small ticket".into(),
        });
    }

    candidates.sort_by(|a, b| {
        score(b, stack)
            .partial_cmp(&score(a, stack))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    let pick = candidates[0];
    Some(Assignment {
        agent_id: pick.id.clone(),
        exploration: false,
        reason: format!("best fit (score {:.2})", score(pick, stack)),
    })
}

fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Update a scorecard after a run (EMA so recent performance matters).
pub fn update_scorecard(score: &Scorecard, qa_passed: bool, tokens_used: u64, loop_incident: bool) -> Scorecard {
    let alpha = 0.25;
    let outcome = if qa_passed { 1.0 } else { 0.0 };
    let new_rate = score.qa_pass_rate + (outcome - score.qa_pass_rate) * alpha;
    let tokens_per_success = if qa_passed && tokens_used > 0 {
        if score.tokens_per_success <= 0.0 {
            tokens_used as f64
        } else {
            score.tokens_per_success + (tokens_used as f64 - score.tokens_per_success) * alpha
        }
    } else {
        score.tokens_per_success
    };
    Scorecard {
        qa_pass_rate: new_rate.clamp(0.0, 1.0),
        tokens_per_success,
        loop_incidents: score.loop_incidents + if loop_incident { 1 } else { 0 },
    }
}

/// HR proposal: a versioned prompt/persona rewrite. Stored unapproved;
/// takes effect only after human approval (see store::active_prompt).
pub fn propose_prompt(role: AgentRole, content: impl Into<String>, rationale: impl Into<String>) -> PromptVersion {
    let _ = rationale.into();
    PromptVersion {
        id: uuid::Uuid::new_v4().to_string(),
        agent_role: role,
        content: content.into(),
        approved: false,
        approved_at: None,
        created_at: Utc::now(),
        // HR proposals are role-level (they take effect for the role
        // after approval); per-agent overrides come from the agent
        // page or the PM.
        agent_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_domain::Priority;

    fn agent(id: &str, rate: f64, stack: &[&str]) -> Agent {
        Agent {
            id: id.into(),
            name: id.into(),
            role: AgentRole::Dev,
            project_id: "p1".into(),
            active: true,
            tools: vec![],
            stack_fit: stack.iter().map(|s| s.to_string()).collect(),
            skills: vec![],
            score: Scorecard { qa_pass_rate: rate, tokens_per_success: 0.0, loop_incidents: 0 },
        }
    }

    fn ticket(id: &str, size: Size) -> Ticket {
        Ticket::new(id, "work", "p1", size, Priority::Normal)
    }

    #[test]
    fn best_fit_picks_highest_score() {
        let agents = vec![agent("weak", 0.2, &["rust"]), agent("strong", 0.9, &["rust"])];
        let a = best_fit(&agents, &ticket("t-1", Size::M), "rust", None).unwrap();
        assert_eq!(a.agent_id, "strong");
        assert!(!a.exploration);
    }

    #[test]
    fn best_fit_excludes_given_agent() {
        let agents = vec![agent("a", 0.9, &[]), agent("b", 0.5, &[])];
        let pick = best_fit(&agents, &ticket("t-2", Size::M), "rust", Some("a")).unwrap();
        assert_eq!(pick.agent_id, "b");
    }

    #[test]
    fn best_fit_none_when_no_candidates() {
        assert!(best_fit(&[], &ticket("t-3", Size::M), "rust", None).is_none());
        let mut inactive = agent("x", 1.0, &[]);
        inactive.active = false;
        assert!(best_fit(&[inactive], &ticket("t-3", Size::M), "rust", None).is_none());
    }

    #[test]
    fn scorecard_moves_toward_outcome() {
        let s = Scorecard { qa_pass_rate: 0.5, tokens_per_success: 0.0, loop_incidents: 0 };
        let after_pass = update_scorecard(&s, true, 1000, false);
        assert!(after_pass.qa_pass_rate > 0.5);
        assert_eq!(after_pass.tokens_per_success, 1000.0);
        let after_fail = update_scorecard(&s, false, 500, true);
        assert!(after_fail.qa_pass_rate < 0.5);
        assert_eq!(after_fail.loop_incidents, 1);
    }

    #[test]
    fn stack_fit_breaks_ties() {
        let a = agent("generic", 0.5, &[]);
        let b = agent("rusty", 0.5, &["rust"]);
        let pick = best_fit(&[a, b], &ticket("t-9", Size::M), "rust", None).unwrap();
        assert_eq!(pick.agent_id, "rusty");
    }
}
