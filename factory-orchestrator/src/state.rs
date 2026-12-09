//! Application state + host config.
//!
//! Bind safety (spec §10): 127.0.0.1 only by default; a non-loopback bind
//! is refused unless an access token is configured (`FACTORY_ACCESS_TOKEN`).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use factory_router::{Ledger, Pool, PoolAccount, Router};
use tokio::sync::{broadcast, Mutex};

use factory_domain::AgentRole;

use crate::podman::{self, ContainerMode};
use crate::store::Store;

#[derive(Clone)]
pub struct Config {
    pub bind: SocketAddr,
    pub db_path: PathBuf,
    pub keys_path: PathBuf,
    pub container_mode: ContainerMode,
    pub agent_bin: PathBuf,
    pub access_token: Option<String>,
    /// Spec §5: concurrency = 1 in v1.
    pub concurrency: usize,
}

impl Config {
    pub fn from_env() -> Config {
        let bind: SocketAddr = std::env::var("FACTORY_BIND")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| "127.0.0.1:4319".parse().unwrap());
        let home = std::env::var("FACTORY_HOME").unwrap_or_else(|_| ".factory-data".into());
        let home = PathBuf::from(home);
        Config {
            bind,
            db_path: std::env::var("FACTORY_DB")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("factory.redb")),
            keys_path: std::env::var("FACTORY_ROUTER_KEYS")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("router-keys.json")),
            container_mode: ContainerMode::from_env(),
            agent_bin: podman::locate_agent_bin(),
            access_token: std::env::var("FACTORY_ACCESS_TOKEN").ok().filter(|v| !v.is_empty()),
            concurrency: 1,
        }
    }

    /// Refuse non-loopback binds without an access token (spec §10).
    pub fn check_bind_safety(&self) -> Result<(), String> {
        if !self.bind.ip().is_loopback() && self.access_token.is_none() {
            return Err(format!(
                "refusing to bind non-loopback address {} without FACTORY_ACCESS_TOKEN set",
                self.bind
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub router: Arc<Router>,
    pub pool: Arc<Pool>,
    pub config: Arc<Config>,
    /// SSE feed: JSON strings {ticket_id, run_id, message, milestone}.
    pub events_tx: broadcast::Sender<String>,
    /// Ticket currently occupying the single concurrency slot.
    pub busy_ticket: Arc<Mutex<Option<String>>>,
    /// Human-paused tickets (steering, spec §8).
    pub paused: Arc<Mutex<HashSet<String>>>,
    /// Cancelled tickets: pipeline kills the child and blocks the card.
    pub cancelled: Arc<Mutex<HashSet<String>>>,
    /// Pending human note per ticket, delivered once via the control channel.
    pub pending_notes: Arc<Mutex<HashMap<String, String>>>,
    /// Currently running agent subprocess (for cancel/kill).
    pub current_child: Arc<Mutex<Option<tokio::process::Child>>>,
}

impl AppState {
    pub fn new(store: Arc<Store>, router: Arc<Router>, pool: Arc<Pool>, config: Arc<Config>) -> Self {
        let (events_tx, _) = broadcast::channel(1024);
        AppState {
            store,
            router,
            pool,
            config,
            events_tx,
            busy_ticket: Arc::new(Mutex::new(None)),
            paused: Arc::new(Mutex::new(HashSet::new())),
            cancelled: Arc::new(Mutex::new(HashSet::new())),
            pending_notes: Arc::new(Mutex::new(HashMap::new())),
            current_child: Arc::new(Mutex::new(None)),
        }
    }

    pub fn broadcast(&self, ticket_id: &str, run_id: &str, message: &str, milestone: bool) {
        let payload = serde_json::json!({
            "ticket_id": ticket_id,
            "run_id": run_id,
            "message": message,
            "milestone": milestone,
            "ts": chrono::Utc::now().to_rfc3339(),
        })
        .to_string();
        let _ = self.events_tx.send(payload);
    }
}

// ─────────────────────── router keys host file ───────────────────────
//
// Keys live only in this host-side file (0600 on unix, gitignored), loaded
// into the in-memory pool at startup. They are never written to redb and
// never echoed to the browser (spec §7).

pub fn load_keys(path: &std::path::Path) -> HashMap<String, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

pub fn save_keys(path: &std::path::Path, keys: &HashMap<String, String>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let data = serde_json::to_vec_pretty(keys).map_err(|e| e.to_string())?;
    std::fs::write(path, data).map_err(|e| format!("writing router keys: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Build pool + router from redb account metadata and the host keys file.
pub fn build_router(store: &Store, keys_path: &std::path::Path) -> (Arc<Pool>, Arc<Router>) {
    let pool = Arc::new(Pool::new());
    let keys = load_keys(keys_path);
    let mut accounts = store.list_accounts().unwrap_or_default();
    accounts.sort_by(|a, b| a.id.cmp(&b.id));
    for meta in &accounts {
        let key = keys.get(&meta.id).cloned().unwrap_or_default();
        let mut acct = PoolAccount::new(&meta.id, &meta.name, &meta.endpoint, key);
        acct.enabled = meta.enabled;
        acct.models = meta.models.clone();
        pool.add_account(acct);
    }
    // Default chains: every account (in id order) with its first model,
    // for every role+size tier. Humans tune chains on the Router page.
    for role in [AgentRole::Designer, AgentRole::Dev, AgentRole::Qa] {
        for size in [factory_domain::Size::S, factory_domain::Size::M, factory_domain::Size::L] {
            let chain: Vec<(String, String)> = accounts
                .iter()
                .filter(|a| a.enabled)
                .map(|a| {
                    let model = a.models.first().cloned().unwrap_or_else(|| "default".into());
                    (a.id.clone(), model)
                })
                .collect();
            if !chain.is_empty() {
                pool.set_chain((role.clone(), size), chain);
            }
        }
    }
    let router = Arc::new(Router::new(pool.clone(), Arc::new(Ledger::new())));
    (pool, router)
}
