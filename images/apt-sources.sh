# Sourced by images/Dockerfile: apt with the pinned package sources. Needs
# SNAPSHOT, PGDG_COMPONENTS and PostgreSQL's signing key at /pgdg.asc.
# The Debian packages come from one day's snapshot of the archive.
rm -f /etc/apt/sources.list /etc/apt/sources.list.d/debian.sources
printf '%s\n' \
  'Types: deb' \
  "URIs: http://snapshot.debian.org/archive/debian/${SNAPSHOT}/" \
  'Suites: trixie trixie-updates' \
  'Components: main' \
  'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' \
  '' \
  'Types: deb' \
  "URIs: http://snapshot.debian.org/archive/debian-security/${SNAPSHOT}/" \
  'Suites: trixie-security' \
  'Components: main' \
  'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' \
  > /etc/apt/sources.list.d/debian.sources
echo 'Acquire::Check-Valid-Until "false";' > /etc/apt/apt.conf.d/10-snapshot
apt-get update
apt-get install -y --no-install-recommends ca-certificates
# PostgreSQL's packages, whose key was checked against its checksum (Dockerfile).
# ADD leaves the file readable by root only, and apt verifies as its own user.
install -m 0644 /pgdg.asc /usr/share/keyrings/pgdg.asc
# The archive, which keeps the versions the repository has moved on from.
pgdg=https://apt-archive.postgresql.org/pub/repos/apt
printf '%s\n' \
  'Types: deb' \
  "URIs: ${pgdg}" \
  'Suites: trixie-pgdg-archive' \
  "Components: ${PGDG_COMPONENTS}" \
  'Signed-By: /usr/share/keyrings/pgdg.asc' \
  > /etc/apt/sources.list.d/pgdg.sources
apt-get update
