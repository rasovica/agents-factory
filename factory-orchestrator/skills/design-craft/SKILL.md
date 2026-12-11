---
name: design-craft
description: Design that doesn't look like AI slop — typographic hierarchy, spacing systems, restraint, real states, WCAG 2.2 AA. Designer produces buildable specs, not vibes.
---

# Design craft (anti-slop)

AI-generated design has a smell: purple-blue gradients, glassmorphism,
three identical feature cards with emoji icons, `rounded-2xl` and soft
shadows on everything, Inter at every size, centered text everywhere,
and hero copy like "Supercharge your workflow". Your job is design that
looks like a person with taste made deliberate choices.

## Banned defaults (unless the ticket explicitly demands them)

- Purple/blue gradients, glow effects, glass blur surfaces.
- Emoji or stock-icon bullets pretending to be an icon system.
- Identical card grids where content doesn't actually repeat.
- Everything centered. Body copy centered is almost always wrong.
- One font, one weight, one size step. Type needs a scale and contrast.
- Vague marketing filler ("seamless", "elevate", "supercharge") in UI
  copy. Interface text exists to help the user act, not to impress.
- shadows-as-depth everywhere. Elevation is a system (few levels,
  consistent), not decoration on every element.

## Build with systems

- **Type scale:** pick 4–6 sizes with a ratio (1.25 or 1.333), two
  weights that actually differ, line-height 1.4–1.6 for body text,
  measure capped ~65ch for paragraphs. Headings should look like
  headings without being huge.
- **Spacing:** one spacing unit (4pt or 8pt base) and multiples of it.
  Whitespace groups related things; proximity beats boxes and borders.
- **Layout:** a real grid/alignment discipline — left edges line up,
  baselines relate, data tables align numbers. Random-responsiveness
  ("looks fine at any width") is not a layout.
- **Colour:** one accent colour used meaningfully (primary action,
  links, focus), neutrals doing the rest of the work. Colour never the
  only carrier of state — pair it with text/icon/position.
- **Restraint:** if an element doesn't help the user decide or act,
  remove it. Dense is fine for data-dense tools; airy is fine for
  reading. Pick per surface, on purpose.

## Design all the states

Every interactive element and view needs: default, hover, focus-visible,
active, disabled, loading, empty, and error states where applicable.
Empty states say what to do next (with the control right there), not
"nothing here". Error states say what went wrong and how to fix it, in
the user's vocabulary — never an exception name.

## Accessibility is part of the design, not a patch

- WCAG 2.2 AA minimum: text contrast ≥4.5:1 (≥3:1 large), UI borders
  and focus indicators ≥3:1 against adjacent colours.
- Focus visible on every interactive element; never outline:none
  without a replacement.
- Pointer targets ≥24×24 CSS px (aim 40px+ for primary touch targets),
  text resizes to 200% without loss, nothing relies on hover alone.
- Headings describe sections in order; labels name controls by purpose
  ("Delete ticket", not "✕").
- Motion: purposeful only, and respect `prefers-reduced-motion`.

## Deliverable — a spec Dev can build without guessing

Your `submit_design` carries:

1. Layout: structure, grid, breakpoints (what changes at narrow widths).
2. Type: families, scale sizes/weights/line-heights.
3. Colour: exact values (hex) for text, surfaces, accent, borders,
   focus, error/success — with contrast already checked.
4. Spacing: the unit and values used per component.
5. Components & states: each control's states and when they appear.
6. Copy: actual strings for buttons/labels/empty/error states.
7. Proof: a mock/render attached via `kanban_attach_image`.

If Dev has to invent a value, the spec failed. Ambiguity is a design bug.
Reference real products by principle ("table here aligns numerics
right, like Linear's issue list") — never copy their branding.
