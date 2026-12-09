//! Multi-account pool with role+size tier fallback chains, health,
//! cooldowns and rotation (spec §7).
//!
//! Keys live only in this in-memory pool, loaded by the orchestrator from
//! the host config file. They are never serialised into API responses.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use factory_domain::{AccountHealth, AgentRole, Size};

/// One upstream account/endpoint known to the router.
#[derive(Clone, Debug)]
pub struct PoolAccount {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    /// Plaintext provider key. In-memory only; never returned by the API.
    pub api_key: String,
    pub enabled: bool,
    pub models: Vec<String>,
    pub health: AccountHealth,
    pub cooldown_until: Option<DateTime<Utc>>,
}

impl PoolAccount {
    pub fn new(id: impl Into<String>, name: impl Into<String>, endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        PoolAccount {
            id: id.into(),
            name: name.into(),
            endpoint: endpoint.into(),
            api_key: api_key.into(),
            enabled: true,
            models: Vec::new(),
            health: AccountHealth::default(),
            cooldown_until: None,
        }
    }

    pub fn is_available(&self, now: DateTime<Utc>) -> bool {
        if !self.enabled {
            return false;
        }
        match self.cooldown_until {
            Some(until) => now >= until,
            None => true,
        }
    }
}

/// Public view of an account (no key material).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountView {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub key_configured: bool,
    pub enabled: bool,
    pub models: Vec<String>,
    pub consecutive_errors: u32,
    pub cooldown_until: Option<String>,
}

/// Ordered fallback chain key: (role, size).
pub type TierKey = (AgentRole, Size);

pub struct Pool {
    accounts: Mutex<HashMap<String, PoolAccount>>,
    chains: Mutex<HashMap<TierKey, Vec<(String, String)>>>,
    cursor: Mutex<HashMap<TierKey, usize>>,
}

impl Default for Pool {
    fn default() -> Self {
        Pool::new()
    }
}

impl Pool {
    pub fn new() -> Self {
        Pool {
            accounts: Mutex::new(HashMap::new()),
            chains: Mutex::new(HashMap::new()),
            cursor: Mutex::new(HashMap::new()),
        }
    }

    pub fn add_account(&self, account: PoolAccount) {
        let id = account.id.clone();
        self.accounts.lock().unwrap().insert(id, account);
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> bool {
        match self.accounts.lock().unwrap().get_mut(id) {
            Some(a) => {
                a.enabled = enabled;
                true
            }
            None => false,
        }
    }

    pub fn set_chain(&self, tier: TierKey, chain: Vec<(String, String)>) {
        self.chains.lock().unwrap().insert(tier, chain);
    }

    pub fn chain(&self, tier: &TierKey) -> Vec<(String, String)> {
        self.chains.lock().unwrap().get(tier).cloned().unwrap_or_default()
    }

    pub fn get(&self, id: &str) -> Option<PoolAccount> {
        self.accounts.lock().unwrap().get(id).cloned()
    }

    pub fn list_views(&self) -> Vec<AccountView> {
        let now = Utc::now();
        let _ = now;
        let mut views: Vec<AccountView> = self
            .accounts
            .lock()
            .unwrap()
            .values()
            .map(|a| AccountView {
                id: a.id.clone(),
                name: a.name.clone(),
                endpoint: a.endpoint.clone(),
                key_configured: !a.api_key.is_empty(),
                enabled: a.enabled,
                models: a.models.clone(),
                consecutive_errors: a.health.consecutive_errors,
                cooldown_until: a.cooldown_until.map(|d| d.to_rfc3339()),
            })
            .collect();
        views.sort_by(|x, y| x.id.cmp(&y.id));
        views
    }

    /// Pick the next available (account_id, model) for a tier, skipping
    /// disabled/cooldown accounts and any in `exclude`. Rotation advances
    /// the per-tier cursor so repeated picks spread load.
    pub fn pick(&self, tier: &TierKey, exclude: &HashSet<String>, now: DateTime<Utc>) -> Option<(String, String)> {
        let chain = self.chain(tier);
        if chain.is_empty() {
            return None;
        }
        let mut cursor_guard = self.cursor.lock().unwrap();
        let start = cursor_guard.get(tier).copied().unwrap_or(0) % chain.len();
        let accounts = self.accounts.lock().unwrap();
        for offset in 0..chain.len() {
            let idx = (start + offset) % chain.len();
            let (account_id, model) = &chain[idx];
            if exclude.contains(account_id) {
                continue;
            }
            match accounts.get(account_id) {
                Some(acct) if acct.is_available(now) => {
                    cursor_guard.insert(tier.clone(), idx + 1);
                    return Some((account_id.clone(), model.clone()));
                }
                _ => continue,
            }
        }
        None
    }

    pub fn mark_success(&self, id: &str, now: DateTime<Utc>) {
        if let Some(a) = self.accounts.lock().unwrap().get_mut(id) {
            a.health.consecutive_errors = 0;
            a.health.last_success = Some(now);
            a.cooldown_until = None;
        }
    }

    /// Record a provider failure. 429/5xx trigger an escalating cooldown so
    /// the router absorbs provider errors instead of the agent (spec §7).
    pub fn mark_failure(&self, id: &str, status: u16, now: DateTime<Utc>) {
        if let Some(a) = self.accounts.lock().unwrap().get_mut(id) {
            a.health.consecutive_errors = a.health.consecutive_errors.saturating_add(1);
            a.health.last_failure = Some(now);
            let base_secs: i64 = match status {
                429 => 60,
                500..=599 => 30,
                _ => 15,
            };
            let multiplier: i64 = 1i64 << std::cmp::min(a.health.consecutive_errors.saturating_sub(1), 3);
            let secs = std::cmp::min(base_secs * multiplier, 300);
            a.cooldown_until = Some(now + Duration::seconds(secs));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(id: &str) -> PoolAccount {
        PoolAccount::new(id, id, "http://localhost:9/v1", "test-key")
    }

    fn tier() -> TierKey {
        (AgentRole::Dev, Size::M)
    }

    #[test]
    fn pick_follows_chain_order() {
        let pool = Pool::new();
        pool.add_account(acct("a1"));
        pool.add_account(acct("a2"));
        pool.set_chain(tier(), vec![("a1".into(), "m1".into()), ("a2".into(), "m2".into())]);
        let now = Utc::now();
        let (id, model) = pool.pick(&tier(), &HashSet::new(), now).unwrap();
        assert_eq!(id, "a1");
        assert_eq!(model, "m1");
    }

    #[test]
    fn pick_skips_disabled_and_cooldown() {
        let pool = Pool::new();
        pool.add_account(acct("a1"));
        pool.add_account(acct("a2"));
        pool.set_chain(tier(), vec![("a1".into(), "m1".into()), ("a2".into(), "m2".into())]);
        let now = Utc::now();
        pool.set_enabled("a1", false);
        let (id, _) = pool.pick(&tier(), &HashSet::new(), now).unwrap();
        assert_eq!(id, "a2");

        // a1 back on, but in cooldown -> still a2 (excluded via cooldown)
        pool.set_enabled("a1", true);
        pool.mark_failure("a1", 429, now);
        let (id2, _) = pool.pick(&tier(), &HashSet::new(), now).unwrap();
        assert_eq!(id2, "a2");
    }

    #[test]
    fn pick_respects_exclude_for_fallback() {
        let pool = Pool::new();
        pool.add_account(acct("a1"));
        pool.add_account(acct("a2"));
        pool.set_chain(tier(), vec![("a1".into(), "m1".into()), ("a2".into(), "m2".into())]);
        let now = Utc::now();
        let mut exclude = HashSet::new();
        exclude.insert("a1".to_string());
        let (id, model) = pool.pick(&tier(), &exclude, now).unwrap();
        assert_eq!(id, "a2");
        assert_eq!(model, "m2");
    }

    #[test]
    fn failure_sets_cooldown_and_success_clears() {
        let pool = Pool::new();
        pool.add_account(acct("a1"));
        let now = Utc::now();
        pool.mark_failure("a1", 429, now);
        let a = pool.get("a1").unwrap();
        assert!(!a.is_available(now));
        assert!(a.is_available(now + Duration::seconds(61)));
        pool.mark_success("a1", now);
        let a = pool.get("a1").unwrap();
        assert!(a.is_available(now));
        assert_eq!(a.health.consecutive_errors, 0);
    }

    #[test]
    fn empty_chain_returns_none() {
        let pool = Pool::new();
        assert!(pool.pick(&tier(), &HashSet::new(), Utc::now()).is_none());
    }

    #[test]
    fn views_never_expose_key() {
        let pool = Pool::new();
        pool.add_account(PoolAccount::new("a1", "one", "http://x/v1", "super-secret-key-123"));
        let views = pool.list_views();
        let json = serde_json::to_string(&views).unwrap();
        assert!(!json.contains("super-secret-key-123"));
        assert!(views[0].key_configured);
    }
}
