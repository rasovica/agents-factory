//! Import a project's git history as factory tickets.
//!
//! Reads `git log` in the project repo, clusters same-topic commits
//! (same conventional type/scope, same day or so — the way a human
//! would have filed the work) and files one ticket per cluster with
//! the real commit dates. Imported commit hashes are remembered in
//! the handoff store (`gitimport:{project_id}`) so re-imports only
//! pick up commits that landed since.

use std::collections::{HashMap, HashSet};
use std::process::Command;

use chrono::{DateTime, Utc};
use factory_domain::{DesignKind, Priority, Project, Size, Stage, Ticket};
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
    pub files: Vec<FileStat>,
}

#[derive(Debug, Serialize)]
pub struct ImportSummary {
    /// Total commits found in the repo history.
    pub commits: usize,
    /// Tickets created by this import.
    pub tickets_created: usize,
    /// Clusters skipped because every commit was already imported.
    pub clusters_skipped: usize,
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
    let body = fields.collect::<Vec<_>>().join("\u{1f}");
    let body = body.trim_end_matches('\u{1f}').trim().to_string();
    Some(GitCommit {
        hash: hash.to_string(),
        date,
        subject,
        body,
        files: Vec::new(),
    })
}

/// Read the full history of the repo at `path` (merges excluded).
pub fn read_history(path: &str) -> Result<Vec<GitCommit>, String> {
    let out = Command::new("git")
        .args([
            "-C", path, "log", "--no-merges",
            "--format=%x1e%H%x1f%aI%x1f%s%x1f%b%x1f%x1eNUMSTAT%x1e",
            "--numstat",
        ])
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

fn ticket_size(nfiles: usize, ncommits: usize) -> Size {
    let mut size = if nfiles >= 12 {
        Size::L
    } else if nfiles >= 5 {
        Size::M
    } else {
        Size::S
    };
    if ncommits >= 4 {
        size = match size {
            Size::S => Size::M,
            Size::M => Size::L,
            Size::L => Size::L,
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

/// When `spread` is set, park the most recent imported work across the
/// board's live stages instead of everything landing in Done — the
/// fastest way to see what a working board feels like.
fn spread_stages(tickets: &mut [Ticket], clusters: &[Vec<usize>]) {
    // tickets are in cluster order (oldest first); walk newest first.
    let newest_first: Vec<usize> = (0..tickets.len()).rev().collect();
    let slots = [
        Stage::Intake,
        Stage::DesignReview,
        Stage::HumanReview,
        Stage::Dev,
        Stage::Qa,
        Stage::NeedsGrilling,
        Stage::FixLoop,
    ];
    for (slot, &idx) in slots.iter().zip(newest_first.iter()) {
        tickets[idx].stage = *slot;
    }
    // One or two older stretches still blocked, mid-history.
    let n = tickets.len();
    for frac in [0.45_f64, 0.70] {
        let start = (n as f64 * frac) as usize;
        for idx in start..(start + 40).min(n) {
            if tickets[idx].stage == Stage::Done && (2..=6).contains(&clusters[idx].len()) {
                tickets[idx].stage = Stage::Blocked;
                break;
            }
        }
    }
}

/// Import `project`'s git history into tickets. Idempotent: clusters
/// whose commits are all already imported are skipped.
pub fn import_project_history(
    state: &AppState,
    project: &Project,
    spread: bool,
) -> Result<ImportSummary, String> {
    let mut commits = read_history(&project.path)?;
    if commits.is_empty() {
        return Err(format!("no commits found in {}", project.path));
    }
    commits.sort_by_key(|c| c.date); // oldest first (stable)

    let key = format!("gitimport:{}", project.id);
    let mut imported: HashSet<String> = state
        .store
        .get_handoff(&key)
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let clusters = cluster_commits(&commits);
    let mut new_clusters: Vec<Vec<usize>> = Vec::new();
    let mut skipped = 0usize;
    for cl in &clusters {
        if cl.iter().all(|&i| imported.contains(&commits[i].hash)) {
            skipped += 1;
        } else {
            new_clusters.push(cl.clone());
        }
    }

    // Number new tickets sequentially after the project's existing
    // ones, oldest cluster first — so refs read chronologically.
    let ref_prefix = factory_domain::project_ref_prefix(&project.name);
    let mut next_number = state
        .store
        .list_tickets()
        .unwrap_or_default()
        .iter()
        .filter(|t| t.project_id == project.id)
        .map(|t| t.number)
        .max()
        .unwrap_or(0)
        + 1;
    let mut tickets: Vec<Ticket> = new_clusters
        .iter()
        .map(|cl| {
            let refs: Vec<&GitCommit> = cl.iter().map(|&i| &commits[i]).collect();
            let t = build_ticket(&project.id, &refs, next_number, &ref_prefix);
            next_number += 1;
            t
        })
        .collect();
    if spread && !tickets.is_empty() {
        spread_stages(&mut tickets, &new_clusters);
    }

    let created = tickets.len();
    for t in &tickets {
        state
            .store
            .put_ticket(t)
            .map_err(|e| format!("storing imported ticket {}: {e}", t.id))?;
    }
    for cl in &new_clusters {
        for &i in cl {
            imported.insert(commits[i].hash.clone());
        }
    }
    let hashes: Vec<serde_json::Value> =
        imported.iter().map(|h| serde_json::Value::String(h.clone())).collect();
    state
        .store
        .put_handoff(&key, &serde_json::Value::Array(hashes))
        .map_err(|e| format!("remembering imported commits: {e}"))?;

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
            "\u{1e}aaaaaaa1111111\u{1f}2026-11-25T10:00:00+01:00\u{1f}fix(diff): header count\u{1f}body line one\nline two\u{1f}\u{1e}NUMSTAT\u{1e}",
            "\n3\t1\tfrontends/laws-diff/src/app/page.tsx\n-\t-\tpublic/logo.png\n",
            "\u{1e}bbbbbbb2222222\u{1f}2026-11-24T09:00:00+01:00\u{1f}feat: initial law page\u{1f}\u{1f}\u{1e}NUMSTAT\u{1e}",
            "\n10\t0\tREADME.md\n",
        );
        let commits = parse_history_output(out);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].subject, "fix(diff): header count");
        assert_eq!(commits[0].body, "body line one\nline two");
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
