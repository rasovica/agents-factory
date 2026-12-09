//! Loop detection: tracks per-ticket step count, no-progress (unchanged diff hash), and max steps.
//! The orchestrator uses this to hard-stop runs that are stuck.

pub struct LoopDetector {
    /// The last diff hash (e.g., git diff of worktree) that was seen.
    pub last_diff_hash: Option<String>,
    /// Consecutive steps where the diff hash was unchanged (no progress).
    pub consecutive_no_progress: usize,
    /// Maximum steps allowed before hard-stopping.
    pub max_steps: usize,
}

impl LoopDetector {
    pub fn new() -> Self {
        LoopDetector {
            last_diff_hash: None,
            consecutive_no_progress: 0,
            max_steps: 0,
        }
    }

    /// Record a step with its diff hash (e.g., git diff of worktree).
    /// Repeating the previous diff hash increments the no-progress counter;
    /// a changed hash resets it.
    pub fn record_step(&mut self, diff_hash: Option<String>) {
        match &self.last_diff_hash {
            Some(prev) if diff_hash.as_ref() == Some(prev) => {
                self.consecutive_no_progress += 1;
            }
            _ => {
                self.consecutive_no_progress = 0;
                self.last_diff_hash = diff_hash;
            }
        }
    }

    /// Called when a step completes successfully (progress made).
    pub fn record_progress(&mut self) {
        self.consecutive_no_progress = 0;
    }

    /// Called when a step produces no visible change (no progress).
    pub fn record_no_progress(&mut self) {
        self.consecutive_no_progress += 1;
    }

    /// Returns true if the run should be hard-stopped (Blocked).
    pub fn should_block(&self) -> bool {
        self.consecutive_no_progress >= 5 // 5 steps of no progress triggers Blocked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detector_starts_with_zero() {
        let mut d = LoopDetector::new();
        assert_eq!(d.consecutive_no_progress, 0);
        assert_eq!(d.last_diff_hash, None);
    }

    #[test]
    fn detector_records_step() {
        let mut d = LoopDetector::new();
        d.record_step(Some("hash1".into()));
        assert_eq!(d.consecutive_no_progress, 0);
        d.record_no_progress();
        assert_eq!(d.consecutive_no_progress, 1);
        d.record_step(Some("hash1".into()));
        assert_eq!(d.consecutive_no_progress, 2);
        d.record_progress();
        assert_eq!(d.consecutive_no_progress, 0);
    }

    #[test]
    fn detector_blocks_at_5() {
        let mut d = LoopDetector::new();
        for _ in 0..6 {
            d.record_no_progress();
        }
        assert!(d.should_block());
    }
}