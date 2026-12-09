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
    fn secret_files_detected() {
        assert!(is_secret_file(".env"));
        assert!(is_secret_file(".env.production"));
        assert!(is_secret_file("config/prod.pem"));
        assert!(is_secret_file("~/.ssh/id_rsa"));
        assert!(!is_secret_file("src/main.rs"));
        assert!(!is_secret_file("README.md"));
    }
}