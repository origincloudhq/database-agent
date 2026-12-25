#!/usr/bin/env bash
#
# Checks that the agent's binary is reproducible: builds it twice, the second
# time from a copy of the repository at another path, and fails unless the two
# are byte-identical.
#
#   release/check-reproducible.sh
#
# The copy is what proves the paths are remapped: a binary that named the
# checkout's path would differ. The copy is of the committed files only
# (git archive), as a release is built from a commit.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ROOT

fail() { printf '::error::%s\n' "$*" >&2; exit 1; }

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

SOURCE_DATE_EPOCH="$(git -C "${ROOT}" log -1 --format=%ct)"
export SOURCE_DATE_EPOCH

"${ROOT}/release/build.sh" "${work}/first"

other="${work}/other/checkout-elsewhere"
mkdir -p "${other}"
git -C "${ROOT}" archive HEAD | tar -x -C "${other}"
"${other}/release/build.sh" "${work}/second"

if ! cmp "${work}/first/origin-database-agent" "${work}/second/origin-database-agent"; then
  fail "two builds of one commit differ"
fi
echo "reproducible:"
sha256sum "${work}/first/origin-database-agent"
