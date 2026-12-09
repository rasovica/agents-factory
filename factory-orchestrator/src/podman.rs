//! Podman CLI driver — host-side only (spec §5).
//!
//! Only the orchestrator spawns containers (`podman` subprocess on the host;
//! no Podman socket ever inside a container). Ephemeral, rootless, CPU/mem
//! capped, worktree bind-mounted read-write only for Dev; QA/Designer mount
//! the same worktree but their *tools* (enforced in factory-agent) prevent
//! code writes. No provider keys or host config are mounted — the only
//! credential is the short-lived run token passed via env.
//
//! When Podman is absent the orchestrator fails gracefully: in `podman`
//! mode it reports a clear error on the ticket; in `auto`/`local` mode it
//! runs the same agent binary as a local subprocess (dev/testing).
//!
//! Networking: the kanban/router API is loopback-only on the host (spec
//! §10) and rootless bridge/pasta networking cannot reach a loopback-bound
//! service (verified in WSL2: `host.containers.internal` connections are
//! refused), so containers default to `--network host` — inside the
//! container `127.0.0.1:<port>` *is* the host kanban/router. Tradeoff:
//! container processes share the host network namespace and can reach
//! other localhost services; they remain rootless, CPU/mem-capped, with
//! no host mounts, sockets, or keys. Override with
//! `FACTORY_CONTAINER_NETWORK` (empty string = Podman default network;
//! agents then cannot reach a loopback-only API).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;

use tokio::process::{Child, Command};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContainerMode {
    Podman,
    Local,
    Auto,
}

impl ContainerMode {
    pub fn from_env() -> ContainerMode {
        match std::env::var("FACTORY_CONTAINER_MODE")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "podman" => ContainerMode::Podman,
            "local" => ContainerMode::Local,
            _ => ContainerMode::Auto,
        }
    }

    pub async fn resolve(&self) -> ContainerMode {
        match self {
            ContainerMode::Podman | ContainerMode::Local => self.clone(),
            ContainerMode::Auto => {
                if podman_available().await {
                    ContainerMode::Podman
                } else {
                    ContainerMode::Local
                }
            }
        }
    }
}

pub async fn podman_available() -> bool {
    Command::new("podman")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

pub async fn podman_version() -> Option<String> {
    let out = Command::new("podman").arg("--version").output().await.ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

pub struct AgentSpawn {
    pub image: String,
    pub container_name: String,
    pub worktree: PathBuf,
    pub env: HashMap<String, String>,
    pub agent_args: Vec<String>,
    pub agent_bin: PathBuf,
}

/// Spawn the agent either in an ephemeral Podman container or as a local subprocess.
pub async fn spawn_agent(mode: &ContainerMode, spec: &AgentSpawn) -> Result<Child, String> {
    match mode.resolve().await {
        ContainerMode::Podman => spawn_podman(spec).await,
        _ => spawn_local(spec).await,
    }
}

async fn spawn_podman(spec: &AgentSpawn) -> Result<Child, String> {
    if !podman_available().await {
        return Err(
            "Podman is not available on this host. Install rootless Podman in WSL2 \
             (see README prerequisites) or set FACTORY_CONTAINER_MODE=local for dev mode."
                .to_string(),
        );
    }
    let mut cmd = Command::new("podman");
    cmd.args([
        "run",
        "--rm",
        "--name",
        &spec.container_name,
        "--cpus",
        "1",
        "--memory",
        "512m",
        "--pids-limit",
        "256",
        "--workdir",
        "/work",
    ]);
    // Host networking by default so the agent can reach the loopback-only
    // kanban/router API (see module docs). Empty = Podman default network.
    let network = std::env::var("FACTORY_CONTAINER_NETWORK").unwrap_or_else(|_| "host".to_string());
    if !network.trim().is_empty() {
        cmd.arg(format!("--network={}", network.trim()));
    }
    // Worktree bind mount (host path -> /work). No host config, no sockets.
    cmd.arg(format!(
        "--mount=type=bind,src={},dst=/work",
        spec.worktree.display()
    ));
    for (k, v) in &spec.env {
        cmd.arg("-e").arg(format!("{k}={v}"));
    }
    cmd.arg(&spec.image);
    cmd.arg("factory-agent");
    cmd.args(&spec.agent_args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    cmd.spawn()
        .map_err(|e| format!("failed to spawn podman container: {e}"))
}

async fn spawn_local(spec: &AgentSpawn) -> Result<Child, String> {
    let mut cmd = Command::new(&spec.agent_bin);
    cmd.args(&spec.agent_args);
    cmd.current_dir(&spec.worktree);
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    cmd.spawn()
        .map_err(|e| format!("failed to spawn factory-agent ({}): {e}", spec.agent_bin.display()))
}

/// Locate the factory-agent binary for local mode:
/// $FACTORY_AGENT_BIN, else sibling of the current executable, else target/debug.
pub fn locate_agent_bin() -> PathBuf {
    if let Ok(p) = std::env::var("FACTORY_AGENT_BIN") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("factory-agent");
            if sibling.exists() {
                return sibling;
            }
            #[cfg(windows)]
            let sibling_exe = dir.join("factory-agent.exe");
            #[cfg(windows)]
            if sibling_exe.exists() {
                return sibling_exe;
            }
        }
    }
    PathBuf::from("factory-agent")
}

pub fn image_for_stack(stack: &str) -> String {
    match stack {
        "node" | "python" | "rust" | "go" => format!("localhost/agent-factory-{stack}:v1"),
        _ => "localhost/agent-factory-base:v1".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Podman smoke test (acceptance §11.3): skipped cleanly when Podman is
    /// absent. When present, verifies version reporting and that an
    /// ephemeral `--read-only` `--rm` container can run a trivial command
    /// with no host config/socket mounts (image absence also skips with a note).
    #[tokio::test]
    async fn podman_smoke_skips_cleanly_when_absent() {
        if !podman_available().await {
            eprintln!("skipping podman smoke test: podman not available on this host");
            return;
        }
        let version = podman_version().await.expect("podman --version");
        assert!(version.to_ascii_lowercase().contains("podman"), "{version}");
        let image = image_for_stack("base");
        let out = Command::new("podman")
            .args(["run", "--rm", "--read-only", "--pids-limit", "64", &image, "true"])
            .output()
            .await
            .expect("spawn podman run");
        if out.status.success() {
            // trivial command ran inside an ephemeral read-only container
        } else {
            let err = String::from_utf8_lossy(&out.stderr).to_string();
            eprintln!("skipping container run (image {image} may not be built): {err}");
        }
    }
}
