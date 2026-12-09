# agent-factory

Open-source software factory: a Rust orchestrator + free-model router that runs
LLM dev agents in ephemeral Podman containers, coordinated through an
agent-first localhost kanban board.

**Status: v1 implemented.** Sections 1–11 below are the original build
specification (produced by grilling the design) that this implementation was
built against — no phased deferrals except GitHub Issues import/sync, which
is explicitly out of scope for v1. The Appendix documents how to run it,
including building the agent container images.

Dual-licensed under MIT OR Apache-2.0 (see `LICENSE-MIT` / `LICENSE-APACHE`).

## 1. Identity & platform

- Standalone public GitHub repo `agent-factory`, dual-licensed MIT OR Apache-2.0.
- Runs on **WSL2 Linux** (primary target), **Podman rootless** only. All-Rust workspace.
- Target projects are **WSL-native mirror clones** of the user's Windows repos
  (e.g. `F:\NewAge\...`); merges flow back to the canonical Windows repos only
  through the gates below.
- Out of scope for v1: GitHub Issues import/sync. Everything else ships in v1.

## 2. Workspace layout (Rust)

Crates:

- `factory-orchestrator` — Axum server: kanban API, HTMX UI, scheduler, Podman/git driver.
- `factory-agent` — binary baked into containers; runs the LLM think–act loop.
- `factory-router` — OpenAI-compatible proxy + multi-account pool.
- `factory-domain` — shared, unit-tested domain logic: state machine, budgets,
  loop detection, secret redaction.
- `factory-cli` — human CLI (`factory` binary: `serve`, `ticket …`,
  `project create`) plus `factory mcp` MCP server, all over the same REST API.
- `factory-tray` — Windows tray companion (Windows only): mirrors factory
  state on a tray icon and offers board-open / pause / stop-now controls.

Storage: **redb** single file (pure Rust, ACID). No SQLite/Postgres.

## 3. Kanban (API-first, agent-driven)

- REST/JSON API is the single source of truth. Agents move cards via the API
  with run-scoped tokens; CLI and MCP are adapters over the same API; HTMX is
  the human view/input surface over it.
- Board columns grouped by **who acts next**: `Needs you` · `Ready` ·
  `Agents working` · `Blocked` · `Done`. Logical stages inside cards:
  Intake/PM → (Designer) → Design review → Ready → Dev → QA (⇄ bounded fix
  rounds) → Human review (exception) → Done; Blocked reachable from any run stage.
- Human actions are real labelled **buttons only, no drag-and-drop**:
  pause/resume, inject note, approve design, approve/reject gate, retry,
  discard preserved work, cancel.
- Views: Board (per project), Agents (roster, scorecards, pending HR prompt
  diffs), Router (account pool health, token spend), Projects
  (profiles/images).
- **Accessibility: WCAG 2.2 AA.** Semantic HTML landmarks/headings/labels
  (no div-buttons), visible focus, skip link, status never colour-alone
  (text+icon), 4.5:1 text / 3:1 UI contrast, targets ≥24px, HTMX swaps never
  steal focus, live run feed summarised into a throttled `aria-live="polite"`
  status region at stage/budget milestones only (WCAG 4.1.3), full run
  history readable as plain text.

## 4. Tickets, PM, Designer

- Structured ticket: title, description, target project, size (S/M/L),
  priority, constraints/non-goals, acceptance criteria (checklist).
- **PM agent** is a host-side orchestrator service (no container, no
  filesystem): it grills the human in the ticket page — frontier questions
  with recommended answers, one round at a time — updating the draft live.
  It may hand off only when its checklist is met (criteria testable,
  project/size/constraints set); human may override-skip for trivial tickets
  with reason recorded. PM classifies design need **with human confirmation**:
  UI/visual → full Designer; complex backend (new API/data) → lightweight
  technical-spec Designer; simple backend → Designer skipped.
- **Designer run** produces a versioned spec on the ticket (testable criteria,
  decisions, API/data notes; visual mock artifact for UI work) → `Needs you`
  design approval. **Ticket becomes Ready only when the human is OK with both
  the grilled ticket and the design.**
- Ticket intake v1: HTMX form + `factory ticket create` CLI + REST API.

## 5. Runs & agents

- Roles: PM (host-side), DevOps (provisioning), Designer, Dev, QA, HR
  (reviews). Designer/Dev/QA/DevOps/HR execute as **ephemeral Podman
  containers, one per role-run**, destroyed at run end; **QA is always a
  separate container/agent from Dev**.
- Orchestrator auto-pulls Ready tickets (priority, then FIFO).
  **Concurrency = 1 in v1** (configurable later). Only the orchestrator spawns
  containers (`podman` CLI subprocess on host; **no Podman socket ever inside
  a container**).
- Images: `images/factory-base` (factory-agent, git, common tools) + stack
  variants (node/python/rust/go), built once, tagged
  `localhost/agent-factory-<stack>:v1`. Per-project profile
  (`.factory/profile.toml` in the mirror repo; auto-loaded at onboarding,
  explicit request/UI values win — this repo commits its own as the worked
  example) pins image, test/lint commands, model policy, budgets.
  **DevOps agent** creates the initial profile at
  project onboarding (human confirms); later profile/stack changes are
  ordinary human tickets through the normal gates — agents never self-change
  profiles.
- Custom Rust agent loop in-container: tools = list/read (secret-file
  denylist enforced), write/edit, bash (test/build/lint/git in worktree), and
  factory kanban tools (progress, comment, block, hand off). Per-role tool
  allowlists: Designer writes ticket spec only; QA writes report only, never
  code; Dev writes only its worktree.
- Git: orchestrator creates worktree + branch `factory/<ticket-id>` on the
  mirror clone; Designer/QA mount the same worktree; merge to mirror main
  (then push to canonical Windows repo) only after QA/human gates. **Blocked
  preserves worktree+branch+logs+diff** until the human resumes, retries, or
  explicitly discards.
- QA verifies **each acceptance criterion** with evidence (test output,
  screenshots for UI) → pass/fail report. Failures loop back to Dev
  (best-fit, may swap dev) with the QA report, bounded rounds inside the
  ticket budget; persistent failure → Human review/Blocked.

## 6. Roster, HR, instinct

- Multiple named dev agents per project (complete per-project separation of
  images, volumes, worktrees, roster, memory, budgets).
- Deterministic best-fit assignment from scorecards (stack fit, QA pass rate,
  tokens-per-success, loop incidents); occasional exploration on small tickets.
- **HR** (orchestrator function + periodic review runs): scorecards update
  after every run; factual lessons append to per-project agent memory
  automatically; **prompt/persona rewrites are versioned diffs proposed by HR
  and take effect only on human approval**, one-click rollback.

## 7. Router — the LLM insurance unit

- Router is host-side, OpenAI-compatible (`/v1/chat/completions`). Agents
  never hold provider keys: each run gets a short-lived token scoped to
  ticket+budget+role. Keys live only in host config (0600, gitignored),
  managed write-only from the Router page (add/test/enable/disable, never
  echoed to browser), effective immediately.
- **Account pool**: multiple accounts/endpoints (several OpenRouter accounts,
  Ollama local, **FreeLLMAPI as an optional upstream endpoint**). Per-account
  health, 429/overload cooldown, rotation on failure.
- Routing: role+size tiers (Designer=strength, Dev=code/tool-call-proven,
  QA=fast judge) each with an **ordered fallback chain**; router alone absorbs
  retries/cooldowns so agents never spin on provider errors.
- Accounting: input/output tokens + cost per call, aggregated per run, per
  ticket, per account, per model (visible live on cards and Router page);
  budget stop enforced by the router/orchestrator, not the agent.

## 8. Safety: steering ≠ loop prevention (separate subsystems)

- **All models are untrusted** (including Chinese-origin free models and
  frontier models alike): rootless containers, CPU/mem caps, egress limited
  to router/kanban/package registries, no host DB/socket/key access.
- **Secrets never enter any context**: nothing secret is mounted,
  env-injected, or written into containers; agent refuses
  `.env`/key/secret files; host router scans every outbound request and
  blocks secret-pattern content. Steps truly needing secrets run as
  human-approved host actions outside model context.
- **Steering** (human guidance): Pause stops a run at the next step boundary;
  human note is injected; Resume continues under the same budgets. Live
  prompt editing is forbidden.
- **Loop prevention** (automatic): size-tiered per-ticket caps on LLM steps,
  tokens, wall-clock, and no-progress steps (repeated tool calls / unchanged
  diff hash); orchestrator hard-stops the container at cap → card Blocked
  with reason. Optional **one fresh retry with a different dev**, then stays
  Blocked for the human.
- Human final approval is **by exception**: auto-QA pass + low risk → Done;
  QA fail, large/high-risk diff, or low confidence → Human review.

## 9. Live progress

Every card shows while running: stage, current agent + action/tool, steps &
tokens vs budget, elapsed, files changed/diff stat, blocker reason. All
events persisted in redb as run history; HTMX updates via SSE with polling
fallback, announced accessibly per §3.

## 10. Security defaults

Bind **127.0.0.1 only** (WSL2 localhost forwards to the Windows browser);
refuse non-loopback bind unless an access token is configured. Run tokens
are random, hashed at rest in redb, capability-scoped per role (Designer
cannot move Dev cards, QA cannot edit code, etc.).

## 11. Acceptance criteria for the builder LLM

1. `cargo test` green: state-machine transitions/guards, router tier/fallback
   selection, secret-pattern blocking, budget/loop-cap enforcement, run-token
   scoping, redb round-trips.
2. E2E with a mock OpenAI-compatible provider fixture: ticket → (Designer
   skipped) → Ready → Dev container edits worktree → QA container verifies
   criterion → Done; loop-cap ticket → Blocked with worktree preserved;
   secret planted in worktree → run blocked before any provider call
   contains it.
3. Podman smoke test (skipped cleanly if Podman absent): ephemeral agent
   container runs a trivial allowed command, cannot read host config/socket.
4. Keyboard-only walkthrough of every page + axe-core pass with zero
   critical/serious issues; contrast verified.
5. `README` documents: WSL2+Podman rootless prerequisites, adding accounts
   in the Router page, adding a project (DevOps provisioning), and the
   one-command run (`factory serve` → http://127.0.0.1:<port>).

## Appendix: running locally

### Prerequisites

- **WSL2 + rootless Podman** on the host (Linux/WSL2 recommended):
  install Podman rootless inside WSL2, then build the agent images once:

  ```sh
  ./scripts/build-images.sh          # base + node/python/rust/go variants
  ./scripts/build-images.sh base     # just localhost/agent-factory-base:v1
  ```

  Images live in `images/<stack>/Containerfile` and are tagged
  `localhost/agent-factory-<stack>:v1` (stack variants layer on the base
  image, which contains the `factory-agent` binary, git, and common tools).
  Agents run as ephemeral containers — one per role-run — with only the
  ticket worktree bind-mounted at `/work`. No host config, sockets, or
  provider keys ever enter a container.
- **Container networking:** the kanban/router API is loopback-only (§10) and
  rootless bridge/pasta networking cannot reach a loopback-bound service, so
  agent containers run with `--network host` by default: inside the
  container, `127.0.0.1:<port>` is the host kanban/router. Tradeoff:
  container processes share the host network namespace (they can reach
  other localhost services); they remain rootless, CPU/mem-capped, with no
  host mounts or sockets. Override with `FACTORY_CONTAINER_NETWORK`
  (empty = Podman default network, but then agents cannot reach a
  loopback-only API).
- Without Podman (dev only): set `FACTORY_CONTAINER_MODE=local` to spawn
  `factory-agent` as a plain subprocess. The factory still binds
  `127.0.0.1` and still owns all provider keys.
- Rust stable toolchain + `git` on PATH.

### One-command run

```sh
cargo build --workspace
./target/debug/factory serve        # → http://127.0.0.1:4319
```

`factory serve` binds `127.0.0.1:4319` by default (override with
`FACTORY_BIND` / `--bind`). A non-loopback bind is refused unless
`FACTORY_ACCESS_TOKEN` is set. State (redb database + host-only
`router-keys.json`, mode `0600`, written atomically, gitignored) lives
in the data home: `$FACTORY_HOME`, else an existing legacy
`.factory-data/` in the working dir, else an XDG/`%LOCALAPPDATA%`
`agent-factory` dir outside the repo.

CLI intake works too: `factory ticket create --title T --project ID`.

### Windows tray companion

```sh
cargo build -p factory-tray
.\target\debug\factory-tray.exe
```

`factory-tray` sits in the Windows tray while `factory serve` runs
(typically inside WSL2 — Windows loopback forwards to the WSL2 guest, so
the default `http://127.0.0.1:4319` reaches it). Every 2s it polls
`GET /api/status` and shows state on the icon (status dot: grey = not
reachable, blue = idle, green = agents working, amber = paused,
orange = tickets need you, red = blocked tickets) and in the tooltip.
Right-click menu:

- **Open factory board** — kanban in the default browser (double-clicking
  the tray icon does the same).
- **Pause after current ticket** — global scheduler pause: the running
  pipeline finishes its ticket, no new tickets start. **Resume work**
  clears it.
- **Stop work now** — global pause + cancel the running ticket (child
  killed, worktree preserved as Blocked, same as board cancel).
- Status lines show counts (need you / ready / blocked / done), active
  stage, and — when the orchestrator runs on Linux — its CPU % and RAM
  (`/proc`), uptime, and token totals.
- **Quit tray** — exits the companion only; the factory keeps running.

Env: `FACTORY_TRAY_API` (default `FACTORY_API`, else
`http://127.0.0.1:4319`); `FACTORY_ACCESS_TOKEN` is passed through as a
bearer token when the orchestrator requires one.

### Adding provider accounts (Router page)

On a fresh install the UI opens on a **setup wizard** (`/setup`) instead
of the board: until at least one enabled account with a key exists, the
board/agents/projects/ticket pages redirect there (the Router page and
all APIs stay reachable). Adding the first account from the wizard
opens the board automatically.

Open the **Router** page, fill in name / endpoint (OpenAI-compatible base
URL) / API key / models, and submit. Keys are write-only: they are stored
in the host-only keys file, loaded into the in-memory pool, and never
rendered back to the browser (the page shows only "Configured/Missing").
New accounts are appended to every role+size fallback chain; use
**Test connection** to health-check, and enable/disable per account.

### Adding a project (DevOps provisioning)

Open the **Projects** page, add the mirror-clone path and base image, then
run **DevOps profiler**: a DevOps agent inspects the repo and proposes the
profile (image, test/lint commands) for your confirmation. Budgets come
from the profile's size class (S/M/L). Set `FACTORY_AGENT_BIN` if the
`factory-agent` binary is not next to `factory`.

If the repo carries `.factory/profile.toml`, it is loaded automatically at
onboarding (image, test/lint commands, `[budgets]`, `[model_policy]`);
explicit values in the form/API win over the file, and an invalid file is
rejected with an error instead of silently using defaults. Committing
that file is how a repo becomes factory-ready out of the box — see the
worked example next.

### First project: the factory itself (worked example)

The factory's first onboarded project is **this repo**. Clone it, point
the factory at the clone, and it works on its own code through the normal
gates — fork it and change whatever you like the same way. Its committed
`.factory/profile.toml` pins the rust image and `cargo test`:

```sh
# 1. Build the agent images (rust variant is the one this repo uses)
./scripts/build-images.sh rust

# 2. Build + run the factory (WSL2: run it inside WSL, from this clone)
cargo build --workspace
./target/debug/factory serve          # → http://127.0.0.1:4319

# 3. Onboard this clone as a project (profile auto-loads from
#    .factory/profile.toml) — or use the Projects page with name + path,
#    or: factory project create --name agent-factory --path "$PWD"
./scripts/onboard-self.sh --starter-ticket
```

4. Open the board, answer the PM's grill questions on the starter ticket
   (or override-skip it for a trivial change), approve it to **Ready** —
   then watch it flow: Dev container edits a worktree of this clone →
   QA runs `cargo test` in a *separate* container → Done merges
   `factory/<ticket-id>` back into this clone's `main`.

Notes for self-hosting:

- The project path must be the clone the *orchestrator* can see: in Podman
  mode that is a WSL-native clone (e.g. `~/work/agents-factory`), not the
  Windows path. Agents edit `.factory-worktrees/<ticket-id>` inside the
  clone (gitignored) and merge back — the running `factory serve` keeps
  its loaded binary; **rebuild + restart `factory serve` after a merge**
  to run the new code.
- `.factory/profile.toml` is the only committed factory file: no secrets
  ever go in it (provider keys stay host-only in `router-keys.json`).
  Runtime state lives in the data home (legacy `.factory-data/` or an
  XDG/`%LOCALAPPDATA%` dir — see above; both gitignored/outside-repo).
- To make the factory work on *your* project instead, copy the shape:
  commit a `.factory/profile.toml` with your stack image (from
  `scripts/build-images.sh`) and test command into your repo, then
  onboard it. Changing a profile later is an ordinary human ticket —
  agents never self-edit profiles (§5).

### Environment knobs

| Variable | Meaning |
|---|---|
| `FACTORY_BIND` | listen address (default `127.0.0.1:4319`) |
| `FACTORY_HOME` | data dir (default: legacy `.factory-data/` if present, else XDG/`%LOCALAPPDATA%` `agent-factory`) |
| `FACTORY_DB` / `FACTORY_ROUTER_KEYS` | explicit db / keys-file paths |
| `FACTORY_ACCESS_TOKEN` | required for non-loopback binds / remote UI access |
| `FACTORY_CONTAINER_MODE` | `auto` \| `podman` \| `local` |
| `FACTORY_CONTAINER_NETWORK` | container network (default `host`; empty = Podman default) |
| `FACTORY_TRAY_API` | tray companion API base URL (default `FACTORY_API` / `http://127.0.0.1:4319`) |
| `FACTORY_AGENT_BIN` | path to the agent binary (local mode) |
| `FACTORY_API` | base URL for `factory ticket …` / `factory mcp` |
