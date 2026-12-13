//! Deployments: preview releases and their promotion to production.
//!
//! Work flows dev → preview → main. Finished tickets are merged into
//! the integration branch (see `gitdrv::merge_branch`), a *release*
//! stages that branch on the preview branch (optionally running a
//! build command and keeping its artifacts — an APK for mobile apps, a
//! website preview URL, …), and promoting the release merges its exact
//! commit into the production branch.
//!
//! Every step runs in a throwaway git worktree on that branch, so the
//! human's own checkout is never switched or touched, and nothing here
//! rewrites history.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::Utc;
use factory_domain::{
    ArtifactKind, Project, Release, ReleaseArtifact, ReleaseStage, Stage,
};
use uuid::Uuid;

use crate::gitdrv;
use crate::state::AppState;

/// A preview build may compile a whole app; give it a generous wall.
const PREVIEW_TIMEOUT_SECS: u64 = 900;
/// How much command output is kept as the release log.
const LOG_TAIL_CHARS: usize = 6000;

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(["-C", &repo.display().to_string()])
        .args(args)
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr.trim()
        ));
    }
    Ok(stdout)
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    git(repo, &["rev-parse", "--verify", &format!("refs/heads/{branch}")]).is_ok()
}

fn head_of(repo: &Path, branch: &str) -> Option<String> {
    git(repo, &["rev-parse", branch])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn ensure_branch(repo: &Path, branch: &str, from: &str) -> Result<(), String> {
    if branch_exists(repo, branch) {
        return Ok(());
    }
    let base = head_of(repo, from)
        .or_else(|| head_of(repo, "HEAD"))
        .ok_or_else(|| format!("cannot create {branch}: repo has no commits"))?;
    git(repo, &["branch", branch, &base])?;
    Ok(())
}

fn release_worktree(repo: &Path, release_id: &str) -> PathBuf {
    repo.join(".factory-worktrees").join(format!("release-{release_id}"))
}

/// A worktree checked out on `branch` for this release build. Created
/// fresh each time; removed by `cleanup_worktree` so builds never
/// accumulate on disk.
fn ensure_release_worktree(repo: &Path, release_id: &str, branch: &str) -> Result<PathBuf, String> {
    let wt = release_worktree(repo, release_id);
    if wt.is_dir() {
        return Ok(wt);
    }
    if let Some(parent) = wt.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let wts = wt.display().to_string();
    let added = git(repo, &["worktree", "add", &wts, branch]).is_ok()
        || git(repo, &["worktree", "add", "-b", branch, &wts, "HEAD"]).is_ok();
    if !added {
        return Err(format!("cannot check out {branch} in a worktree"));
    }
    Ok(wt)
}

fn cleanup_worktree(repo: &Path, release_id: &str) {
    let wt = release_worktree(repo, release_id);
    if wt.is_dir() {
        let _ = git(
            repo,
            &["worktree", "remove", "--force", &wt.display().to_string()],
        );
        let _ = std::fs::remove_dir_all(&wt);
        let _ = git(repo, &["worktree", "prune"]);
    }
}

/// Which branch the human's checkout is on ("" for a detached HEAD).
fn checked_out_branch(repo: &Path) -> String {
    git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
        .replace("HEAD", "")
}

/// Merge `commit` into `branch`, always keeping the human's working
/// tree intact when it is not already on that branch: a throwaway
/// worktree does the merge, so the checkout, index and current branch
/// are untouched. When the branch *is* the checkout, the merge happens
/// in place and only if the tree is clean — a human's uncommitted work
/// is never merged over or discarded.
fn merge_commit_into(
    repo: &Path,
    worktree: &Path,
    branch: &str,
    commit: &str,
    message: &str,
) -> Result<String, String> {
    let identity = [
        "-c",
        "user.name=agent-factory",
        "-c",
        "user.email=factory@local",
    ];
    let in_place = checked_out_branch(repo) == branch;
    if in_place {
        let dirty = git(repo, &["status", "--porcelain"]).unwrap_or_default();
        if !dirty.trim().is_empty() {
            return Err(format!(
                "{branch} is checked out with uncommitted changes — commit or stash them, then promote again"
            ));
        }
        let mut args = identity.to_vec();
        args.extend(["merge", "--no-ff", "-m", message, commit]);
        // Already-up-to-date is success, not a failure.
        return match git(repo, &args) {
            Ok(out) => Ok(out),
            Err(e) if e.contains("Already up to date") => Ok("Already up to date".to_string()),
            Err(e) => Err(e),
        };
    }
    if let Some(parent) = worktree.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let wts = worktree.display().to_string();
    if worktree.is_dir() {
        let _ = git(repo, &["worktree", "remove", "--force", &wts]);
        let _ = std::fs::remove_dir_all(worktree);
    }
    git(repo, &["worktree", "add", &wts, branch])?;
    let mut args = identity.to_vec();
    args.extend(["merge", "--no-ff", "-m", message, commit]);
    let out = match git(worktree, &args) {
        Ok(out) => Ok(out),
        Err(e) if e.contains("Already up to date") => Ok("Already up to date".to_string()),
        Err(e) => Err(e),
    };
    let _ = git(repo, &["worktree", "remove", "--force", &wts]);
    let _ = std::fs::remove_dir_all(worktree);
    let _ = git(repo, &["worktree", "prune"]);
    out
}

fn tail(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let start = chars.len() - limit;
    format!("…{}", chars[start..].iter().collect::<String>())
}

/// Run the preview command in the release worktree, streaming stdout
/// and stderr into one log. Returns (success, log, timed_out).
fn run_command(worktree: &Path, command: &str, timeout: Duration) -> (bool, String, bool) {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(command);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-lc").arg(command);
        c
    };
    cmd.current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (false, format!("cannot run preview command: {e}"), false),
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut log = String::new();
                if let Some(pipe) = child.stdout.take() {
                    use std::io::Read;
                    let mut s = String::new();
                    let mut buf = Vec::new();
                    let _ = std::io::BufReader::new(pipe).read_to_end(&mut buf);
                    s.push_str(&String::from_utf8_lossy(&buf));
                    log.push_str(&s);
                }
                if let Some(pipe) = child.stderr.take() {
                    use std::io::Read;
                    let mut buf = Vec::new();
                    let _ = std::io::BufReader::new(pipe).read_to_end(&mut buf);
                    log.push_str(&String::from_utf8_lossy(&buf));
                }
                return (status.success(), log, false);
            }
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (
                        false,
                        format!(
                            "preview command timed out after {}s",
                            timeout.as_secs()
                        ),
                        true,
                    );
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return (false, format!("waiting for preview command: {e}"), false),
        }
    }
}

/// Minimal glob match for artifact file names: `*` (any run of
/// characters) and `?` (one character). Enough for the patterns
/// people actually write (`*.apk`, `app-*-release.apk`).
fn wildcard_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    // Classic greedy matcher with backtracking on `*`.
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut star_ni = 0usize;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            star_ni = ni;
            pi += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            star_ni += 1;
            ni = star_ni;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Copy every file matching the artifact pattern into the factory's
/// artifact store and describe it for the deployments tab. Handles a
/// plain file path, a directory (all files directly inside it) and
/// wildcard patterns in the file name.
fn collect_artifacts(
    worktree: &Path,
    pattern: &str,
    store_dir: &Path,
) -> Result<Vec<ReleaseArtifact>, String> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Ok(Vec::new());
    }
    let (dir_part, name_part) = match pattern.rsplit_once('/') {
        Some((d, n)) => (d, n),
        None => ("", pattern),
    };
    let dir = if dir_part.is_empty() {
        worktree.to_path_buf()
    } else {
        let joined = worktree.join(dir_part);
        if joined.is_file() {
            // The pattern was actually a plain path.
            return copy_one(&joined, store_dir);
        }
        joined
    };
    if !dir.is_dir() {
        return Err(format!("artifact folder not found: {}", dir.display()));
    }
    let mut found: Vec<PathBuf> = Vec::new();
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("reading {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // A directory pattern with no wildcard means "everything here";
        // a file pattern is matched by name.
        let matches = if name_part.is_empty() || name_part == "*" || !name_part.contains(['*', '?']) {
            name_part.is_empty() || name_part == "*" || wildcard_match(name_part, name)
        } else {
            wildcard_match(name_part, name)
        };
        if matches {
            found.push(path);
        }
    }
    found.sort();
    let mut out = Vec::new();
    for path in found {
        out.extend(copy_one(&path, store_dir)?);
    }
    Ok(out)
}

fn copy_one(path: &Path, store_dir: &Path) -> Result<Vec<ReleaseArtifact>, String> {
    if !path.is_file() {
        return Err(format!("not a file: {}", path.display()));
    }
    std::fs::create_dir_all(store_dir).map_err(|e| format!("creating artifact dir: {e}"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact")
        .to_string();
    // Keep names unique if two builds produced the same file name.
    let mut target = store_dir.join(&name);
    let mut n = 1u32;
    while target.exists() {
        let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name);
        let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
        let candidate = if ext.is_empty() {
            format!("{stem}-{n}")
        } else {
            format!("{stem}-{n}.{ext}")
        };
        target = store_dir.join(candidate);
        n += 1;
    }
    std::fs::copy(path, &target).map_err(|e| format!("copying {}: {e}", path.display()))?;
    let size = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    let kind = ArtifactKind::guess(&name);
    Ok(vec![ReleaseArtifact {
        name: name.clone(),
        kind,
        location: target.display().to_string(),
        size_bytes: size,
    }])
}

/// Factory artifact folder for one release (served by the
/// `/artifacts/{release_id}/{file}` route). Absolute, so the stored
/// release records stay valid whatever the server's working directory is.
pub fn artifact_dir(state: &AppState, release_id: &str) -> PathBuf {
    let base = state
        .config
        .db_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let base = std::fs::canonicalize(&base).unwrap_or_else(|_| {
        if base.is_absolute() {
            base
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(base)
        }
    });
    base.join("artifacts").join(release_id)
}

/// Ticket refs finished but not yet part of a production release —
/// what the deployments tab shows as "on dev, waiting for a release".
///
/// History imported from git is excluded: those commits are already on
/// the repo's branches, so presenting them as "waiting for a release"
/// would be a lie. Only work the factory actually completed counts.
pub fn unreleased_tickets(state: &AppState, project: &Project) -> Vec<String> {
    let prefix = factory_domain::project_ref_prefix(&project.name);
    let released: std::collections::HashSet<String> = state
        .store
        .list_releases()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.project_id == project.id && r.stage == ReleaseStage::Production)
        .flat_map(|r| r.tickets)
        .collect();
    let mut done: Vec<_> = state
        .store
        .list_tickets()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| {
            t.project_id == project.id
                && t.stage == Stage::Done
                && t.number > 0
                && !t.description.contains("imported from git history")
        })
        .collect();
    done.sort_by_key(|t| t.number);
    done.iter()
        .map(|t| t.ticket_ref(&prefix))
        .filter(|r| !r.is_empty() && !released.contains(r))
        .collect()
}

fn active_release(state: &AppState, project_id: &str) -> Option<Release> {
    state.store.list_releases().ok()?.into_iter().find(|r| {
        r.project_id == project_id
            && matches!(r.stage, ReleaseStage::Building | ReleaseStage::Promoting)
    })
}

/// Stage a preview release: merge the integration branch into the
/// preview branch (in a worktree), run the project's preview command,
/// keep its artifacts, and park the release at Preview for a human.
pub fn start_preview(
    state: &AppState,
    project_id: &str,
    title: &str,
) -> Result<Release, String> {
    let project = state
        .store
        .get_project(project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "project not found".to_string())?;
    if let Some(active) = active_release(state, &project.id) {
        return Err(format!(
            "a release is already {} ({}); wait for it to finish",
            active.stage.as_str(),
            active.release_ref(&factory_domain::project_ref_prefix(&project.name))
        ));
    }
    let repo = PathBuf::from(&project.path);
    let cfg = project.profile.deploy.clone();
    let prod = if cfg.prod_branch.trim().is_empty() { "main".to_string() } else { cfg.prod_branch.clone() };
    let integration = cfg.integration_branch.trim().to_string();
    if integration.is_empty() {
        return Err("this project has no integration branch configured (set one on Projects)".into());
    }
    ensure_branch(&repo, &integration, &prod)?;
    ensure_branch(&repo, &cfg.preview_branch, &prod)?;
    let commit = head_of(&repo, &integration)
        .ok_or_else(|| format!("integration branch {integration} has no commits yet"))?;
    let base = head_of(&repo, &prod).unwrap_or_default();
    let number = state
        .store
        .list_releases()
        .unwrap_or_default()
        .iter()
        .filter(|r| r.project_id == project.id)
        .map(|r| r.number)
        .max()
        .unwrap_or(0)
        + 1;
    let now = Utc::now();
    let release = Release {
        id: Uuid::new_v4().to_string(),
        project_id: project.id.clone(),
        number,
        stage: ReleaseStage::Building,
        commit,
        base_commit: base,
        tickets: unreleased_tickets(state, &project),
        title: title.trim().to_string(),
        preview_url: cfg.preview_url.clone(),
        artifacts: Vec::new(),
        log: format!(
            "Merging {integration} into {} and building the preview…",
            cfg.preview_branch
        ),
        created_at: now,
        updated_at: now,
        released_at: None,
    };
    state.store.put_release(&release).map_err(|e| e.to_string())?;

    let st = state.clone();
    let rel = release.clone();
    let crash = release.clone();
    let proj = project.clone();
    tokio::spawn(async move {
        let done = tokio::task::spawn_blocking(move || build_preview(&st, &proj, rel))
            .await
            .unwrap_or_else(|e| {
                let mut r = crash;
                r.stage = ReleaseStage::Failed;
                r.log = format!("preview build crashed: {e}");
                r
            });
        let _ = done;
    });
    // Re-read so the caller sees the stored (Building) record.
    Ok(state
        .store
        .get_release(&release.id)
        .ok()
        .flatten()
        .unwrap_or(release))
}

/// The blocking half of a preview release: merge, build, collect,
/// persist. Never returns an error — failures land in the release.
fn build_preview(state: &AppState, project: &Project, mut release: Release) -> Release {
    let repo = PathBuf::from(&project.path);
    let cfg = project.profile.deploy.clone();
    let mut log = format!(
        "Release {} — merge {} into {} at {}\n",
        release.number,
        &release.commit[..7.min(release.commit.len())],
        cfg.preview_branch,
        Utc::now().format("%Y-%m-%d %H:%M:%S")
    );
    let result = (|| -> Result<(), String> {
        if checked_out_branch(&repo) == cfg.preview_branch {
            return Err(format!(
                "the {} branch is checked out in your working copy — switch to another branch there, then stage the release again",
                cfg.preview_branch
            ));
        }
        // Merge first, in its own throwaway worktree, so the build
        // worktree is created from the *updated* preview branch.
        let merge_wt = repo
            .join(".factory-worktrees")
            .join(format!("merge-release-{}", release.id));
        let merge = merge_commit_into(
            &repo,
            &merge_wt,
            &cfg.preview_branch,
            &release.commit,
            &format!("factory: preview release R{}", release.number),
        );
        match merge {
            Ok(out) => log.push_str(&format!("merge: {}\n", out.trim())),
            Err(e) => {
                // Already-up-to-date counts as done, not as a failure.
                if !e.contains("Already up to date") {
                    return Err(format!("merging into {}: {e}", cfg.preview_branch));
                }
                log.push_str("merge: already up to date\n");
            }
        }
        // A clean checkout of the preview branch for the build itself:
        // created after the merge, so it contains the release commit.
        let wt = ensure_release_worktree(&repo, &release.id, &cfg.preview_branch)?;
        if !cfg.preview_command.trim().is_empty() {
            log.push_str(&format!("\n$ {}\n", cfg.preview_command));
            let (ok, out, _timeout) = run_command(
                &wt,
                &cfg.preview_command,
                Duration::from_secs(PREVIEW_TIMEOUT_SECS),
            );
            log.push_str(&tail(&out, LOG_TAIL_CHARS));
            log.push('\n');
            if !ok {
                return Err("preview command failed (see log)".to_string());
            }
        }
        if !cfg.artifact_glob.trim().is_empty() {
            let store_dir = artifact_dir(state, &release.id);
            match collect_artifacts(&wt, &cfg.artifact_glob, &store_dir) {
                Ok(found) => {
                    if found.is_empty() {
                        log.push_str(&format!(
                            "artifacts: nothing matched {}\n",
                            cfg.artifact_glob
                        ));
                    } else {
                        for a in &found {
                            log.push_str(&format!(
                                "artifact: {} ({} bytes, {})\n",
                                a.name,
                                a.size_bytes,
                                a.kind.as_str()
                            ));
                        }
                        release.artifacts = found;
                    }
                }
                Err(e) => log.push_str(&format!("artifacts: {e}\n")),
            }
        }
        Ok(())
    })();
    cleanup_worktree(&repo, &release.id);
    release.updated_at = Utc::now();
    match result {
        Ok(()) => {
            release.stage = ReleaseStage::Preview;
            log.push_str("\nPreview is ready for review.");
        }
        Err(e) => {
            release.stage = ReleaseStage::Failed;
            log.push_str(&format!("\nFAILED: {e}"));
        }
    }
    release.log = tail(&log, LOG_TAIL_CHARS * 2);
    let _ = state.store.put_release(&release);
    release
}

/// Promote a preview release to production: merge its exact commit
/// into the production branch in a worktree, then mark it released.
pub fn promote(state: &AppState, release_id: &str) -> Result<Release, String> {
    let mut release = state
        .store
        .get_release(release_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "release not found".to_string())?;
    if release.stage != ReleaseStage::Preview {
        return Err(format!(
            "only a Preview release can be promoted (this one is {})",
            release.stage.as_str()
        ));
    }
    let project = state
        .store
        .get_project(&release.project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "project not found".to_string())?;
    release.stage = ReleaseStage::Promoting;
    release.updated_at = Utc::now();
    state.store.put_release(&release).map_err(|e| e.to_string())?;

    let st = state.clone();
    let rel = release.clone();
    let crash = release.clone();
    tokio::spawn(async move {
        let done = tokio::task::spawn_blocking(move || promote_blocking(&st, &project, rel))
            .await
            .unwrap_or_else(|e| {
                let mut r = crash;
                r.stage = ReleaseStage::Failed;
                r.log = format!("promotion crashed: {e}");
                r
            });
        let _ = done;
    });
    Ok(state
        .store
        .get_release(release_id)
        .ok()
        .flatten()
        .unwrap_or(release))
}

fn promote_blocking(state: &AppState, project: &Project, mut release: Release) -> Release {
    let repo = PathBuf::from(&project.path);
    let cfg = project.profile.deploy.clone();
    let prod = if cfg.prod_branch.trim().is_empty() { "main".to_string() } else { cfg.prod_branch.clone() };
    let mut log = format!(
        "Promoting release {} to {prod}\n",
        release.number
    );
    let result = (|| -> Result<(), String> {
        let wt = release_worktree(&repo, &release.id);
        let out = merge_commit_into(
            &repo,
            &wt,
            &prod,
            &release.commit,
            &format!("factory: release R{} to {prod}", release.number),
        )?;
        log.push_str(out.trim());
        log.push('\n');
        Ok(())
    })();
    cleanup_worktree(&repo, &release.id);
    release.updated_at = Utc::now();
    match result {
        Ok(()) => {
            release.stage = ReleaseStage::Production;
            release.released_at = Some(Utc::now());
            release.commit = head_of(&repo, &prod).unwrap_or(release.commit);
            log.push_str("Release is live on production.");
        }
        Err(e) => {
            release.stage = ReleaseStage::Failed;
            log.push_str(&format!("FAILED: {e}"));
        }
    }
    release.log = tail(&log, LOG_TAIL_CHARS * 2);
    let _ = state.store.put_release(&release);
    release
}

/// How far the integration branch is ahead of production, for the
/// deployments page ("3 commits on dev, not released yet"). Scoped to
/// the project's folder when it has one, so commits elsewhere in a
/// monorepo don't inflate the count.
pub fn commits_ahead(project: &Project) -> usize {
    let repo = PathBuf::from(&project.path);
    let cfg = &project.profile.deploy;
    let prod = if cfg.prod_branch.trim().is_empty() { "main" } else { cfg.prod_branch.trim() };
    let integration = cfg.integration_branch.trim();
    if integration.is_empty() || !branch_exists(&repo, integration) || !branch_exists(&repo, prod) {
        return 0;
    }
    let range = format!("{prod}..{integration}");
    let subdir = project.profile.git_subdir.trim();
    let mut args = vec!["rev-list", "--count", &range];
    if !subdir.is_empty() {
        args.push("--");
        args.push(subdir);
    }
    git(&repo, &args)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Recent commits on the integration branch that production doesn't
/// have yet (short sha + subject), for the Local column. Scoped to
/// the project's folder when it has one.
pub fn pending_commits(project: &Project, limit: usize) -> Vec<(String, String)> {
    let repo = PathBuf::from(&project.path);
    let cfg = &project.profile.deploy;
    let prod = if cfg.prod_branch.trim().is_empty() { "main" } else { cfg.prod_branch.trim() };
    let integration = cfg.integration_branch.trim();
    if integration.is_empty() || !branch_exists(&repo, integration) {
        return Vec::new();
    }
    if !branch_exists(&repo, prod) {
        return Vec::new();
    }
    let range = format!("{prod}..{integration}");
    let subdir = project.profile.git_subdir.trim();
    let limit_arg = limit.to_string();
    let mut args = vec!["log", "--oneline", "-n", &limit_arg, &range];
    if !subdir.is_empty() {
        args.push("--");
        args.push(subdir);
    }
    git(&repo, &args)
    .ok()
    .map(|out| {
        out.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let (sha, subject) = l.split_once(' ').unwrap_or((l, ""));
                (sha.to_string(), subject.to_string())
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Delete a release record (the branches and artifacts stay).
pub fn delete_release(state: &AppState, release_id: &str) -> Result<(), String> {
    state
        .store
        .delete_release(release_id)
        .map_err(|e| e.to_string())
}

// Keep the git driver import used even when the worktree helpers above
// are the only thing linking them.
#[allow(dead_code)]
fn _worktree_path_hint(repo: &Path, id: &str) -> PathBuf {
    gitdrv::worktree_path(repo, id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_patterns_match_file_names() {
        assert!(wildcard_match("*.apk", "app-release.apk"));
        assert!(wildcard_match("app-*.apk", "app-1.2-release.apk"));
        assert!(wildcard_match("app-?.apk", "app-1.apk"));
        assert!(!wildcard_match("app-?.apk", "app-12.apk"));
        assert!(wildcard_match("*", "anything.bin"));
        assert!(!wildcard_match("*.apk", "app-release.aab"));
    }

    #[test]
    fn artifact_kinds_are_guessed_from_the_name() {
        assert_eq!(ArtifactKind::guess("app-release.apk"), ArtifactKind::Apk);
        assert_eq!(ArtifactKind::guess("App.IPA"), ArtifactKind::Ipa);
        assert_eq!(
            ArtifactKind::guess("https://preview.example.com"),
            ArtifactKind::Website
        );
        assert_eq!(ArtifactKind::guess("dist/bundle.tar.gz"), ArtifactKind::File);
    }

    // ── git-side behaviour ──

    fn sh(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-C", &dir.display().to_string()])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "factory-deploy-{tag}-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        sh(&dir, &["init", "-q", "-b", "main"]);
        sh(&dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "root"]);
        dir
    }

    fn commit_file(repo: &Path, name: &str, body: &str) {
        std::fs::write(repo.join(name), body).unwrap();
        sh(repo, &["add", "-A"]);
        sh(repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", name]);
    }

    #[test]
    fn merging_a_release_lands_on_the_checked_out_branch() {
        let repo = temp_repo("merge");
        sh(&repo, &["branch", "dev"]);
        sh(&repo, &["checkout", "-q", "dev"]);
        commit_file(&repo, "feature.txt", "work\n");
        let sha = git(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        sh(&repo, &["checkout", "-q", "main"]);
        // Detached worktree target, as the deployments code uses.
        let wt = repo.join(".factory-worktrees").join("release-x");
        merge_commit_into(&repo, &wt, "main", &sha, "factory: release").unwrap();
        assert!(repo.join("feature.txt").is_file(), "release merged into the checkout");
        assert!(checked_out_branch(&repo) == "main", "branch never switched");
    }

    #[test]
    fn merging_over_dirty_work_is_refused_not_forced() {
        let repo = temp_repo("dirty");
        sh(&repo, &["branch", "dev"]);
        sh(&repo, &["checkout", "-q", "dev"]);
        commit_file(&repo, "feature.txt", "work\n");
        let sha = git(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        sh(&repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("scratch.txt"), "human work in progress\n").unwrap();
        let wt = repo.join(".factory-worktrees").join("release-y");
        let err = merge_commit_into(&repo, &wt, "main", &sha, "factory: release")
            .expect_err("dirty checkout must not be merged over");
        assert!(err.contains("uncommitted"), "{err}");
        assert!(
            std::fs::read_to_string(repo.join("scratch.txt"))
                .unwrap()
                .contains("work in progress"),
            "human's file untouched"
        );
    }

    #[test]
    fn merging_into_an_unchecked_out_branch_leaves_the_checkout_alone() {
        let repo = temp_repo("preview");
        sh(&repo, &["branch", "dev"]);
        sh(&repo, &["checkout", "-q", "dev"]);
        commit_file(&repo, "feature.txt", "work\n");
        let sha = git(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        sh(&repo, &["checkout", "-q", "main"]);
        sh(&repo, &["branch", "preview"]);
        let wt = repo.join(".factory-worktrees").join("release-z");
        merge_commit_into(&repo, &wt, "preview", &sha, "factory: preview").unwrap();
        assert!(checked_out_branch(&repo) == "main", "checkout untouched");
        assert!(!repo.join("feature.txt").exists(), "working tree untouched");
        let preview_files = git(&repo, &["ls-tree", "--name-only", "preview"]).unwrap();
        assert!(preview_files.contains("feature.txt"), "preview got the commit");
    }
}
