//! Secret-pattern scanning for outbound router requests and agent tool use.
//!
//! The router scans every outbound request and blocks secret-pattern content.
//! The agent uses the file denylist to refuse reading .env/key/secret files.
//! This module provides the shared pattern matching.

use regex::Regex;
use std::sync::OnceLock;

#[derive(Clone, Debug)]
pub struct SecretMatch {
    pub pattern: String,
    pub text: String,
    pub severity: u8,
}

static SECRET_REGEX: OnceLock<Vec<Regex>> = OnceLock::new();

fn secret_regexes() -> &'static Vec<Regex> {
    SECRET_REGEX.get_or_init(|| {
        vec![
            Regex::new(r"(?i)(ghp|github_pat)_[A-Za-z0-9_]{20,}").unwrap(),
            Regex::new(r"(?i)sk-[A-Za-z0-9\-_]{20,}").unwrap(),
            Regex::new(r"-----BEGIN (RSA |EC |OPENSSH |PGP )?PRIVATE KEY-----").unwrap(),
            Regex::new(r"(?i)aws_access_key_id\s*[:=]\s*[A-Za-z0-9/+=]{16,}").unwrap(),
            Regex::new(r"(?i)aws_secret_access_key\s*[:=]\s*[A-Za-z0-9/+=]{16,}").unwrap(),
            Regex::new(r#"(?i)api[_-]?key\s*[:=]\s*['\"][A-Za-z0-9_\-]{16,}['\"]"#).unwrap(),
            Regex::new(r"(?i)bearer\s+[A-Za-z0-9_\.\-]{20,}").unwrap(),
            Regex::new(r#"(?i)password\s*[:=]\s*['\"]?[^\s'\"]{6,}"#).unwrap(),
            Regex::new(r"AKIA[0-9A-Z]{16}").unwrap(),
            Regex::new(r"xox[baprs]-[A-Za-z0-9\-]{10,}").unwrap(),
            Regex::new(r"(?i)postgres(ql)?://[^:\s]+:[^@\s]+@").unwrap(),
            Regex::new(r"(?i)mysql://[^:\s]+:[^@\s]+@").unwrap(),
            Regex::new(r"(?i)mongodb(\+srv)?://[^:\s]+:[^@\s]+@").unwrap(),
            Regex::new(r"(?i)redis://:[^@\s]+@").unwrap(),
            Regex::new(r"(?i)ssh-rsa\s+AAAA[A-Za-z0-9+/=]{20,}").unwrap(),
            Regex::new(r"(?i)ssh-ed25519\s+AAAA[A-Za-z0-9+/=]{20,}").unwrap(),
        ]
    })
}

/// Scan text for secret patterns. Returns matches (empty vec = clean).
pub fn scan_text(text: &str) -> Vec<SecretMatch> {
    let mut matches = Vec::new();
    for re in secret_regexes() {
        for m in re.find_iter(text) {
            matches.push(SecretMatch {
                pattern: re.as_str().to_string(),
                text: m.as_str().to_string(),
                severity: 9,
            });
        }
    }
    matches
}

/// Returns true if any secret pattern is found in the text.
pub fn contains_secret(text: &str) -> bool {
    !scan_text(text).is_empty()
}

/// True when `path` is a committed test/fixture file (e.g.
/// `factory-orchestrator/tests/e2e_mock_provider.rs`). Such files
/// legitimately contain fake key-shaped literals — the tests exist to
/// prove detection works — so blocking an agent run for *reading* them
/// is a false positive that breaks legitimate design/dev work. Agents
/// may read them with matches redacted (see [`redact_secrets`]); the
/// values still never enter model context, and credential *files*
/// ([`is_secret_file`]) remain refused everywhere, tests included.
pub fn is_test_fixture_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').collect();
    if segments.iter().any(|s| *s == "tests") {
        return true;
    }
    let base = segments.last().copied().unwrap_or("");
    base.contains("_test") || base.starts_with("test_") || base.contains("mock") || base.contains("fixture")
}

/// True when `path` looks like a source-code file (by extension).
/// Source files routinely contain secret-*shaped* test literals inside
/// `#[cfg(test)]` modules and test helpers (e.g. the router test that
/// proves `api_key = "sk-..."` is blocked outbound) — those are fake
/// values in committed code, and blocking a run for reading them is a
/// false positive that keeps breaking agent runs on this very repo.
/// Reads of source files therefore redact matches instead of blocking
/// (see [`redact_secrets`]); data/config files (`.txt`, `.json`,
/// `.yaml`, `.toml`, extensionless dumps, …) still hard-block, as do
/// credential *files* everywhere ([`is_secret_file`]).
pub fn is_source_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    match base.rsplit('.').next() {
        Some(ext) if ext != base => matches!(
            ext.to_ascii_lowercase().as_str(),
            "rs" | "py" | "js" | "jsx" | "ts" | "tsx" | "go" | "java" | "c" | "h"
                | "cpp" | "hpp" | "cs" | "rb" | "md" | "sh" | "ps1" | "sql" | "html" | "css"
        ),
        _ => false,
    }
}

/// Replace every secret-pattern match with `[redacted-secret]`, keeping
/// the surrounding text readable (signatures, structure, comments).
pub fn redact_secrets(text: &str) -> String {
    let mut out = text.to_string();
    for re in secret_regexes() {
        out = re.replace_all(&out, "[redacted-secret]").into_owned();
    }
    out
}

/// Secret file denylist for the agent's read tool.
/// Resolved against path components (not substrings) to avoid false positives.
pub fn is_secret_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit(&['/', '\\']).next().unwrap_or(&lower);

    if base == ".env" || base.starts_with(".env.") {
        return true;
    }
    if base == "credentials" || base == "credentials.json" || base == "credentials.toml" {
        return true;
    }
    if lower.contains(".pem") || lower.contains(".key") {
        return true;
    }
    if base.starts_with("id_rsa") || base.starts_with("id_ed25519") || base.starts_with("id_dsa") || base.starts_with("id_ecdsa") {
        return true;
    }
    if lower.contains("secret") && (base.ends_with(".json") || base.ends_with(".yaml") || base.ends_with(".yml") || base.ends_with(".toml")) {
        return true;
    }
    if base == ".netrc" || base == ".npmrc" || base == ".pypirc" {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_github_token() {
        let text = "token: ghp_1234567890abcdefghijklmnopqrstuv";
        assert!(contains_secret(text));
    }

    #[test]
    fn detects_openai_key() {
        let text = "OPENAI_API_KEY=sk-1234567890abcdefghijklmnopqrst";
        assert!(contains_secret(text));
    }

    #[test]
    fn detects_aws_key() {
        let text = "aws_access_key_id = AKIAIOSFODNN7EXAMPLE";
        assert!(contains_secret(text));
    }

    #[test]
    fn detects_private_key_block() {
        let text = "-----BEGIN RSA PRIVATE KEY-----\nMIIE...";
        assert!(contains_secret(text));
    }

    #[test]
    fn detects_postgres_url() {
        let text = "DATABASE_URL=postgres://user:secretpassword@localhost/db";
        assert!(contains_secret(text));
    }

    #[test]
    fn clean_code_passes() {
        let text = "fn main() { println!(\"hello world\"); }";
        assert!(!contains_secret(text));
    }

    #[test]
    fn test_fixture_paths_recognised() {
        // The e2e fixture that kept blocking Designer runs.
        assert!(is_test_fixture_path("factory-orchestrator/tests/e2e_mock_provider.rs"));
        assert!(is_test_fixture_path("cr/tests/foo.rs"));
        assert!(is_test_fixture_path("cr\\tests\\foo.rs"));
        assert!(is_test_fixture_path("src/network_test.rs"));
        assert!(is_test_fixture_path("src/mock_provider.rs"));
        // Planted worktree secrets and normal sources are NOT fixtures.
        assert!(!is_test_fixture_path("notes.txt"));
        assert!(!is_test_fixture_path("src/main.rs"));
        assert!(!is_test_fixture_path("factory-agent/src/main.rs"));
    }

    #[test]
    fn source_paths_recognised_data_paths_not() {
        // Source files (incl. the router file whose #[cfg(test)] literal
        // blocked a Dev run) redact instead of blocking.
        assert!(is_source_path("factory-router/src/proxy.rs"));
        assert!(is_source_path("factory-agent/src/main.rs"));
        assert!(is_source_path("app.py"));
        assert!(is_source_path("web/main.ts"));
        assert!(is_source_path("README.md"));
        // Data/config/dump files still hard-block on secret-shaped content.
        assert!(!is_source_path("notes.txt"));
        assert!(!is_source_path("config.json"));
        assert!(!is_source_path("settings.yaml"));
        assert!(!is_source_path("profile.toml"));
        assert!(!is_source_path("dump"));
        assert!(!is_source_path(".env"));
    }

    #[test]
    fn redaction_removes_fixture_literals_but_keeps_structure() {
        // Exact literals from factory-orchestrator/tests/e2e_mock_provider.rs.
        let text = "b.contains sk-live-1234567890abcdef; \"api_key\": \"mock-key\"; fn main() {}";
        let redacted = redact_secrets(text);
        assert!(!redacted.contains("sk-live-1234567890abcdef"), "raw fake key must not survive: {redacted}");
        assert!(!contains_secret(&redacted), "redacted text must be clean: {redacted}");
        assert!(redacted.contains("fn main() {}"), "surrounding code stays readable: {redacted}");
        assert!(redacted.contains("[redacted-secret]"), "match replaced by marker: {redacted}");
        // factory-router/src/proxy.rs test literal (blocked a Dev run).
        let proxy = redact_secrets("chat_body(\"api_key = \\\"sk-1234567890abcdefghijklmnopqrst\\\"\")");
        assert!(!contains_secret(&proxy), "proxy.rs literal must redact clean: {proxy}");
        assert!(proxy.contains("chat_body("), "call site stays readable: {proxy}");
    }

    #[test]
    fn secret_files_detected() {
        assert!(is_secret_file(".env"));
        assert!(is_secret_file(".env.production"));
        assert!(is_secret_file("config/prod.pem"));
        assert!(is_secret_file("~/.ssh/id_rsa"));
        assert!(!is_secret_file("src/main.rs"));
        assert!(!is_secret_file("README.md"));
    }
}