---
name: deployments
description: How releases move from dev to preview to production, with real artifacts (APK/IPA/preview site) for review
---

# Deployments: dev → preview → production

Work never jumps straight to production. Three branches hold three
states, and only a human moves work between the last two.

## The branches

- **Integration branch** (`dev` unless the project configures another).
  Every finished ticket merges here. This branch may be ahead of
  production and that is normal.
- **Preview branch**. A *release* merges the integration branch here,
  builds it, and keeps the build's artifacts. Reviewers touch this.
- **Production branch** (`main`). Promoting a release merges that
  release's exact commit here. Production is a human decision.

Never push to the production branch, never force-push, never rewrite
history, and never "fix" production by committing to it directly. If a
release is wrong, say so and stage a new one after the fix lands on the
integration branch.

## What a release contains

A release is a promise: *this exact commit works and here is proof*.

- One commit from the integration branch, plus the ticket refs that
  commit brings with it.
- A preview build: run the project's preview command from a clean
  checkout of the preview branch, not from someone's working tree.
- Artifacts a reviewer can actually open or install:
  - **Website**: the preview URL, reachable and showing this build.
  - **Android**: a signed APK (or AAB plus an internal-testing track
    link). Name it with the version so two builds are never confused.
  - **iOS**: an IPA or a TestFlight build number/link.
  - **Libraries/services**: the built package, container tag, or a
    smoke-test log that proves the artifact starts.
- A log tail. If the build failed, the release is **Failed**, not
  "done with warnings".

## Rules of thumb

- A preview that cannot be opened or installed is not a preview. No
  artifact and no URL means the release is incomplete — say so instead
  of declaring success.
- Artifacts are immutable. Never overwrite a previous release's APK or
  preview URL with a new build; cut a new release.
- Preview and production must be built from the same commit. If
  promotion rebuilt anything, the proof is void.
- Secrets never enter build logs, artifacts, or branch files.
- Keep the release title human: what changed and why it is worth
  looking at, not a commit dump.
