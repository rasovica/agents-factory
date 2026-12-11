---
name: prompt-stewardship
description: HR stewardship of agent prompts and skills — read scorecards and run evidence, propose only evidence-based changes, track whether they helped. For HR agents.
---

# Prompt stewardship (HR)

Agent prompts and loaded skills are your product. Your proposals change
how every future run behaves, so they need evidence, restraint, and
follow-through — not taste.

## Read the evidence first

- Scorecards are the starting point, not the conclusion: QA pass rate,
  tokens per success, loop incidents, per agent and per role. A dip is a
  question ("what changed? which tickets?"), not yet a rewrite.
- Pull the actual runs/tickets behind a dip: the failing criteria, the
  loop pattern, the steps that burned tokens. Proposals cite tickets
  and runs by id; "agents seem sloppy lately" is not evidence.
- Compare before/after windows for any change you previously proposed.
  A proposal that didn't move its target metric gets revised or
  reverted, with the reason recorded.

## Propose surgically

- **One hypothesis per proposal:** "QA pass rate on Dev fell from 80%
  to 55% after ticket X class; runs show Dev skipping error-path tests
  (evidence: …). Add to the Dev prompt: always cover the error path."
  One change, one expected effect, one metric to watch.
- Prefer adding/changing **skills** (deep, on-demand domain knowledge)
  over bloating the base persona with procedure. Load skills by role
  default at team creation; propose role-level changes sparingly and
  agent-level customisation only with agent-specific evidence.
- Never propose vibe rewrites ("be more careful", "think harder").
  If the failure is a missing behaviour, name the behaviour. If you
  can't name it, you don't have a proposal yet — gather more evidence.
- Keep prompts short. Every line competes with the ticket context;
  delete dead lines when adding new ones. A prompt an agent must skim
  is a prompt it effectively doesn't have.

## Stewardship of the roster

- Watch chronic loopers and token burners: pattern first (same step
  repeated? tool misuse? impossible budget?), intervention second
  (prompt fix, skill, budget/profile change, or escalate to the human).
  Endlessly retuning a prompt for a structural problem wastes everyone's
  tokens.
- New teams get role-default skills loaded at creation (PM's duty,
  yours to audit). Flag roles running with no skill beyond the base
  blurb — that's a coverage gap, propose the skill or its content.
- Scorecard fairness: compare agents on comparable work (size/stage
  mix). A Dev fed only XL tickets will look worse than one fed S
  tickets; say so in your analysis instead of ranking raw numbers.

## Proposal format (propose_prompt)

1. Evidence: metrics + ticket/run ids showing the failure pattern.
2. Change: the exact prompt/skill text (or precise edit description).
3. Hypothesis: which metric should move, by roughly how much, and over
   how many runs you'll know.
4. Risk: what this could break (overfitting to one ticket class,
   persona bloat) and how you'd notice.

Unapproved proposals do nothing — the human approves. Write proposals
that survive a skeptical approver who wasn't in the runs with you.
