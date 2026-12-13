//! Git worktree/branch driver (spec §5).
//!
//! The orchestrator creates `factory/<ticket-id>` worktrees on the mirror
//! clone. Designer/QA mount the same worktree. Merge happens only after
//! QA/human gates. Blocked preserves worktree+branch+logs+diff.

use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git: {0}")]
    Git(String),
}

type Result<T> = std::result::Result<T, GitError>;

fn run_git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(["-C", &repo.display().to_string()])
        .args(args)
        .output()
        .map_err(|e| GitError::Git(format!("failed to spawn git: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(GitError::Git(format!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            stderr.trim()
        )));
    }
    Ok(stdout)
}

pub fn branch_for_ticket(ticket_id: &str) -> String {
    format!("factory/{ticket_id}")
}

/// Worktree path for a ticket inside `<repo>/.factory-worktrees/<ticket-id>`.
pub fn worktree_path(repo: &Path, ticket_id: &str) -> PathBuf {
    repo.join(".factory-worktrees").join(ticket_id)
}

/// Create (or reuse) the worktree + branch for a ticket.
pub fn ensure_worktree(repo: &Path, ticket_id: &str) -> Result<PathBuf> {
    let wt = worktree_path(repo, ticket_id);
    if wt.is_dir() {
        return Ok(wt);
    }
    if let Some(parent) = wt.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let branch = branch_for_ticket(ticket_id);
    // If the branch already exists (retry/resume), create worktree from it.
    let branch_exists = run_git(repo, &["rev-parse", "--verify", &format!("refs/heads/{branch}")]).is_ok();
    if branch_exists {
        run_git(repo, &["worktree", "add", &wt.display().to_string(), &branch])?;
    } else {
        run_git(
            repo,
            &["worktree", "add", "-b", &branch, &wt.display().to_string(), "HEAD"],
        )?;
    }
    Ok(wt)
}

/// Human-readable diff stat for the card + Blocked preservation record.
pub fn diff_stat(worktree: &Path) -> String {
    let mut out = String::new();
    if let Ok(s) = run_git(worktree, &["diff", "--stat", "HEAD"]) {
        if !s.trim().is_empty() {
            out.push_str(&s);
        }
    }
    if let Ok(s) = run_git(worktree, &["status", "--porcelain"]) {
        let untracked: Vec<&str> = s.lines().filter(|l| l.is_empty() || l.starts_with("??")).collect();
        if !untracked.is_empty() {
            out.push_str(&format!("untracked/new files:\n{}\n", untracked.join("\n")));
        }
    }
    if out.trim().is_empty() {
        "(no changes)".to_string()
    } else {
        out
    }
}

/// Count changed lines (insertions+deletions+untracked lines) — used for the
/// human-review risk gate (large diff -> exception review, spec §8).
pub fn change_size(worktree: &Path) -> usize {
    let mut n = 0usize;
    if let Ok(s) = run_git(worktree, &["diff", "--numstat", "HEAD"]) {
        for line in s.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                n += parts[0].parse::<usize>().unwrap_or(0);
                n += parts[1].parse::<usize>().unwrap_or(0);
            }
        }
    }
    if let Ok(s) = run_git(worktree, &["status", "--porcelain"]) {
        for line in s.lines() {
            if line.starts_with("??") {
                let rel = line[3..].trim();
                if let Ok(content) = std::fs::read_to_string(worktree.join(rel)) {
                    n += content.lines().count();
                }
            }
        }
    }
    n
}

/// Merge the ticket branch into the project's integration branch
/// (default "dev"); an empty target keeps the repo's current branch.
/// Only called after QA/human gates pass.
///
/// The human's checkout is never switched: when the target branch is
/// the one already checked out, the merge happens in place (nothing
/// moves); otherwise it happens in a throwaway worktree on that branch,
/// so the working tree, index and current branch stay exactly as the
/// human left them. Nothing is force-pushed and history is only added
/// to (a `--no-ff` merge commit).
///
/// Agents cannot commit (allowlisted commands only), so any uncommitted
/// worktree changes are committed onto the ticket branch first.
pub fn merge_branch(repo: &Path, ticket_id: &str, target: Option<&str>) -> Result<String> {
    let branch = branch_for_ticket(ticket_id);
    let wt = worktree_path(repo, ticket_id);
    if wt.is_dir() {
        let _ = run_git(&wt, &["add", "-A"]);
        let dirty = run_git(&wt, &["status", "--porcelain"]).unwrap_or_default();
        if !dirty.trim().is_empty() {
            let _ = run_git(&wt, &[
                "-c", "user.name=agent-factory",
                "-c", "user.email=factory@local",
                "commit", "-q", "-m", &format!("factory: ticket {ticket_id} changes"),
            ]);
        }
    }
    let current = run_git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let current_branch = if current.trim() == "HEAD" { "main".to_string() } else { current.trim().to_string() };
    let target = target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(current_branch.clone());
    // The integration branch may not exist yet (first finished ticket
    // after a project switches to dev/main deploys): branch it off the
    // commit the repo is on, so agent work never lands straight on main.
    if target != current_branch
        && run_git(repo, &["rev-parse", "--verify", &format!("refs/heads/{target}")]).is_err()
    {
        run_git(repo, &["branch", &target, &current_branch])?;
    }
    // Identity flags are required: a bare `git merge` in a mirror repo
    // with no configured user fails with "empty ident name" and the
    // ticket silently never lands on the branch.
    let msg = format!("factory: merge {ticket_id} ({branch})");
    if target == current_branch {
        return run_git(
            repo,
            &[
                "-c", "user.name=agent-factory",
                "-c", "user.email=factory@local",
                "merge", "--no-ff", "-m", &msg, &branch,
            ],
        );
    }
    // Different branch: merge it in its own worktree and leave the
    // human's checkout untouched.
    let merge_wt = repo
        .join(".factory-worktrees")
        .join(format!("merge-{ticket_id}"));
    if merge_wt.is_dir() {
        let _ = run_git(repo, &["worktree", "remove", "--force", &merge_wt.display().to_string()]);
        let _ = std::fs::remove_dir_all(&merge_wt);
    }
    if let Some(parent) = merge_wt.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    run_git(repo, &["worktree", "add", &merge_wt.display().to_string(), &target])?;
    let out = run_git(
        &merge_wt,
        &[
            "-c", "user.name=agent-factory",
            "-c", "user.email=factory@local",
            "merge", "--no-ff", "-m", &msg, &branch,
        ],
    );
    let _ = run_git(repo, &["worktree", "remove", "--force", &merge_wt.display().to_string()]);
    let _ = std::fs::remove_dir_all(&merge_wt);
    let _ = run_git(repo, &["worktree", "prune"]);
    out
}

/// Discard preserved work: remove worktree and branch (human action only).
pub fn discard_worktree(repo: &Path, ticket_id: &str) -> Result<()> {
    let wt = worktree_path(repo, ticket_id);
    let branch = branch_for_ticket(ticket_id);
    if wt.is_dir() {
        let _ = run_git(repo, &["worktree", "remove", "--force", &wt.display().to_string()]);
        let _ = std::fs::remove_dir_all(&wt);
    }
    let _ = run_git(repo, &["branch", "-D", &branch]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo() -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("factory-git-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-C", &repo.display().to_string()])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@example.test"]);
        git(&["config", "user.name", "Tester"]);
        std::fs::write(repo.join("README.md"), "# demo\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-m", "init"]);
        (dir, repo)
    }

    #[test]
    fn worktree_create_diff_and_discard() {
        let (dir, repo) = temp_repo();
        let wt = ensure_worktree(&repo, "t-1").unwrap();
        assert!(wt.is_dir());
        std::fs::write(wt.join("new.txt"), "hello\n").unwrap();
        let stat = diff_stat(&wt);
        assert!(stat.contains("new.txt"), "stat: {stat}");
        assert!(change_size(&wt) >= 1);
        // Merge into main
        let _ = run_git(&wt, &["add", "-A"]).unwrap();
        let _ = run_git(&wt, &["commit", "-m", "work"]).unwrap();
        merge_branch(&repo, "t-1", None).unwrap();
        let merged = std::fs::read_to_string(repo.join("new.txt")).unwrap_or_default();
        assert!(merged.contains("hello"));
        discard_worktree(&repo, "t-1").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn integration_branch_merge_never_switches_the_checkout() {
        let (dir, repo) = temp_repo();
        // No `dev` branch yet: the first finished ticket creates it off
        // the current branch, so agent work never lands on main.
        let wt = ensure_worktree(&repo, "t-2").unwrap();
        std::fs::write(wt.join("dev-work.txt"), "shipped on dev\n").unwrap();
        let _ = run_git(&wt, &["add", "-A"]).unwrap();
        let _ = run_git(&wt, &["commit", "-m", "dev work"]).unwrap();
        merge_branch(&repo, "t-2", Some("dev")).unwrap();
        // The human's checkout is still on main and does not have the
        // ticket's file; dev does.
        let branch = run_git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        assert_eq!(branch.trim(), "main", "checkout must not be switched");
        assert!(!repo.join("dev-work.txt").exists(), "main working tree untouched");
        let on_dev = run_git(&repo, &["ls-tree", "--name-only", "dev"]).unwrap();
        assert!(on_dev.contains("dev-work.txt"), "dev got the merge: {on_dev}");
        discard_worktree(&repo, "t-2").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
