//! Capability-scoped run tokens (spec §7, §10).
//!
//! Every run gets a random token; only its SHA-256 hash is stored in redb.
//! Tokens are scoped to ticket+budget+role via a capability list derived
//! from the run's role: a Designer token cannot hand off Dev work, a QA
//! token has no worktree-write capability, and so on.

use rand::RngCore;
use sha2::{Digest, Sha256};

use factory_domain::{AgentRole, RunTokenInfo};

use crate::store::Store;

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("invalid or unknown run token")]
    InvalidToken,
    #[error("run token lacks capability '{0}'")]
    MissingCapability(String),
    #[error("run is not active")]
    RunInactive,
    #[error("store error: {0}")]
    Store(String),
}

pub fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

/// Generate a fresh random run token (64 hex chars).
pub fn generate_token() -> String {
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Capabilities granted per role. This is the enforcement core of §10:
/// Designer cannot move Dev cards (no `run:handoff`), QA cannot edit code
/// (no `worktree:write` — note the agent also strips the tool), etc.
pub fn capabilities_for_role(role: &AgentRole) -> Vec<String> {
    let base = ["ticket:read", "run:progress", "run:comment", "run:block", "chat", "experience:write"];
    let caps: Vec<&str> = match role {
        AgentRole::Pm => vec!["ticket:read", "run:progress", "run:comment", "chat"],
        AgentRole::Designer => {
            let mut v = base.to_vec();
            v.push("design:submit");
            v
        }
        AgentRole::Dev => {
            let mut v = base.to_vec();
            v.extend(["run:handoff", "worktree:write"]);
            v
        }
        AgentRole::Qa => {
            let mut v = base.to_vec();
            v.extend(["run:handoff", "qa:report"]);
            v
        }
        AgentRole::DevOps => {
            let mut v = base.to_vec();
            v.push("project:profile:propose");
            v
        }
        AgentRole::Hr => {
            let mut v = base.to_vec();
            v.push("prompt:propose");
            v
        }
    };
    caps.iter().map(|s| s.to_string()).collect()
}

/// Validate a presented token for `required_capability`; returns token info.
pub fn validate(store: &Store, token: &str, required: &str) -> Result<RunTokenInfo, AuthError> {
    let hash = hash_token(token);
    let run_id = store
        .run_id_for_token_hash(&hash)
        .map_err(|e| AuthError::Store(e.to_string()))?
        .ok_or(AuthError::InvalidToken)?;
    let run = store
        .get_run(&run_id)
        .map_err(|e| AuthError::Store(e.to_string()))?
        .ok_or(AuthError::InvalidToken)?;
    use factory_domain::RunStatus;
    match run.status {
        RunStatus::Pending | RunStatus::Running => {}
        _ => return Err(AuthError::RunInactive),
    }
    let capabilities = capabilities_for_role(&run.role);
    if !capabilities.iter().any(|c| c == required) {
        return Err(AuthError::MissingCapability(required.to_string()));
    }
    Ok(RunTokenInfo {
        run_id: run.id.clone(),
        role: run.role.clone(),
        ticket_id: run.ticket_id.clone(),
        capabilities,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_domain::{Priority, Run, RunStatus, Size, Ticket};

    fn store_with_run(role: AgentRole) -> (Store, String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("factory-tok-{}", uuid::Uuid::new_v4()));
        let path = dir.join("t.redb");
        let store = Store::open(&path).unwrap();
        let token = generate_token();
        let mut run = Run {
            id: "run-1".into(),
            ticket_id: "t-1".into(),
            role,
            agent_id: "ag-1".into(),
            token_hash: hash_token(&token),
            status: RunStatus::Running,
            steps: 0,
            input_tokens: 0,
            output_tokens: 0,
            cost: 0.0,
            started_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        run.token_hash = hash_token(&token);
        store.put_run(&run).unwrap();
        // ticket must exist for realism
        let _ = store.put_ticket(&Ticket::new("t-1", "x", "p", Size::M, Priority::Normal));
        (store, token, path)
    }

    #[test]
    fn dev_token_can_handoff_and_write() {
        let (store, token, path) = store_with_run(AgentRole::Dev);
        let info = validate(&store, &token, "run:handoff").unwrap();
        assert_eq!(info.role, AgentRole::Dev);
        assert!(info.capabilities.contains(&"worktree:write".to_string()));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn qa_token_cannot_write_code() {
        let (store, token, path) = store_with_run(AgentRole::Qa);
        assert!(validate(&store, &token, "qa:report").is_ok());
        let err = validate(&store, &token, "worktree:write").unwrap_err();
        assert!(matches!(err, AuthError::MissingCapability(_)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn designer_cannot_move_dev_cards() {
        let (store, token, path) = store_with_run(AgentRole::Designer);
        assert!(validate(&store, &token, "design:submit").is_ok());
        let err = validate(&store, &token, "run:handoff").unwrap_err();
        assert!(matches!(err, AuthError::MissingCapability(_)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn wrong_token_rejected() {
        let (store, _token, path) = store_with_run(AgentRole::Dev);
        let err = validate(&store, "deadbeef-not-real", "chat").unwrap_err();
        assert!(matches!(err, AuthError::InvalidToken));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hash_is_stable_and_not_plaintext() {
        let t = generate_token();
        assert_eq!(t.len(), 64);
        let h = hash_token(&t);
        assert_eq!(h.len(), 64);
        assert_ne!(h, t);
        assert_eq!(hash_token(&t), h);
    }
}
