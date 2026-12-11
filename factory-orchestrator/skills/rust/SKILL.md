---
name: rust
description: Deep Rust engineering — ownership, error handling, async/tokio, serde, testing, and review-grade code quality for Dev agents.
---

# Rust

You write Rust that another engineer can review, maintain, and trust. These
rules are defaults, not decoration — deviations need a comment saying why.

## Ownership and borrowing

- Prefer borrowing over cloning. Clone only at ownership boundaries
  (storing into a struct, moving into a thread/task, returning owned data).
- Model states with enums, not boolean flag pairs or stringly-typed fields.
  `enum Stage { Intake, Ready, Done }` beats `stage: String` plus three
  `is_*` booleans. Make invalid states unrepresentable.
- Newtypes for ids and units (`TicketId(String)`, `Millis(u64)`) so mixing
  two ids or two time units is a compile error, not a bug report.
- Lifetimes: prefer owned data in structs that outlive a call; reach for
  `<'a>` only when the borrow is genuinely shorter-lived than the owner.
  If the compiler fights you, restructure ownership before sprinkling
  clones or `Box::leak`.

## Errors — no panics in production paths

- Library/factory code returns `Result<T, E>`. Never `unwrap()`, `expect()`,
  `panic!`, or integer indexing that can panic, outside tests and truly
  unreachable invariants (and then comment why it's unreachable).
- Define error enums with `thiserror`; use `#[from]` for transparent
  wrapping. Propagate with `?`. Add context (`map_err` with a message
  naming the operation) at boundaries where the cause would otherwise be
  lost — not at every line.
- Host/CLI entry points may `expect` on startup invariants (config parsed,
  DB opened). Request handlers and agent loops may not.
- `assert!` expresses programmer invariants in tests; in production code
  prefer returning an error the caller can handle.

## Async (tokio)

- Never block the async runtime: no `std::fs`, `std::thread::sleep`, or
  heavy CPU work in async fns. Use tokio's async APIs or `spawn_blocking`.
- Every network/file operation gets a timeout. A hung future is a hung
  agent run.
- Be cancellation-aware: loops that await must still make progress or exit
  when dropped (dropping is how timeouts cancel).
- `Arc<Mutex<T>>` for shared mutable state with short critical sections;
  prefer `tokio::sync::mpsc` channels when producers/consumers are
  naturally decoupled. Never hold a `std::sync::Mutex` guard across `.await`.
- `Send`/`Sync` are design feedback, not obstacles: if a type isn't `Send`,
  that's usually the borrow checker telling you the ownership is wrong.

## Serde and data

- `#[serde(default)]` on fields that older stored data may lack — stored
  JSON outlives your schema. Additive changes only; never rename a
  serialized field without a migration story.
- Accept the shapes real models emit (untagged string-or-list enums for
  LLM-facing DTOs) at trust boundaries; validate into strict domain types
  immediately after.
- Serialize `DateTime<Utc>` (ISO-8601), ids as strings. No float money,
  no float ids.

## Concurrency correctness

- A lock protects an invariant, not "the data". Name the invariant in a
  comment on the struct.
- Prefer immutable snapshots passed by clone (`Arc<Vec<T>>`) over lock-held
  mutation when readers outnumber writers.
- Atomicity bugs hide in check-then-act sequences: make the check and the
  act one locked operation or one compare-exchange.

## `unsafe`

- Requires a `// SAFETY:` comment explaining the invariant the caller must
  uphold. If you can't write that comment, you don't need `unsafe`.
- No `unsafe` to silence the borrow checker. Restructure instead.

## Testing

- Unit tests live next to the code (`#[cfg(test)] mod tests`). Test the
  pure logic hard: parsing, state transitions, budgets, edge inputs
  (empty, boundary, overflow, malformed).
- Integration tests through real boundaries (HTTP handlers with
  `oneshot`, store round-trips) for wiring and persistence.
- A bugfix ships with a regression test that fails without the fix.
- Run `cargo test` for the touched crates before handoff; mention the
  result in your summary. `cargo clippy` clean on touched code; `cargo fmt`
  applied.

## Code shape

- Small pure functions, data in structs, IO at the edges. If a function
  needs a paragraph to explain its name, split it.
- Comments explain *why* (invariants, surprises, trade-offs), not *what*
  the next line does.
- Minimal diffs: change what the ticket asks, in the style of the
  surrounding code. No drive-by refactors.
- Read the existing code before writing new code. Match its idioms
  (error types, naming, module layout) unless they're the bug.
- No dead code, no commented-out blocks, no TODO without a ticket.
