#!/usr/bin/env bash
#
# Builds an engine image from the inputs of images/versions.env:
#
#   release/build-image.sh <major> load             into the local Docker as origin-database-agent-postgresql:<major>
#   release/build-image.sh <major> oci <file.tar>   as an OCI archive
#   release/build-image.sh <major> push <image>     to a registry, with its SBOM and provenance;
#                                                   the digest is written to $DIGEST_FILE
#
# The agent is built first (release/build.sh), unless dist/origin-database-agent
# exists. The image's timestamps are those of the last commit
# (SOURCE_DATE_EPOCH), so that two builds of one commit give the same image:
# release/check-image-reproducible.sh checks it.
#
# Publishing, with its SBOM, is the workflow images.yml: the same build, pushed.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ROOT

fail() { printf '::error::%s\n' "$*" >&2; exit 1; }

[[ $# -ge 2 ]] || fail "usage: $0 <major> load | oci <file.tar> | push <image>"
readonly MAJOR="$1"
readonly MODE="$2"
case "${MAJOR}" in 18 | 19) ;; *) fail "no engine image for PostgreSQL ${MAJOR}" ;; esac

# shellcheck source=/dev/null
source "${ROOT}/images/versions.env"
version_var="PG${MAJOR}_VERSION"
readonly PG_VERSION="${!version_var}"

SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "${ROOT}" log -1 --format=%ct)}"
export SOURCE_DATE_EPOCH

if [[ ! -x "${ROOT}/dist/origin-database-agent" ]]; then
  "${ROOT}/release/build.sh" "${ROOT}/dist"
fi

case "${MODE}" in
  load) output="type=docker,rewrite-timestamp=true,name=origin-database-agent-postgresql:${MAJOR}" ;;
  oci)
    [[ $# -eq 3 ]] || fail "oci needs a file"
    output="type=oci,rewrite-timestamp=true,dest=$3"
    ;;
  push)
    [[ $# -eq 3 ]] || fail "push needs an image name"
    output="type=image,rewrite-timestamp=true,push=true,name=$3"
    ;;
  *) fail "unknown mode ${MODE}" ;;
esac

# Everything but a push is for checking: no attestations, which carry the time they were made.
attestations=(--provenance=false --sbom=false)
metadata=()
if [[ "${MODE}" == push ]]; then
  # An SBOM of the image's packages, and how it was built, attached to the image.
  attestations=(--sbom=true --provenance=mode=max)
  metadata=(--metadata-file "${DIGEST_FILE:?DIGEST_FILE says where the digest is written}")
fi

# A builder of its own: Docker's default one cannot write an OCI archive or
# attach an SBOM.
readonly BUILDER=origin-database-agent
docker buildx inspect "${BUILDER}" >/dev/null 2>&1 || docker buildx create --name "${BUILDER}" --driver docker-container >/dev/null

cd "${ROOT}"
# No cache: it would make the build depend on earlier builds.
docker buildx build \
  --builder "${BUILDER}" \
  --file images/Dockerfile \
  --no-cache "${attestations[@]}" "${metadata[@]}" \
  --build-arg "BASE_IMAGE=${BASE_IMAGE}" \
  --build-arg "PG_MAJOR=${MAJOR}" \
  --build-arg "PG_VERSION=${PG_VERSION}" \
  --build-arg "PGVECTOR_VERSION=${PGVECTOR_VERSION}" \
  --build-arg "POSTGIS_VERSION=${POSTGIS_VERSION}" \
  --build-arg "PGDG_COMPONENTS=${PGDG_COMPONENTS}" \
  --build-arg "PGDG_KEY_SHA256=${PGDG_KEY_SHA256}" \
  --build-arg "SNAPSHOT=${SNAPSHOT}" \
  --build-arg "WALG_VERSION=${WALG_VERSION}" \
  --build-arg "WALG_SHA256=${WALG_SHA256}" \
  --build-arg "SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH}" \
  --output "${output}" \
  .
