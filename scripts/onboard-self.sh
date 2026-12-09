#!/bin/sh
# Onboard THIS repo as the factory's first project — the worked example in
# README §"First project: the factory itself". The factory then works on
# its own code through the normal gates (PM grill -> Dev container -> QA
# container -> merge), exactly like any other project.
#
# Prerequisites (see README Appendix):
#   - `factory serve` running and reachable at $FACTORY_API
#     (default http://127.0.0.1:4319)
#   - agent images built: ./scripts/build-images.sh rust
#   - run this from the WSL2/Linux clone of the repo, so $ROOT below is
#     the path the orchestrator can see (not a Windows/NTFS path)
#
# Usage:
#   ./scripts/onboard-self.sh                     # create the project only
#   ./scripts/onboard-self.sh --starter-ticket    # + one small example ticket
#
# The profile (rust image, `cargo test`, budgets) comes from this repo's
# committed .factory/profile.toml — no image/test flags needed here.
set -eu

API=${FACTORY_API:-http://127.0.0.1:4319}
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
NAME=${FACTORY_PROJECT_NAME:-agent-factory}

if [ ! -f "$ROOT/.factory/profile.toml" ]; then
    echo "error: $ROOT/.factory/profile.toml not found — run from a clone of this repo" >&2
    exit 1
fi

# POST JSON with an optional bearer token (when FACTORY_ACCESS_TOKEN is set
# on the orchestrator, set the same env var here).
api_post() {
    if [ -n "${FACTORY_ACCESS_TOKEN:-}" ]; then
        curl -fsS -X POST -H "Authorization: Bearer $FACTORY_ACCESS_TOKEN" \
            -H 'Content-Type: application/json' -d "$2" "$API$1"
    else
        curl -fsS -X POST -H 'Content-Type: application/json' -d "$2" "$API$1"
    fi
}

if [ -n "${FACTORY_ACCESS_TOKEN:-}" ]; then
    curl -fsS -m 5 -H "Authorization: Bearer $FACTORY_ACCESS_TOKEN" "$API/health" >/dev/null 2>&1 || {
        echo "error: factory not reachable at $API — start it first: factory serve" >&2
        exit 1
    }
else
    curl -fsS -m 5 "$API/health" >/dev/null 2>&1 || {
        echo "error: factory not reachable at $API — start it first: factory serve" >&2
        exit 1
    }
fi

# Minimal JSON string escaping for the path (backslash + quote).
esc() {
    printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

RESP=$(api_post /api/projects \
    "{\"name\":\"$(esc "$NAME")\",\"path\":\"$(esc "$ROOT")\"}")
echo "created project:"
echo "$RESP"

# Project JSON serialises `id` first; pull it out without needing jq.
ID=$(printf '%s' "$RESP" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
[ -n "$ID" ] || { echo "error: no project id in response" >&2; exit 1; }
echo "project id: $ID"

if [ "${1:-}" = "--starter-ticket" ]; then
    api_post /api/tickets '{
      "title": "Example first ticket: small README quickstart fix",
      "project_id": "'"$ID"'",
      "description": "Worked-example ticket created by scripts/onboard-self.sh. Read the README quickstart as a first-time user; fix one small wording/clarity problem you find. Docs-only diff.",
      "size": "S",
      "acceptance_criteria": [
        "Diff touches documentation only",
        "cargo test passes in the rust image",
        "The README names the exact next command a new user should run"
      ]
    }' >/dev/null
    echo "starter ticket created — open $API, answer the PM's grill questions (or override-skip), and approve it to Ready."
fi

echo
echo "Next: open $API (the Projects page shows the loaded profile), create/approve a"
echo "ticket, and watch it flow: Ready -> Dev container -> QA container (separate)"
echo "-> Done (merged to this clone's main). Rebuild + restart 'factory serve'"
echo "afterwards to run the merged code."
