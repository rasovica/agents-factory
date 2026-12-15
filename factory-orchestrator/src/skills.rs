//! Agent skills catalog.
//!
//! Skills are proper `SKILL.md` files (YAML-ish frontmatter: `name` +
//! `description`, then a deep instruction body) kept in
//! `factory-orchestrator/skills/<name>/SKILL.md` and embedded at compile
//! time. The PM loads skills onto agents by role default when a project
//! team is created; the scheduler injects the loaded skills' bodies into
//! each run (`FACTORY_SKILLS`), the same way experiences and prompt
//! overrides are injected. The Agents pages list what is loaded per
//! agent, and the PM can add/remove skills when asked to improve an
//! agent in chat.

use factory_domain::AgentRole;

/// One parsed skill from the catalog.
#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
}

/// (catalog name, embedded SKILL.md). The name must match the
/// frontmatter `name:` — a test enforces it.
const SKILL_FILES: &[(&str, &str)] = &[
    ("grilling", include_str!("../skills/grilling/SKILL.md")),
    ("rust", include_str!("../skills/rust/SKILL.md")),
    (
        "typescript",
        include_str!("../skills/typescript/SKILL.md"),
    ),
    (
        "security-review",
        include_str!("../skills/security-review/SKILL.md"),
    ),
    (
        "qa-verification",
        include_str!("../skills/qa-verification/SKILL.md"),
    ),
    (
        "design-craft",
        include_str!("../skills/design-craft/SKILL.md"),
    ),
    (
        "containers-devops",
        include_str!("../skills/containers-devops/SKILL.md"),
    ),
    (
        "prompt-stewardship",
        include_str!("../skills/prompt-stewardship/SKILL.md"),
    ),
    (
        "deployments",
        include_str!("../skills/deployments/SKILL.md"),
    ),
];

/// Total character budget for skills injected into one run. Skills are
/// added whole, in loaded order, until the next would exceed the budget.
pub const SKILL_ENV_BUDGET: usize = 48_000;

/// Parse one SKILL.md text: frontmatter between leading `---` fences
/// (`name:` / `description:` lines), body is everything after the
/// closing fence. Files without frontmatter fall back to an empty
/// description and the whole text as body.
pub fn parse_skill(name_hint: &str, text: &str) -> Skill {
    let mut name = name_hint.to_string();
    let mut description = String::new();
    let mut body = text.trim();
    if let Some(rest) = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")) {
        if let Some(end) = rest.find("\n---\n").or_else(|| rest.find("\n---\r\n")) {
            let (front, after) = rest.split_at(end);
            for line in front.lines() {
                if let Some(v) = line.strip_prefix("name:") {
                    name = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("description:") {
                    description = v.trim().to_string();
                }
            }
            body = after.trim_start_matches(['\n', '\r', '-']).trim();
        }
    }
    Skill {
        name,
        description,
        body: body.to_string(),
    }
}

/// The full catalog, parsed from the embedded files.
pub fn catalog() -> Vec<Skill> {
    SKILL_FILES
        .iter()
        .map(|(hint, text)| parse_skill(hint, text))
        .collect()
}

/// One skill by catalog name.
pub fn by_name(name: &str) -> Option<Skill> {
    SKILL_FILES
        .iter()
        .find(|(hint, _)| *hint == name)
        .map(|(hint, text)| parse_skill(hint, text))
}

/// Skills the PM loads onto a freshly created agent of this role when the
/// project's stack is unknown (legacy fallback; prefer `defaults_for`).
pub fn role_defaults(role: &AgentRole) -> &'static [&'static str] {
    match role {
        AgentRole::Pm => &["grilling"],
        AgentRole::Designer => &["design-craft"],
        AgentRole::Dev => &["rust"],
        AgentRole::Qa => &["qa-verification", "security-review"],
        AgentRole::DevOps => &["containers-devops", "deployments"],
        AgentRole::Hr => &["prompt-stewardship"],
    }
}

/// Stack-aware role defaults: the PM loads the skill that matches the
/// project's stack, not a hardcoded language. Dev is the only
/// stack-dependent role today — Rust projects get `rust`, Node projects
/// get `typescript`, anything else gets no language skill yet (better
/// than the wrong one). Other roles are stack-independent.
pub fn defaults_for(role: &AgentRole, stack_fit: &[String]) -> Vec<String> {
    if *role == AgentRole::Dev {
        if stack_fit.iter().any(|s| s == "rust") {
            return vec!["rust".to_string()];
        }
        if stack_fit.iter().any(|s| s == "node") {
            return vec!["typescript".to_string()];
        }
        if !stack_fit.is_empty() {
            return Vec::new();
        }
        // Unknown stack (base image / not set): fall through to the
        // legacy default so pre-stack projects keep working.
    }
    role_defaults(role).iter().map(|s| s.to_string()).collect()
}

/// Render the loaded skills for injection into a run's system context:
/// a headed block per skill, whole skills only, within budget. Unknown
/// names are skipped (the catalog is the source of truth).
pub fn render_env(names: &[String]) -> String {
    let mut out = String::from(
        "Loaded skills — deep domain instructions assigned to you. Follow them for this run:\n",
    );
    for name in names {
        let Some(skill) = by_name(name) else { continue };
        let block = format!(
            "\n## Skill: {} — {}\n\n{}",
            skill.name, skill.description, skill.body
        );
        if out.chars().count() + block.chars().count() > SKILL_ENV_BUDGET && out.contains("## Skill:") {
            break;
        }
        out.push_str(&block);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_parses_cleanly_and_matches_frontmatter() {
        let cat = catalog();
        assert_eq!(cat.len(), SKILL_FILES.len());
        for (hint, skill) in SKILL_FILES.iter().zip(cat.iter()) {
            assert_eq!(skill.name, hint.0, "frontmatter name must match directory");
            assert!(!skill.description.is_empty(), "{} needs a description", hint.0);
            assert!(
                skill.body.chars().count() > 800,
                "{} body too shallow — skills go in depth",
                hint.0
            );
        }
    }

    #[test]
    fn role_defaults_all_resolve() {
        for role in [
            AgentRole::Pm,
            AgentRole::Designer,
            AgentRole::Dev,
            AgentRole::Qa,
            AgentRole::DevOps,
            AgentRole::Hr,
        ] {
            for name in role_defaults(&role) {
                assert!(by_name(name).is_some(), "role {:?} default skill {name} missing", role);
            }
        }
    }

    #[test]
    fn defaults_for_is_stack_aware() {
        // Node projects get TypeScript, Rust projects keep Rust — the
        // bug this fixes is Node Devs seeded with the rust skill.
        assert_eq!(defaults_for(&AgentRole::Dev, &["node".to_string()]), vec!["typescript".to_string()]);
        assert_eq!(defaults_for(&AgentRole::Dev, &["rust".to_string()]), vec!["rust".to_string()]);
        assert!(defaults_for(&AgentRole::Dev, &["python".into()]).is_empty(), "no wrong-language skill for unsupported stacks");
        assert_eq!(defaults_for(&AgentRole::Dev, &[]), vec!["rust".to_string()], "unknown stack keeps legacy default");
        assert_eq!(
            defaults_for(&AgentRole::Qa, &["node".into()]),
            vec!["qa-verification".to_string(), "security-review".to_string()],
            "non-Dev roles stay stack-independent"
        );
    }

    #[test]
    fn render_env_includes_named_skills_and_skips_unknown() {
        let out = render_env(&["rust".into(), "no-such-skill".into()]);
        assert!(out.contains("## Skill: rust"));
        assert!(!out.contains("no-such-skill"));
        assert!(out.chars().count() <= SKILL_ENV_BUDGET);
    }

    #[test]
    fn parse_skill_reads_frontmatter() {
        let md = "---\nname: demo\ndescription: A demo skill.\n---\n\nBody text here.\n";
        let s = parse_skill("demo", md);
        assert_eq!(s.name, "demo");
        assert_eq!(s.description, "A demo skill.");
        assert_eq!(s.body, "Body text here.");
    }
}
