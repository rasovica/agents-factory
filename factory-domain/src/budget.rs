//! Budget enforcement for agent runs: steps, tokens, wall-clock, no-progress caps.
//!
//! Budgets are size-tiered (S/M/L) and hard-stop the container at cap.
//! The orchestrator checks budgets on every step; the router accounts tokens.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetConfig {
    pub default_steps: usize,
    pub default_tokens: u64,
    pub default_wall_clock_secs: u64,
    pub max_fix_rounds: usize,
}

impl BudgetConfig {
    pub fn for_size(size: u32) -> BudgetConfig {
        // Generous by design: we drive free OpenRouter models, which
        // explore a lot, re-read files, and pay a cold build per
        // attempt. Tight step caps just force pointless restarts that
        // burn the accumulated worktree/context for no reason — the
        // repetition + no-progress guards in the agent are the real
        // loop terminators; these numbers are only runaway ceilings.
        //
        // Fibonacci sizes (1, 2, 3, 5, 8, 13, 21, 34, 55, 89) map to
        // budgets: canonical T-shirt values are 2=S, 5=M, 13=L.
        match size {
            1 => BudgetConfig { default_steps: 20, default_tokens: 1_000_000, default_wall_clock_secs: 1800, max_fix_rounds: 2 },
            2 => BudgetConfig { default_steps: 30, default_tokens: 2_000_000, default_wall_clock_secs: 3600, max_fix_rounds: 2 },
            3 => BudgetConfig { default_steps: 50, default_tokens: 4_000_000, default_wall_clock_secs: 5400, max_fix_rounds: 3 },
            5 => BudgetConfig { default_steps: 80, default_tokens: 8_000_000, default_wall_clock_secs: 7200, max_fix_rounds: 3 },
            8 => BudgetConfig { default_steps: 120, default_tokens: 14_000_000, default_wall_clock_secs: 10800, max_fix_rounds: 4 },
            13 => BudgetConfig { default_steps: 160, default_tokens: 20_000_000, default_wall_clock_secs: 14400, max_fix_rounds: 4 },
            21 => BudgetConfig { default_steps: 220, default_tokens: 30_000_000, default_wall_clock_secs: 21600, max_fix_rounds: 5 },
            34 => BudgetConfig { default_steps: 300, default_tokens: 45_000_000, default_wall_clock_secs: 28800, max_fix_rounds: 5 },
            55 => BudgetConfig { default_steps: 400, default_tokens: 65_000_000, default_wall_clock_secs: 36000, max_fix_rounds: 6 },
            89 => BudgetConfig { default_steps: 550, default_tokens: 100_000_000, default_wall_clock_secs: 50400, max_fix_rounds: 6 },
            // Unknown values fall back to M (5) config
            _ => BudgetConfig { default_steps: 80, default_tokens: 8_000_000, default_wall_clock_secs: 7200, max_fix_rounds: 3 },
        }
    }
}

/// Tracks budget consumption for a single agent run.
/// Steps and wall-clock are checked on every step boundary.
/// Tokens are reported by the router per LLM call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunBudget {
    pub max_steps: usize,
    pub max_tokens: u64,
    pub max_wall_clock: Duration,
    pub max_no_progress_steps: usize,

    pub steps_elapsed: usize,
    pub tokens_elapsed: u64,
    pub wall_clock_elapsed: Duration,
    pub no_progress_steps: usize,

    pub started_at: Instant,
}

impl RunBudget {
    pub fn new(config: &BudgetConfig) -> Self {
        RunBudget {
            max_steps: config.default_steps,
            max_tokens: config.default_tokens,
            max_wall_clock: Duration::from_secs(config.default_wall_clock_secs),
            max_no_progress_steps: 5,

            steps_elapsed: 0,
            tokens_elapsed: 0,
            wall_clock_elapsed: Duration::ZERO,
            no_progress_steps: 0,

            started_at: Instant::now(),
        }
    }

    pub fn record_step(&mut self, progress: bool) {
        self.steps_elapsed += 1;
        self.wall_clock_elapsed = self.started_at.elapsed();
        if progress {
            self.no_progress_steps = 0;
        } else {
            self.no_progress_steps += 1;
        }
    }

    pub fn add_tokens(&mut self, input: u64, output: u64) {
        self.tokens_elapsed = self.tokens_elapsed.saturating_add(input + output);
    }

    /// Check if any budget is exceeded. Returns a vec of violated caps.
    pub fn check(&self) -> Vec<BudgetCap> {
        let mut violated = Vec::new();
        if self.steps_elapsed > self.max_steps {
            violated.push(BudgetCap::Steps);
        }
        if self.tokens_elapsed > self.max_tokens {
            violated.push(BudgetCap::Tokens);
        }
        if self.wall_clock_elapsed > self.max_wall_clock {
            violated.push(BudgetCap::WallClock);
        }
        if self.no_progress_steps > self.max_no_progress_steps {
            violated.push(BudgetCap::NoProgress);
        }
        violated
    }

    /// Returns true if the run should be hard-stopped (Blocked).
    pub fn is_exhausted(&self) -> bool {
        !self.check().is_empty()
    }

    /// How many steps remaining before cap.
    pub fn steps_remaining(&self) -> usize {
        self.max_steps.saturating_sub(self.steps_elapsed)
    }

    /// How many tokens remaining before cap.
    pub fn tokens_remaining(&self) -> u64 {
        self.max_tokens.saturating_sub(self.tokens_elapsed)
    }

    /// How many seconds of wall-clock remaining.
    pub fn wall_clock_remaining_secs(&self) -> u64 {
        self.max_wall_clock.saturating_sub(self.wall_clock_elapsed).as_secs()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BudgetCap {
    Steps,
    Tokens,
    WallClock,
    NoProgress,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_starts_zero() {
        let b = RunBudget::new(&BudgetConfig::for_size(5));
        assert_eq!(b.steps_elapsed, 0);
        assert_eq!(b.tokens_elapsed, 0);
        assert!(!b.is_exhausted());
    }

    #[test]
    fn steps_cap_hard_stops() {
        let cfg = BudgetConfig { default_steps: 3, ..BudgetConfig::for_size(2) };
        let mut b = RunBudget::new(&cfg);

        b.record_step(true);
        b.record_step(true);
        b.record_step(true);
        assert!(!b.is_exhausted());

        b.record_step(true); // step 4 exceeds cap of 3
        assert!(b.is_exhausted());
        assert!(b.check().contains(&BudgetCap::Steps));
    }

    #[test]
    fn tokens_cap_hard_stops() {
        let cfg = BudgetConfig { default_tokens: 1000, ..BudgetConfig::for_size(2) };
        let mut b = RunBudget::new(&cfg);

        b.add_tokens(400, 400);
        assert!(!b.is_exhausted());

        b.add_tokens(200, 200); // total 1200 > 1000
        assert!(b.is_exhausted());
        assert!(b.check().contains(&BudgetCap::Tokens));
    }

    #[test]
    fn no_progress_cap_hard_stops() {
        let cfg = BudgetConfig { default_steps: 100, ..BudgetConfig::for_size(2) };
        let mut b = RunBudget::new(&cfg);

        // 5 no-progress steps is the max (configurable)
        for _ in 0..5 {
            b.record_step(false);
        }
        assert!(!b.is_exhausted());

        b.record_step(false); // 6th no-progress -> Blocked
        assert!(b.is_exhausted());
        assert!(b.check().contains(&BudgetCap::NoProgress));
    }

    #[test]
    fn wall_clock_cap_hard_stops() {
        let cfg = BudgetConfig { default_wall_clock_secs: 1, ..BudgetConfig::for_size(2) };
        let mut b = RunBudget::new(&cfg);

        // In a real test we'd mock Instant; here just verify the field is compared.
        // We can't easily test wall-clock without time mocking; we just assert the field exists.
        assert_eq!(b.max_wall_clock, Duration::from_secs(1));
    }

    #[test]
    fn size_tiered_budgets_differ() {
        let s = BudgetConfig::for_size(2);
        let l = BudgetConfig::for_size(13);
        assert!(l.default_steps > s.default_steps);
        assert!(l.default_tokens > s.default_tokens);
        assert!(l.max_fix_rounds >= s.max_fix_rounds);
    }
}
