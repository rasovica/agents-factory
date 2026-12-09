//! Per-run / per-ticket / per-account / per-model token accounting (spec §7).

use std::collections::HashMap;
use std::sync::Mutex;

use factory_domain::{AccountUsage, ModelUsage, UsageRecord};

#[derive(Default)]
pub struct Ledger {
    records: Mutex<Vec<UsageRecord>>,
}

impl Ledger {
    pub fn new() -> Self {
        Ledger::default()
    }

    pub fn record(&self, rec: UsageRecord) {
        self.records.lock().unwrap().push(rec);
    }

    pub fn all(&self) -> Vec<UsageRecord> {
        self.records.lock().unwrap().clone()
    }

    pub fn for_run(&self, run_id: &str) -> Vec<UsageRecord> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.run_id == run_id)
            .cloned()
            .collect()
    }

    pub fn for_ticket(&self, ticket_id: &str) -> Vec<UsageRecord> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.ticket_id == ticket_id)
            .cloned()
            .collect()
    }

    pub fn by_account(&self) -> Vec<AccountUsage> {
        let mut map: HashMap<String, AccountUsage> = HashMap::new();
        for r in self.records.lock().unwrap().iter() {
            let e = map.entry(r.account_id.clone()).or_insert_with(|| AccountUsage {
                account_id: r.account_id.clone(),
                ..Default::default()
            });
            e.input_tokens += r.input_tokens;
            e.output_tokens += r.output_tokens;
            e.cost += r.cost;
        }
        let mut out: Vec<AccountUsage> = map.into_values().collect();
        out.sort_by(|a, b| a.account_id.cmp(&b.account_id));
        out
    }

    pub fn by_model(&self) -> Vec<ModelUsage> {
        let mut map: HashMap<String, ModelUsage> = HashMap::new();
        for r in self.records.lock().unwrap().iter() {
            let e = map.entry(r.model.clone()).or_insert_with(|| ModelUsage {
                model: r.model.clone(),
                ..Default::default()
            });
            e.input_tokens += r.input_tokens;
            e.output_tokens += r.output_tokens;
            e.cost += r.cost;
        }
        let mut out: Vec<ModelUsage> = map.into_values().collect();
        out.sort_by(|a, b| a.model.cmp(&b.model));
        out
    }

    pub fn totals(&self) -> (u64, u64, f64) {
        let recs = self.records.lock().unwrap();
        (
            recs.iter().map(|r| r.input_tokens).sum(),
            recs.iter().map(|r| r.output_tokens).sum(),
            recs.iter().map(|r| r.cost).sum(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn rec(run: &str, ticket: &str, account: &str, model: &str, inp: u64, out: u64, cost: f64) -> UsageRecord {
        UsageRecord {
            run_id: run.into(),
            ticket_id: ticket.into(),
            account_id: account.into(),
            model: model.into(),
            input_tokens: inp,
            output_tokens: out,
            cost,
            timestamp: Utc::now(),
        }
    }

    #[test]
    fn aggregates_by_run_ticket_account_model() {
        let l = Ledger::new();
        l.record(rec("r1", "t1", "a1", "m1", 100, 50, 0.01));
        l.record(rec("r1", "t1", "a2", "m2", 200, 80, 0.02));
        l.record(rec("r2", "t2", "a1", "m1", 10, 5, 0.001));

        assert_eq!(l.for_run("r1").len(), 2);
        assert_eq!(l.for_ticket("t1").len(), 2);

        let by_acct = l.by_account();
        let a1 = by_acct.iter().find(|a| a.account_id == "a1").unwrap();
        assert_eq!(a1.input_tokens, 110);
        assert_eq!(a1.output_tokens, 55);

        let by_model = l.by_model();
        let m1 = by_model.iter().find(|m| m.model == "m1").unwrap();
        assert_eq!(m1.input_tokens, 110);

        let (inp, out, _c) = l.totals();
        assert_eq!(inp, 310);
        assert_eq!(out, 135);
    }
}
