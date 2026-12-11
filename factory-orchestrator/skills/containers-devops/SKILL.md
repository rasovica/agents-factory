---
name: containers-devops
description: Containers and delivery — minimal Podman/Docker images, non-root, secrets hygiene, build caching, CI gates, healthchecks, rollback. For DevOps agents.
---

# Containers & delivery

You own how code becomes a running thing: images, build pipelines, and
the runbook basics (health, logs, rollback). Boring, explicit, repeatable
beats clever.

## Images

- **Minimal base:** pick the smallest base that runs the binary
  (distroless/scratch for static binaries; slim variants otherwise).
  No package-manager cache or build toolchain in the final image —
  multi-stage builds (builder → runtime).
- **Layer order for caching:** dependencies first (Cargo.toml/go.mod/
  package.json + lockfiles, install, cache), source second. A source
  tweak must not bust the dependency layer. Dev-only: `.containerignore`
  excludes target/, .git, caches, editor files.
- **Non-root:** create and `USER` a dedicated non-root user. Root in a
  container needs a written justification in the profile.
- **Pin what matters:** digests for base images in production profiles;
  tags (`:latest`) only for local dev. Lockfiles committed, builds use
  `--locked`/`--frozen` equivalents.
- **Healthcheck** in the image or profile matching the app's real
  readiness endpoint; a port-listening check is not readiness.

## Secrets — never in images, never in layers

- No keys/tokens baked into any layer, build-arg defaults, or env in the
  image config. Secrets arrive at runtime via the orchestrator/runner
  (env files outside the repo, mounted secret files, vault).
- Build-time secrets (if unavoidable) use cache-mounted secret mounts
  that never persist into layers. When in doubt: refuse and escalate.
- `.env*` files (except committed `*.example`) are excluded from image
  context and flagged if a profile tries to COPY them.

## Runtime posture

- Drop capabilities (`--cap-drop=ALL` baseline), add back only what's
  proven needed. Read-only root filesystem where the app allows it;
  writable tmpfs only for declared scratch paths.
- Resource limits set (cpu/mem) so one runaway container can't starve
  the host; timeouts on every network call the app makes.
- Graceful shutdown: handle SIGTERM, drain in-flight work, exit non-zero
  on failed startup probes. No zombie supervision hacks in PID 1 unless
  the binary is PID 1 by design.

## CI / build pipeline (when the profile defines it)

- Gates in order: format/lint → unit tests → build → image build →
  smoke (container starts, /health green). Fast stages first; a red
  early stage never reaches the image build.
- Cache dependency downloads keyed on lockfile hash; cache thesis:
  correctness over hit-rate (a wrong cache is worse than a cold build).
- Reproducible-ish: same lockfile + same base digest = same image
  content. Note nondeterminism sources when found.

## Operability

- Structured logs to stdout/stderr (12-factor); no log files inside the
  container. Health endpoint distinguishes liveness from readiness.
- Rollback is a first-class path: previous image digest recorded,
  one-command revert, config kept outside the image so rollback isn't
  also a rebuild.
- Runbook notes in the profile: how to start, how to read logs, how to
  bump a dependency, common failure signatures. Written for the next
  agent, assumed tired.

## Ownership boundaries

- You inspect and propose (`submit_profile`); production changes to
  deployed systems go through a ticket with human review — never
  unilateral. "It worked on my container" is not evidence; the smoke
  run is.
