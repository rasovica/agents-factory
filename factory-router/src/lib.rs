//! factory-router: OpenAI-compatible proxy + multi-account pool.
//!
//! Host-side only. Agents never hold provider keys; each run gets a
//! short-lived capability-scoped token and the router picks an upstream
//! account by (role,size) tier with ordered fallback.

pub mod ledger;
pub mod pool;
pub mod proxy;

pub use ledger::Ledger;
pub use pool::{AccountView, Pool, PoolAccount};
pub use proxy::{role_of, Router, RouterError};
