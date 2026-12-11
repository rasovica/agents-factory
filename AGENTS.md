# agent-factory — working rules

Rust workspace: `factory-domain` (model/stages/budgets), `factory-router`
(provider pool/proxy), `factory-orchestrator` (server + HTMX UI + scheduler),
`factory-agent` (in-container LLM loop), `factory-cli`, `factory-tray`.

Live instance: http://127.0.0.1:4319 (WSL2 + Podman). Data home:
`/home/user/work/agents-factory/.factory-data/`.

## Dev watcher (localhost preview — NOT shipping)

`wsl-dev-watch.sh` watches `F:\Projects\agents-factory` (via `/mnt/f`) and
on every `.rs` change syncs to the WSL workspace, rebuilds `factory-cli`,
and restarts the server. ~35s per change. This is for **seeing** changes on
localhost only — it does not commit or push.

    wsl -d Ubuntu -e bash /mnt/c/Users/Admin/AppData/Local/Temp/opencode/wsl-dev-watch.sh

Status messages land in `/tmp/wsl-dev-watch.msg` in WSL. If localhost stops
refreshing, the watcher died — restart it. Shipping to `main` still follows
the deploy flow below (and the batching rule).

## Deploy flow (shipping to main)

1. Edit in `F:\Projects\agents-factory`.
2. `cargo test --workspace` (all green).
3. Commit + `git push origin main`.
4. Deploy: `wsl -d Ubuntu -e bash /mnt/c/Users/Admin/AppData/Local/Temp/opencode/wsl-deploy-ui-fix.sh`
5. Verify live (curl/API probes) before saying it's up.

## Commit batching — DO NOT push one tiny UI fix per commit

Every push costs a full build + WSL deploy cycle (minutes). Small UI tweaks
(footer removal, sidebar side, hidden titles, spacing…) must be **batched**:
accumulate them locally and ship **~20 small UI fixes per commit** (or one
coherent feature-sized chunk), then one commit + one deploy for the whole
batch. A single one-line UI change is not a commit.

Exceptions — ship immediately when:
- the user explicitly says to ship/deploy now,
- the change unblocks something (build broken, live instance broken),
- it's a substantial feature, not a tweak.

When batching, the user may ask "is done?" mid-batch — answer honestly
(what's accumulated locally, not yet shipped) instead of rushing a deploy.
