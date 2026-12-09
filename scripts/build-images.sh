#!/usr/bin/env bash
# Build the agent-factory container images (spec §5), tagged
# localhost/agent-factory-<stack>:v1.
#
#   ./scripts/build-images.sh            # base + node python rust go
#   ./scripts/build-images.sh base rust  # only these stacks
#
# Stack variants layer on localhost/agent-factory-base:v1, so "base" is
# always built first when included. Run inside WSL2 with rootless Podman.
set -euo pipefail

cd "$(dirname "$0")/.."

STACKS=("$@")
if [ ${#STACKS[@]} -eq 0 ]; then
  STACKS=(base node python rust go)
fi

declare -A DIR=(
  [base]=images/factory-base
  [node]=images/node
  [python]=images/python
  [rust]=images/rust
  [go]=images/go
)

for stack in "${STACKS[@]}"; do
  dir="${DIR[$stack]:-}"
  if [ -z "$dir" ]; then
    echo "unknown stack: $stack (expected: base node python rust go)" >&2
    exit 1
  fi
  echo "=== building localhost/agent-factory-${stack}:v1 (${dir}) ==="
  podman build -t "localhost/agent-factory-${stack}:v1" -f "${dir}/Containerfile" .
done

echo "=== done ==="
podman images 'localhost/agent-factory-*'
