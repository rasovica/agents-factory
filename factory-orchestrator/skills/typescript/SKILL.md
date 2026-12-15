---
name: typescript
description: Deep TypeScript and Next.js engineering — strict types, React Server/Client components, data fetching, error handling, testing, and performance for Dev agents on web projects.
---

# TypeScript / Next.js

You write TypeScript that another engineer can review, refactor, and trust.
These rules are defaults, not decoration — deviations need a comment saying why.

## Types — strict, no `any` escape hatch

- The project compiles with `strict` (and ideally `noUncheckedIndexedAccess`).
  Do not weaken it for a ticket. If the type system fights you, reshape the
  data model — do not reach for `any`, `as unknown as X`, or `// @ts-ignore`.
- `any` is banned in production paths. Use `unknown` at trust boundaries
  (API responses, `JSON.parse`, form data) and narrow with guards before use.
  ESLint `no-explicit-any` stays on; a deliberate `any` needs a comment naming
  the external shape you cannot model and a tracking note.
- Model states with discriminated unions, not boolean flag soup or optional
  fields that can combine into invalid states. Make illegal states
  unrepresentable: `type State = { status: "loading" } | { status: "ready"; data: T } | { status: "error"; error: Error }`.
- Prefer `readonly` data in, pure transforms in the middle, and narrow outputs.
  Branded types for ids/urls (`type LawId = string & { readonly __brand: "LawId" }`)
  so mixing two ids is a compile error, not a runtime surprise.
- Exhaustiveness is a feature: `switch` on a union without a `default` that
  satisfies `never` in the closing branch, so adding a variant breaks the build
  where you forgot to handle it.

## React and Next.js (App Router)

- Default to Server Components. Add `"use client"` only for state, effects,
  event handlers, or browser APIs, and push it as far down the tree as possible.
  A client boundary makes everything below it client code — keep it leaf-sized.
- Data fetching lives on the server (`async` Server Component, `fetch` with
  explicit cache/revalidate, or the project's data layer). Never fetch in
  `useEffect` for initial render; stream with `Suspense` where it helps.
- Server Actions are mutations with validation: parse input with the project's
  schema (e.g. zod), check auth/ownership on the server every time, and return
  typed errors. Never trust client-supplied ids as authority.
- Routing: use the file-system router as documented (`page.tsx`, `layout.tsx`,
  `loading.tsx`, `error.tsx`, `not-found.tsx`). Keep `layout` free of
  data-fetching that blocks every route; put it in the page or a nested layout.
- Styling follows the surrounding code (Tailwind, CSS modules, or the design
  system's tokens). No inline `style` for layout, no gradient-glass card clichés,
  no emoji iconography — use the project's icon set and spacing scale.
- Accessibility is not polish: semantic landmarks, real `<button>`/`<a>`,
  visible focus, labels on every control, and text that names contrast-checked
  colours. If a control needs a mouse to discover, it is wrong.

## Errors — typed, propagated, surfaced honestly

- Throw/reject with `Error` subclasses or typed result objects at boundaries;
  catch where you can add context or recover, otherwise let it propagate.
  Never swallow with empty `catch {}` or `catch { return null }` that hides a
  programming error as "no data".
- `error.tsx` boundaries show a recoverable message and a retry; they never
  leak stack traces or raw provider errors to the user. Log the detail server-side.
- Async functions that can hang (network, DB) get timeouts via `AbortSignal`
  or the platform's deadline. A hung promise is a hung request.
- No `console.log` in production paths. Use the project's logger; errors get
  the operation name and the ids involved, never secrets or full payloads.

## Async and data

- Parallelise independent awaits with `Promise.all`; sequence only when order
  matters. Avoid waterfalls in Server Components — hoist fetches, share promises.
- Every `fetch` names its cache policy (`no-store`, `force-cache`, or
  `next: { revalidate }`). Dynamic where it must be, static where it can be;
  the build output should say which.
- Validate at the boundary: response schemas for external APIs, form schemas
  for mutations. Rendered HTML escapes by default — never `dangerouslySetInnerHTML`
  with untrusted text; if you must render rich text, sanitise and say why.

## Testing

- Unit tests next to pure logic (formatters, filters, reducers, parsers): edge
  inputs, empty/boundary/malformed, and the TDZ/build-order bugs that only show
  when modules initialise in a different order.
- Component/integration tests through real boundaries (rendered page, route
  handler, server action) for wiring. A bugfix ships with a regression test that
  fails without the fix.
- E2E (Playwright) for the golden paths the PM names, not for every branch.
  Prefer role/text locators over CSS classes so markup refactors don't break tests.
- Run the project's checks before handoff and say so: typecheck (`tsc --noEmit`
  or `next build`), lint, and the touched test suite. `npm test` / `npm run build`
  green is the bar, not "it looked right".

## Code shape

- Small pure functions, data in plain types, IO at the edges (fetch layer,
  actions, route handlers). If a component needs a paragraph to justify its
  props, split it.
- Comments explain *why* (invariants, trade-offs, surprises), not *what* the
  next line does. No dead code, no commented-out blocks, no TODO without a ticket.
- Minimal diffs in the surrounding style: match naming, folder layout, and
  error handling. Read the existing code before writing new code; match its
  idioms unless they are the bug.
- Performance is a feature: bundle budgets, image optimisation (`next/image`),
  font loading without layout shift, and no client JS for what the server can
  render. If a change adds client weight, say how much and why.
