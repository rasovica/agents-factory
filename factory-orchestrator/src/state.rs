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

use factory_domain::{AgentRole, Ticket};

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

/// Default data home when FACTORY_HOME is unset: outside the repo
/// (XDG data home on unix, %LOCALAPPDATA% on Windows) so state — above
/// all the host-only router keys file — isn't sitting in a directory
/// people tar up, sync, or accidentally commit. Existing installs keep
/// their legacy CWD-relative `.factory-data/` (used whenever present),
/// so upgrading never orphans data.
fn default_home() -> PathBuf {
    let legacy = PathBuf::from(".factory-data");
    if legacy.exists() {
        return legacy;
    }
    #[cfg(windows)]
    {
        for var in ["LOCALAPPDATA", "APPDATA"] {
            if let Ok(v) = std::env::var(var) {
                if !v.is_empty() {
                    return PathBuf::from(v).join("agent-factory");
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(v) = std::env::var("XDG_DATA_HOME") {
            if !v.is_empty() {
                return PathBuf::from(v).join("agent-factory");
            }
        }
        if let Ok(v) = std::env::var("HOME") {
            if !v.is_empty() {
                return PathBuf::from(v).join(".local").join("share").join("agent-factory");
            }
        }
    }
    legacy
}

impl Config {
    pub fn from_env() -> Config {
        let bind: SocketAddr = std::env::var("FACTORY_BIND")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| "127.0.0.1:4319".parse().unwrap());
        let home = std::env::var("FACTORY_HOME")
            .ok()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_home);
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

/// In-memory PM-chat grill draft (spec §4): a ticket being specified
/// BEFORE it exists. Only finalizing a draft persists the ticket, so the
/// board never shows half-grilled tickets. Process-local by design — a
/// restart abandons in-progress grills (they were never created).
/// One message in a PM-chat grill conversation.
#[derive(Clone, Debug)]
pub enum ChatTurn {
    /// The PM speaking (question or decision).
    Pm(String),
    /// The human speaking (answer or skip case).
    You(String),
    /// The human speaking with an attached image (stored under the
    /// project's PM chat-images dir; copied into the ticket's dir when
    /// the draft finalizes).
    YouImage { text: String, image_id: String, image_mime: String },
}

#[derive(Clone)]
pub struct PmDraft {
    pub ticket: Ticket,
    /// Chat history in order (PM questions/decisions, human answers/cases).
    pub history: Vec<ChatTurn>,
    /// Human pressed "Back" on the ticket preview: stay in chat even
    /// though the checklist is met, so they can raise concerns. Cleared
    /// by returning to the preview (`?view=preview`).
    pub forced_chat: bool,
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
    /// PM-chat grill drafts (ticket id -> draft), in-memory only (see PmDraft).
    pub pm_drafts: Arc<Mutex<HashMap<String, PmDraft>>>,
    /// Running agent subprocesses keyed by ticket id (for cancel/kill).
    /// Keyed (not a single slot) because HTTP-triggered one-shot runs
    /// (designer) can overlap the serial pipeline or each other; each
    /// sub-run's wait loop must only ever poll its own child.
    pub children: Arc<Mutex<HashMap<String, tokio::process::Child>>>,
    /// Global scheduler pause (tray "pause after current ticket"): when
    /// true the scheduler starts no new tickets; a running pipeline still
    /// finishes its current ticket.
    pub global_paused: Arc<Mutex<bool>>,
    /// Process start (for /api/status uptime).
    pub started_at: std::time::Instant,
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
            pm_drafts: Arc::new(Mutex::new(HashMap::new())),
            children: Arc::new(Mutex::new(HashMap::new())),
            global_paused: Arc::new(Mutex::new(false)),
            started_at: std::time::Instant::now(),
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

// ─────────────────────── process metrics (status endpoint / tray) ───────────────────────
//
// The Windows tray companion polls GET /api/status for a live CPU/RAM
// readout. On Linux (the WSL2 primary target) these come from
// /proc/self/stat + /proc/self/status; elsewhere they are simply absent.

/// Parse utime+stime ticks (fields 14+15) from a /proc/<pid>/stat line.
/// Field 3 follows the closing paren of comm (comm itself may contain
/// spaces/parens), so tokens are counted from the last ')'.
pub fn parse_stat_ticks(line: &str) -> Option<u64> {
    let after = line.rsplit(')').next()?;
    let mut fields = after.split_whitespace();
    let _state = fields.next()?; // field 3
    let utime: u64 = fields.nth(10)?.parse().ok()?; // field 14
    let stime: u64 = fields.next()?.parse().ok()?; // field 15
    Some(utime + stime)
}

/// Parse VmRSS (KiB) from /proc/<pid>/status text.
pub fn parse_rss_kb(status: &str) -> Option<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

#[cfg(unix)]
fn read_cpu_ticks() -> Option<u64> {
    parse_stat_ticks(&std::fs::read_to_string("/proc/self/stat").ok()?)
}

#[cfg(unix)]
fn read_rss_kb() -> Option<u64> {
    parse_rss_kb(&std::fs::read_to_string("/proc/self/status").ok()?)
}

/// (`cpu_percent` since the previous call, `rss_mb`). CPU% is `None` on the
/// first call (no baseline yet) and on non-unix hosts. USER_HZ is 100 on
/// Linux, so percent = delta_ticks / (elapsed_secs * 100) * 100.
pub fn process_metrics() -> (Option<f64>, Option<u64>) {
    #[cfg(not(unix))]
    {
        return (None, None);
    }
    #[cfg(unix)]
    {
        static LAST: std::sync::Mutex<Option<(std::time::Instant, u64)>> =
            std::sync::Mutex::new(None);
        let rss_mb = read_rss_kb().map(|kb| kb / 1024);
        let ticks = read_cpu_ticks();
        let mut guard = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        let cpu_percent = match (ticks, *guard) {
            (Some(t), Some((prev_at, prev_ticks))) if t >= prev_ticks => {
                let secs = now.duration_since(prev_at).as_secs_f64();
                if secs > 0.0 {
                    Some((t - prev_ticks) as f64 / (secs * 100.0) * 100.0)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(t) = ticks {
            *guard = Some((now, t));
        }
        (cpu_percent, rss_mb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_ticks_parsed_after_comm_with_space() {
        // comm "(my proc)" contains a space; utime=200 stime=50 follow it.
        let line = "123 (my proc) R 1 123 123 0 -1 4194304 100 0 0 0 200 50 0 0 20 0 1 0 42 1000 100";
        assert_eq!(parse_stat_ticks(line), Some(250));
    }

    #[test]
    fn rss_parsed_from_status() {
        let s = "Name:\tfactory\nVmRSS:\t  20480 kB\nVmSize:\t 999 kB\n";
        assert_eq!(parse_rss_kb(s), Some(20480));
    }

    #[test]
    fn keys_roundtrip_atomic_and_private() {
        let dir = std::env::temp_dir().join(format!("factory-keys-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("router-keys.json");
        let mut keys = HashMap::new();
        keys.insert("acc-1".to_string(), "sk-one".to_string());
        save_keys(&path, &keys).expect("save keys");
        assert_eq!(load_keys(&path).get("acc-1").map(|s| s.as_str()), Some("sk-one"));
        // Overwrite replaces atomically and round-trips.
        keys.insert("acc-2".to_string(), "sk-two".to_string());
        save_keys(&path, &keys).expect("save keys again");
        let loaded = load_keys(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get("acc-2").map(|s| s.as_str()), Some("sk-two"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "keys file must be 0600");
            let dmode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dmode, 0o700, "keys dir created by save_keys must be 0700");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ─────────────────────── router keys host file ───────────────────────
//
// Keys live only in this host-side file, loaded into the in-memory pool
// at startup. They are never written to redb and never echoed to the
// browser (spec §7). Written atomically (tempfile + rename) with mode
// 0600 from creation on unix — never readable by other local users
// mid-write — and the data dir is created private (0700) when we create
// it. This is the usual local-CLI tradeoff (like ~/.aws/credentials):
// it stops other users and accidental git commits (gitignored), but
// same-user processes/backups can still read it. An OS keychain or an
// age-encrypted file could replace this later without caller changes.

pub fn load_keys(path: &std::path::Path) -> HashMap<String, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

pub fn save_keys(path: &std::path::Path, keys: &HashMap<String, String>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            #[cfg(unix)]
            let existed = parent.exists();
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating keys dir: {e}"))?;
            #[cfg(unix)]
            if !existed {
                // Only tighten dirs we just created — never chmod a
                // pre-existing dir the user pointed us at (e.g. $HOME).
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    let data = serde_json::to_vec_pretty(keys).map_err(|e| e.to_string())?;
    // Atomic replace: write a private temp file in the same dir, then
    // rename over the target. On unix the temp file is 0600 from
    // creation (no readable-by-others window); a crash mid-write leaves
    // the previous keys file intact instead of truncated.
    let tmp = path.with_extension(format!("json.tmp{}", std::process::id()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| format!("writing router keys: {e}"))?;
        use std::io::Write;
        f.write_all(&data).map_err(|e| format!("writing router keys: {e}"))?;
        let _ = f.sync_all();
    }
    #[cfg(unix)]
    {
        // Belt and braces if a stale temp file pre-existed looser.
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if std::fs::rename(&tmp, path).is_err() {
        // Windows rename may refuse to replace an existing destination.
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path).map_err(|e| format!("writing router keys: {e}"))?;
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
    // Pm is host-side (no container) but routes through the same pool —
    // the PM-chat converse calls land here.
    for role in [AgentRole::Pm, AgentRole::Designer, AgentRole::Dev, AgentRole::Qa] {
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
