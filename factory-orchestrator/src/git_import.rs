//! Import a project's git history as factory tickets.
//!
//! Reads `git log` in the project repo, clusters same-topic commits
//! (same conventional type/scope, same day or so — the way a human
//! would have filed the work) and files one ticket per cluster with
//! the real commit dates. Imported commit hashes are remembered in
//! the handoff store (`gitimport:{project_id}`) so re-imports (the
//! "Sync git" button) only pick up commits that landed since.
//!
//! Tracking is two-way and non-destructive: every imported commit
//! gets a **git note** carrying its ticket ref (`LD-42`), written with
//! `git notes add` — commit hashes, history and the working tree are
//! never touched (notes live in `refs/notes/commits`). Noted commits
//! count as tracked even if the factory store is wiped, and the
//! commit→ref map is kept in the handoff store alongside the hashes.

use std::collections::{HashMap, HashSet};
use std::process::Command;

use chrono::{DateTime, Utc};
use factory_domain::{DesignKind, Priority, Project, Stage, Ticket};
use serde::Serialize;

use crate::state::AppState;

/// One file touched by a commit, with its numstat.
#[derive(Clone, Debug, PartialEq)]
pub struct FileStat {
    pub path: String,
    pub add: u32,
    pub del: u32,
}

/// One commit from `git log`.
#[derive(Clone, Debug, PartialEq)]
pub struct GitCommit {
    pub hash: String,
    pub date: DateTime<Utc>,
    pub subject: String,
    pub body: String,
    /// The commit's git note (`git log --show-notes`), e.g. "LD-42"
    /// once the factory has tracked it. Empty when untracked.
    pub notes: String,
    pub files: Vec<FileStat>,
}

#[derive(Debug, Serialize)]
pub struct ImportSummary {
    /// Total commits found in the repo history (in scope).
    pub commits: usize,
    /// Tickets created by this import/sync.
    pub tickets_created: usize,
    /// Clusters skipped because every commit was already tracked.
    pub clusters_skipped: usize,
    /// Total commits mapped to a ticket ref in this scope, all time.
    pub mapped: usize,
    /// Git notes written by this run (one per newly tracked commit).
    pub notes_written: usize,
    /// Git notes that failed to write (tracking still recorded here).
    pub notes_failed: usize,
    /// The folder scope this ran against ("" = whole repo).
    pub subdir: String,
}

const KINDS: &[&str] = &[
    "feat", "fix", "chore", "refactor", "perf", "build", "docs", "test", "style", "ci", "revert",
];

/// Split a commit subject into (conventional kind, scope, remainder).
/// The kind is only honoured when it is a real conventional-commit
/// type, so plain sentences ("Remove collapsing header…") stay whole.
pub fn parse_subject(subject: &str) -> (Option<String>, String, String) {
    let plain = (None, String::new(), subject.trim().to_string());
    let Some(colon) = subject.find(':') else {
        return plain;
    };
    let head = subject[..colon].trim();
    if head.is_empty() || head.contains(char::is_whitespace) {
        return plain;
    }
    let head = head.trim_end_matches('!');
    let (kind_raw, scope) = match head.find('(') {
        Some(open) if head.ends_with(')') => (
            &head[..open],
            head[open + 1..head.len() - 1].trim().to_lowercase(),
        ),
        _ => (head, String::new()),
    };
    let kind = kind_raw.trim().to_lowercase();
    if !KINDS.contains(&kind.as_str()) {
        return plain;
    }
    let rest = subject[colon + 1..].trim().to_string();
    if rest.is_empty() {
        return plain;
    }
    (Some(kind), scope, rest)
}

fn word_tokens(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(|w| w.to_string())
        .collect()
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(b).count() as f64 / a.union(b).count() as f64
}

/// Cluster commits (oldest first) into stretches of one piece of work:
/// consecutive commits merge while they share a conventional
/// type+scope (or, without one, clearly-overlapping subjects), land
/// within ~1.5 days of each other, and the cluster stays small.
pub fn cluster_commits(commits: &[GitCommit]) -> Vec<Vec<usize>> {
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    for (i, c) in commits.iter().enumerate() {
        if cur.is_empty() {
            cur.push(i);
            continue;
        }
        let prev = &commits[*cur.last().unwrap()];
        let (ck, cs, _) = parse_subject(&c.subject);
        let (pk, ps, _) = parse_subject(&prev.subject);
        let gap_days = (c.date - prev.date).num_seconds() as f64 / 86_400.0;
        let span_days = (c.date - commits[cur[0]].date).num_days();
        let words_ok = ck.is_some()
            || jaccard(&word_tokens(&c.subject), &word_tokens(&prev.subject)) >= 0.30;
        if gap_days <= 1.5 && ck == pk && cs == ps && cur.len() < 6 && span_days <= 3 && words_ok {
            cur.push(i);
        } else {
            clusters.push(std::mem::take(&mut cur));
            cur.push(i);
        }
    }
    if !cur.is_empty() {
        clusters.push(cur);
    }
    clusters
}

/// Parse `git log --format=… --numstat` output. The format uses
/// `\x1e` record markers, `\x1f` field separators and an explicit
/// `\x1eNUMSTAT\x1e` marker before each numstat block, so bodies with
/// newlines survive. Commits come back newest first (git's order).
pub fn parse_history_output(out: &str) -> Vec<GitCommit> {
    let mut commits: Vec<GitCommit> = Vec::new();
    let mut cur: Option<GitCommit> = None;
    let mut in_numstat = false;
    for piece in out.split('\u{1e}') {
        if piece.trim() == "NUMSTAT" {
            in_numstat = true;
            continue;
        }
        if let Some(commit) = parse_header_piece(piece) {
            if let Some(done) = cur.take() {
                commits.push(done);
            }
            cur = Some(commit);
            in_numstat = false;
            continue;
        }
        if in_numstat {
            if let Some(c) = cur.as_mut() {
                for line in piece.lines() {
                    // numstat: "<added>\t<deleted>\t<path>" ("-" for binary)
                    let mut parts = line.splitn(3, '\t');
                    let (Some(add), Some(del), Some(path)) =
                        (parts.next(), parts.next(), parts.next())
                    else {
                        continue;
                    };
                    let path = path.trim();
                    if path.is_empty() {
                        continue;
                    }
                    c.files.push(FileStat {
                        path: path.to_string(),
                        add: add.parse().unwrap_or(0),
                        del: del.parse().unwrap_or(0),
                    });
                }
            }
            in_numstat = false;
        }
    }
    if let Some(done) = cur.take() {
        commits.push(done);
    }
    commits
}

fn parse_header_piece(piece: &str) -> Option<GitCommit> {
    let mut fields = piece.split('\u{1f}');
    let hash = fields.next()?.trim();
    if hash.len() < 7 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let date_s = fields.next()?.trim();
    let date: DateTime<Utc> = DateTime::parse_from_rfc3339(date_s).ok()?.with_timezone(&Utc);
    let subject = fields.next()?.trim().to_string();
    if subject.is_empty() {
        return None;
    }
    // Remaining fields: body…, notes, and the format's trailing
    // separator. Pop the trailing separator, then the notes field.
    let mut rest: Vec<&str> = fields.collect();
    if rest.last() == Some(&"") {
        rest.pop();
    }
    let notes = rest.pop().unwrap_or("").trim().to_string();
    let body = rest.join("\u{1f}").trim().to_string();
    Some(GitCommit {
        hash: hash.to_string(),
        date,
        subject,
        body,
        notes,
        files: Vec::new(),
    })
}

/// Clean an import folder scope: "" scopes to the whole repo,
/// otherwise a repo-relative folder like "frontends/laws-diff"
/// (monorepos import just their app). Rejects anything escaping
/// the repo ("..").
pub fn normalize_subdir(subdir: &str) -> Result<String, String> {
    let mut s = subdir.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    let s = s.trim_matches('/').to_string();
    if s.is_empty() {
        return Ok(String::new());
    }
    if s.split('/').any(|seg| seg == "..") {
        return Err(format!(
            "invalid import folder '{subdir}': must be a folder inside the repo"
        ));
    }
    Ok(s)
}

/// Read the history of the repo at `path` (merges excluded), scoped
/// to `subdir` when non-empty (monorepo: only that app's commits).
pub fn read_history(path: &str, subdir: &str) -> Result<Vec<GitCommit>, String> {
    let subdir = normalize_subdir(subdir)?;
    let mut cmd = Command::new("git");
    cmd.args([
        "-C", path, "log", "--no-merges", "--show-notes",
        "--format=%x1e%H%x1f%aI%x1f%s%x1f%b%x1f%N%x1f%x1eNUMSTAT%x1e",
        "--numstat",
    ]);
    if !subdir.is_empty() {
        cmd.arg("--").arg(&subdir);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run git in {path}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first = stderr.lines().next().unwrap_or("git log failed").trim();
        return Err(format!("git log failed in {path}: {first}"));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(parse_history_output(&text))
}

fn clean_title(subject: &str) -> String {
    let (_, _, rest) = parse_subject(subject);
    let mut title = rest.trim().to_string();
    if let Some(first) = title.chars().next() {
        title = first.to_uppercase().collect::<String>() + &title[first.len_utf8()..];
    }
    if title.chars().count() > 95 {
        let cut: String = title.chars().take(92).collect();
        title = match cut.rfind(' ') {
            Some(idx) => format!("{}…", &cut[..idx]),
            None => format!("{cut}…"),
        };
    }
    title
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

fn ticket_size(nfiles: usize, ncommits: usize) -> u32 {
    let mut size = if nfiles >= 12 {
        13
    } else if nfiles >= 5 {
        5
    } else {
        2
    };
    if ncommits >= 4 {
        size = match size {
            2 => 5,
            5 => 13,
            other => other,
        };
    }
    size
}

fn design_need_for(kind: &Option<String>) -> DesignKind {
    match kind.as_deref() {
        Some("feat") | Some("perf") => DesignKind::Full,
        Some("fix") | Some("refactor") => DesignKind::Lightweight,
        _ => DesignKind::Skipped,
    }
}

/// Build the ticket for one cluster (commits oldest first), carrying
/// its per-project tracking number (the `LD-42` ref).
fn build_ticket(project_id: &str, cluster: &[&GitCommit], number: u64, ref_prefix: &str) -> Ticket {
    let last = cluster[cluster.len() - 1];
    let first = cluster[0];
    let (kind, _, _) = parse_subject(&last.subject);
    let title = clean_title(&last.subject);

    let mut file_lines: HashMap<&str, u64> = HashMap::new();
    for c in cluster {
        for f in &c.files {
            *file_lines.entry(&f.path).or_insert(0) += (f.add + f.del) as u64;
        }
    }
    let mut paths: Vec<(&str, u64)> = file_lines.into_iter().collect();
    paths.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let ref_label = if number > 0 && !ref_prefix.is_empty() {
        format!("{ref_prefix}-{number}")
    } else {
        String::new()
    };
    let mut desc = if ref_label.is_empty() {
        String::from("Imported from git history.\n\nCommits:")
    } else {
        format!("Ref {ref_label} — imported from git history.\n\nCommits:")
    };
    for c in cluster {
        desc.push_str(&format!("\n• {} {}", &c.hash[..7.min(c.hash.len())], c.subject));
        if !c.body.is_empty() {
            let body: String = c.body.split_whitespace().collect::<Vec<_>>().join(" ");
            desc.push_str(&format!("\n  {}", truncate_chars(&body, 400)));
        }
    }
    let shown: Vec<&str> = paths.iter().take(12).map(|(p, _)| *p).collect();
    desc.push_str(&format!("\n\nFiles touched ({}): {}", paths.len(), shown.join(", ")));
    if paths.len() > 12 {
        desc.push_str(&format!(" …and {} more", paths.len() - 12));
    }
    if !ref_label.is_empty() {
        desc.push_str(&format!(
            "\n\nTracking: each commit above carries a git note reading \"{ref_label}\" \
             (see it with `git log --show-notes`). Sync git re-scans the repo and \
             files tickets for commits that have no ticket yet."
        ));
    }

    let mut t = Ticket::new(
        uuid::Uuid::new_v4().to_string(),
        title.clone(),
        project_id.to_string(),
        ticket_size(paths.len(), cluster.len()),
        if paths.len() >= 12 { Priority::High } else { Priority::Normal },
    );
    t.description = desc;
    t.constraints =
        "Existing stack and patterns only; no new frameworks or third-party CDNs for app data."
            .to_string();
    t.acceptance_criteria = vec![title.trim_end_matches('.').to_string()];
    t.stage = Stage::Done;
    t.design_need = Some(design_need_for(&kind));
    t.pm_checklist_met = true;
    t.number = number;
    t.created_at = first.date;
    t.updated_at = last.date;
    t
}

/// Imported history is *done* work: every commit-derived ticket sits in
/// Done so the board only shows what agents are actually doing. Older
/// imports could park a few of them in live stages (an experiment that
/// made the board look busy); those never had a run, so nothing will
/// ever move them — put them back where history belongs.
fn repair_imported_stages(state: &AppState, project: &Project) -> usize {
    let mut repaired = 0usize;
    for mut t in state.store.list_tickets().unwrap_or_default() {
        if t.project_id != project.id
            || t.stage == Stage::Done
            || !t.description.starts_with("Ref ")
            || !t.description.contains("imported from git history")
        {
            continue;
        }
        if !state.store.runs_for_ticket(&t.id).unwrap_or_default().is_empty() {
            continue;
        }
        t.stage = Stage::Done;
        t.updated_at = Utc::now();
        if state.store.put_ticket(&t).is_ok() {
            repaired += 1;
        }
    }
    repaired
}

/// The tracking ref carried by a commit's git note, when the note's
/// first line is exactly a ref like `LD-42` (1–4 uppercase letters,
/// dash, number). Anything else is a human's own note — not ours.
pub fn note_ref(notes: &str) -> Option<String> {
    let first = notes.lines().next()?.trim();
    let (head, num) = first.split_once('-')?;
    if head.is_empty()
        || head.len() > 4
        || !head.chars().all(|c| c.is_ascii_uppercase())
        || num.is_empty()
        || !num.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(first.to_string())
}

/// Attach `ref_label` (e.g. "LD-42") to a commit as a git note.
/// Non-destructive: notes live in `refs/notes/commits`, the commit,
/// history and working tree are untouched. Best-effort — the factory
/// store keeps the mapping even if this fails (e.g. no git identity).
fn write_git_note(path: &str, hash: &str, ref_label: &str) -> bool {
    Command::new("git")
        .args(["-C", path, "notes", "add", "-f", "-m", ref_label, hash])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Stored tracking state for one import scope: the set of tracked
/// commit hashes plus the commit→ref map. Parses both the current
/// object form and the legacy plain hash-array form.
fn parse_tracking(value: Option<serde_json::Value>) -> (HashSet<String>, HashMap<String, String>) {
    let mut hashes: HashSet<String> = HashSet::new();
    let mut refs: HashMap<String, String> = HashMap::new();
    let Some(v) = value else { return (hashes, refs) };
    if let Some(arr) = v.as_array() {
        for h in arr.iter().filter_map(|x| x.as_str()) {
            hashes.insert(h.to_string());
        }
    } else if let Some(obj) = v.as_object() {
        if let Some(arr) = obj.get("hashes").and_then(|x| x.as_array()) {
            for h in arr.iter().filter_map(|x| x.as_str()) {
                hashes.insert(h.to_string());
            }
        }
        if let Some(map) = obj.get("refs").and_then(|x| x.as_object()) {
            for (h, r) in map {
                if let Some(r) = r.as_str() {
                    refs.insert(h.clone(), r.to_string());
                    hashes.insert(h.clone());
                }
            }
        }
    }
    (hashes, refs)
}

fn store_tracking(
    state: &AppState,
    key: &str,
    imported: &HashSet<String>,
    refs: &HashMap<String, String>,
) -> Result<(), String> {
    let hashes: Vec<serde_json::Value> = imported
        .iter()
        .map(|h| serde_json::Value::String(h.clone()))
        .collect();
    let refs_obj: serde_json::Map<String, serde_json::Value> = refs
        .iter()
        .map(|(h, r)| (h.clone(), serde_json::Value::String(r.clone())))
        .collect();
    let value = serde_json::json!({ "hashes": hashes, "refs": refs_obj });
    state
        .store
        .put_handoff(key, &value)
        .map_err(|e| format!("remembering imported commits: {e}"))
}

/// One commit→ticket resolution, for `GET /api/projects/{id}/git-ref/{hash}`.
#[derive(Debug, Serialize)]
pub struct CommitLookup {
    pub hash: String,
    pub ref_label: String,
    pub ticket_id: String,
    pub title: String,
}

/// Resolve a commit hash (full or ≥7-char prefix) to its ticket ref
/// via the stored commit→ref map (whole-repo and profile scopes),
/// falling back to scanning ticket descriptions.
pub fn lookup_commit(state: &AppState, project: &Project, prefix: &str) -> Option<CommitLookup> {
    let prefix = prefix.trim().to_ascii_lowercase();
    if prefix.len() < 7 || !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut keys = vec![format!("gitimport:{}", project.id)];
    if !project.profile.git_subdir.is_empty() {
        if let Ok(sub) = normalize_subdir(&project.profile.git_subdir) {
            if !sub.is_empty() {
                keys.push(format!("gitimport:{}:{}", project.id, sub));
            }
        }
    }
    let mut refs: HashMap<String, String> = HashMap::new();
    for k in &keys {
        let (_, r) = parse_tracking(state.store.get_handoff(k).ok().flatten());
        refs.extend(r);
    }
    let ref_prefix = factory_domain::project_ref_prefix(&project.name);
    let tickets: Vec<Ticket> = state
        .store
        .list_tickets()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.project_id == project.id && t.number > 0)
        .collect();
    let resolve = |hash: String, ref_label: String| -> CommitLookup {
        let t = tickets.iter().find(|t| t.ticket_ref(&ref_prefix) == ref_label);
        CommitLookup {
            hash,
            ref_label,
            ticket_id: t.map(|t| t.id.clone()).unwrap_or_default(),
            title: t.map(|t| t.title.clone()).unwrap_or_default(),
        }
    };
    if let Some((hash, r)) = refs.iter().find(|(h, _)| h.starts_with(&prefix)) {
        return Some(resolve(hash.clone(), r.clone()));
    }
    tickets
        .iter()
        .find(|t| t.description.contains(&prefix))
        .map(|t| resolve(prefix.clone(), t.ticket_ref(&ref_prefix)))
}

/// Import (or sync) `project`'s git history into tickets. Idempotent:
/// commits already tracked — in this store or by a git note carrying
/// a ref — never get a second ticket; only untracked commits in a
/// cluster are filed, numbered next in the project's sequence.
pub fn import_project_history(
    state: &AppState,
    project: &Project,
    subdir: &str,
) -> Result<ImportSummary, String> {
    let subdir = normalize_subdir(subdir)?;
    let mut commits = read_history(&project.path, &subdir)?;
    if commits.is_empty() {
        return Err(format!(
            "no commits found in {}{}",
            project.path,
            if subdir.is_empty() {
                String::new()
            } else {
                format!(" under {subdir}")
            }
        ));
    }
    commits.sort_by_key(|c| c.date); // oldest first (stable)

    // Dedup is per scope: a whole-repo import and a folder import
    // remember their commits separately.
    let key = if subdir.is_empty() {
        format!("gitimport:{}", project.id)
    } else {
        format!("gitimport:{}:{}", project.id, subdir)
    };
    let (mut imported, mut refs) =
        parse_tracking(state.store.get_handoff(&key).ok().flatten());
    // Git notes are the in-repo memory: a commit noted with a ref is
    // tracked even if this store lost its copy (fresh DB, other
    // checkout of the factory, …).
    for c in &commits {
        if let Some(r) = note_ref(&c.notes) {
            imported.insert(c.hash.clone());
            refs.entry(c.hash.clone()).or_insert(r);
        }
    }
    let ref_prefix = factory_domain::project_ref_prefix(&project.name);
    let project_tickets: Vec<Ticket> = state
        .store
        .list_tickets()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.project_id == project.id)
        .collect();
    // Backfill refs for commits tracked before the commit→ref map
    // existed: their tickets' descriptions list the short hashes.
    if !ref_prefix.is_empty() {
        for c in &commits {
            if imported.contains(&c.hash) && !refs.contains_key(&c.hash) {
                let short = &c.hash[..7.min(c.hash.len())];
                if let Some(t) = project_tickets
                    .iter()
                    .find(|t| t.number > 0 && t.description.contains(short))
                {
                    refs.insert(c.hash.clone(), t.ticket_ref(&ref_prefix));
                }
            }
        }
    }

    // Cluster the full history, then file tickets only for each
    // cluster's still-untracked commits — a synced commit that joins
    // an old cluster never steals the earlier commits' refs.
    let clusters = cluster_commits(&commits);
    let mut new_clusters: Vec<Vec<usize>> = Vec::new();
    let mut skipped = 0usize;
    for cl in &clusters {
        let untracked: Vec<usize> = cl
            .iter()
            .copied()
            .filter(|&i| !imported.contains(&commits[i].hash))
            .collect();
        if untracked.is_empty() {
            skipped += 1;
        } else {
            new_clusters.push(untracked);
        }
    }

    // Number new tickets sequentially after the project's existing
    // ones, oldest cluster first — so refs read chronologically.
    let mut next_number = project_tickets.iter().map(|t| t.number).max().unwrap_or(0) + 1;
    let tickets: Vec<Ticket> = new_clusters
        .iter()
        .map(|cl| {
            let refs: Vec<&GitCommit> = cl.iter().map(|&i| &commits[i]).collect();
            let t = build_ticket(&project.id, &refs, next_number, &ref_prefix);
            next_number += 1;
            t
        })
        .collect();
    repair_imported_stages(state, project);

    let created = tickets.len();
    for t in &tickets {
        state
            .store
            .put_ticket(t)
            .map_err(|e| format!("storing imported ticket {}: {e}", t.id))?;
    }
    // Remember the mapping, then stamp every mapped commit that
    // doesn't carry its ref note yet — new tickets' commits now, and
    // older tracked commits on the first sync after this existed
    // (non-destructive; failures don't lose factory-side tracking).
    for (t, cl) in tickets.iter().zip(new_clusters.iter()) {
        let ref_label = t.ticket_ref(&ref_prefix);
        for &i in cl {
            imported.insert(commits[i].hash.clone());
            if !ref_label.is_empty() {
                refs.insert(commits[i].hash.clone(), ref_label.clone());
            }
        }
    }
    let mut notes_written = 0usize;
    let mut notes_failed = 0usize;
    for c in &commits {
        if let Some(r) = refs.get(&c.hash) {
            if note_ref(&c.notes).as_deref() != Some(r.as_str()) {
                if write_git_note(&project.path, &c.hash, r) {
                    notes_written += 1;
                } else {
                    notes_failed += 1;
                }
            }
        }
    }
    store_tracking(state, &key, &imported, &refs)?;
    // Remember the folder scope on the project so the Sync git
    // button (and future imports) keep scanning the same app.
    if project.profile.git_subdir != subdir {
        let mut updated = project.clone();
        updated.profile.git_subdir = subdir.clone();
        let _ = state.store.put_project(&updated);
    }

    if created > 0 {
        state.broadcast(
            "",
            "",
            &format!(
                "git import: {created} tickets from {} commits in {}",
                commits.len(),
                project.name
            ),
            true,
        );
    }
    Ok(ImportSummary {
        commits: commits.len(),
        tickets_created: created,
        clusters_skipped: skipped,
        mapped: refs.len(),
        notes_written,
        notes_failed,
        subdir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn commit(hash: &str, day: i64, subject: &str) -> GitCommit {
        GitCommit {
            hash: hash.to_string(),
            date: Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()
                + chrono::Duration::days(day),
            subject: subject.to_string(),
            body: String::new(),
            notes: String::new(),
            files: Vec::new(),
        }
    }

    #[test]
    fn parse_subject_kinds() {
        assert_eq!(
            parse_subject("fix(diff): header count no longer changes"),
            (Some("fix".into()), "diff".into(), "header count no longer changes".into())
        );
        assert_eq!(
            parse_subject("feat: SSR hydration for law pages"),
            (Some("feat".into()), "".into(), "SSR hydration for law pages".into())
        );
        assert_eq!(
            parse_subject("Remove collapsing header; search scrolls naturally"),
            (None, "".into(), "Remove collapsing header; search scrolls naturally".into())
        );
        // a colon inside a plain sentence is not a conventional prefix
        assert_eq!(parse_subject("Note: see http://example.test/x").0, None);
    }

    #[test]
    fn parse_history_fixture() {
        let out = concat!(
            "\u{1e}aaaaaaa1111111\u{1f}2026-11-25T10:00:00+01:00\u{1f}fix(diff): header count\u{1f}body line one\nline two\u{1f}LD-42\u{1f}\u{1e}NUMSTAT\u{1e}",
            "\n3\t1\tfrontends/laws-diff/src/app/page.tsx\n-\t-\tpublic/logo.png\n",
            "\u{1e}bbbbbbb2222222\u{1f}2026-11-24T09:00:00+01:00\u{1f}feat: initial law page\u{1f}\u{1f}\u{1f}\u{1e}NUMSTAT\u{1e}",
            "\n10\t0\tREADME.md\n",
        );
        let commits = parse_history_output(out);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].subject, "fix(diff): header count");
        assert_eq!(commits[0].body, "body line one\nline two");
        assert_eq!(commits[0].notes, "LD-42");
        assert_eq!(commits[1].notes, "");
        assert_eq!(commits[0].files.len(), 2);
        assert_eq!(commits[0].files[0].path, "frontends/laws-diff/src/app/page.tsx");
        assert_eq!((commits[0].files[0].add, commits[0].files[0].del), (3, 1));
        assert_eq!(commits[0].files[1].add, 0); // binary "-" counts as 0
        assert_eq!(commits[1].subject, "feat: initial law page");
        assert_eq!(commits[1].files.len(), 1);
    }

    #[test]
    fn clusters_same_day_same_scope() {
        let commits = vec![
            commit("a", 0, "fix(diff): header count changes"),
            commit("b", 0, "fix(diff): header label is one text node"),
            commit("c", 0, "fix(diff): position reads 2 od 5"),
            commit("d", 2, "feat: map UI"),
            commit("e", 9, "fix(diff): late header tweak"),
        ];
        let clusters = cluster_commits(&commits);
        assert_eq!(clusters.len(), 3);
        assert_eq!(clusters[0].len(), 3);
        assert_eq!(clusters[2].len(), 1);
    }

    #[test]
    fn clean_titles() {
        assert_eq!(clean_title("fix(diff): the header count no longer changes"), "The header count no longer changes");
        assert_eq!(clean_title("Add Wolt addon"), "Add Wolt addon");
        let long = clean_title("feat: a very long subject line that keeps going and going and going past ninety five characters for sure yes indeed");
        assert!(long.chars().count() <= 96 && long.ends_with('…'));
    }

    #[test]
    fn normalize_subdir_rules() {
        assert_eq!(normalize_subdir("").unwrap(), "");
        assert_eq!(normalize_subdir("frontends/laws-diff").unwrap(), "frontends/laws-diff");
        assert_eq!(normalize_subdir("./frontends/laws-diff/").unwrap(), "frontends/laws-diff");
        assert_eq!(normalize_subdir("frontends\\laws-diff").unwrap(), "frontends/laws-diff");
        assert!(normalize_subdir("../outside").is_err());
        assert!(normalize_subdir("a/../../b").is_err());
    }

    #[test]
    fn note_ref_rules() {
        assert_eq!(note_ref("LD-42").as_deref(), Some("LD-42"));
        assert_eq!(note_ref("LD-42\nmore human text").as_deref(), Some("LD-42"));
        assert_eq!(note_ref(""), None);
        assert_eq!(note_ref("a human note"), None);
        assert_eq!(note_ref("ld-42"), None);
        assert_eq!(note_ref("TOOLONG-1"), None);
        assert_eq!(note_ref("LD-x"), None);
    }

    #[test]
    fn builds_ticket_fields() {
        let mut c1 = commit("abc1234deadbeef", 0, "feat(map): add street map");
        c1.files = vec![FileStat { path: "src/map.ts".into(), add: 40, del: 2 }];
        let c2 = commit("def5678deadbeef", 0, "feat(map): wire pins");
        let t = build_ticket("p-1", &[&c1, &c2], 7, "LD");
        assert_eq!(t.title, "Wire pins");
        assert_eq!(t.number, 7);
        assert!(t.description.starts_with("Ref LD-7"));
        assert_eq!(t.stage, Stage::Done);
        assert_eq!(t.design_need, Some(DesignKind::Full));
        assert!(t.pm_checklist_met);
        assert!(t.description.contains("src/map.ts"));
        assert!(t.description.contains("abc1234"));
    }
}
