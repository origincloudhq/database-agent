#!/usr/bin/env bash
#
# Checks that an engine image is reproducible: builds it twice and fails unless
# the two have the same image digest. If they don't, it prints what differs
# (diff-images.py).
#
#   release/check-image-reproducible.sh <major>
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ROOT

fail() { printf '::error::%s\n' "$*" >&2; exit 1; }

[[ $# -eq 1 ]] || fail "usage: $0 <major>"
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

for n in first second; do
  "${ROOT}/release/build-image.sh" "$1" oci "${work}/${n}.tar"
  # The OCI archive's index names the image's manifest: its digest is the image's.
  tar -xOf "${work}/${n}.tar" index.json | python3 -c 'import json,sys; print(json.load(sys.stdin)["manifests"][0]["digest"])' > "${work}/${n}.digest"
done

if ! cmp "${work}/first.digest" "${work}/second.digest"; then
  "${ROOT}/release/diff-images.py" "${work}/first.tar" "${work}/second.tar" \
    || echo "could not list the differences"
  fail "two builds of one commit give different images: $(cat "${work}/first.digest") and $(cat "${work}/second.digest")"
fi
echo "reproducible: $(cat "${work}/first.digest")"
