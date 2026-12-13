//! agent-factory orchestrator: redb store, Axum REST+HTMX server,
//! scheduler (concurrency=1), capability-scoped run tokens, PM/HR logic.

pub mod deploy;
pub mod gitdrv;
pub mod git_import;
pub mod hr;
pub mod pm;
pub mod pm_log;
pub mod podman;
pub mod scheduler;
pub mod server;
pub mod skills;
pub mod state;
pub mod store;
pub mod templates;
pub mod tokens;

pub use state::{AppState, Config};
pub use server::build_app;

use std::sync::Arc;

/// Bootstrap the app state from host config (spec §2, §7, §10).
pub fn bootstrap(config: Config) -> Result<AppState, Box<dyn std::error::Error>> {
    config.check_bind_safety()?;
    let store = Arc::new(crate::store::Store::open(&config.db_path)?);
    let (pool, router) = crate::state::build_router(&store, &config.keys_path);
    Ok(AppState::new(store, router, pool, Arc::new(config)))
}

/// Run the orchestrator server on `config.bind` (127.0.0.1 by default).
pub async fn run(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let state = bootstrap(config)?;
    crate::server::serve(state).await
}
