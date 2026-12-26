# The engine image: PostgreSQL, supautils, the agent and WAL-G, on Debian 13.
#
#   release/build-image.sh <major> <out>
#
# builds it with the inputs of images/versions.env. Three layers on top of
# nothing of ours: Debian's, the packages', and the agent's with WAL-G: the
# container OS needs container-supervisor 0.2.1 or later for more than three.

ARG BASE_IMAGE

# WAL-G's release binary; the build stops unless it has the pinned checksum.
FROM ${BASE_IMAGE} AS walg
ARG WALG_VERSION
ARG WALG_SHA256
ADD --checksum=sha256:${WALG_SHA256} https://github.com/wal-g/wal-g/releases/download/v${WALG_VERSION}/wal-g-pg-24.04-amd64.tar.gz /walg.tar.gz
RUN set -eux; \
    mkdir /extracted /out; \
    tar -xzf /walg.tar.gz -C /extracted; \
    install -D -m 0755 /extracted/wal-g-pg-24.04-amd64 /out/usr/local/bin/wal-g

# PostgreSQL's package signing key, by its checksum.
FROM ${BASE_IMAGE} AS pgdg-key
ARG PGDG_KEY_SHA256
ADD --checksum=sha256:${PGDG_KEY_SHA256} https://www.postgresql.org/media/keys/ACCC4CF8.asc /pgdg.asc

# The parameters a customer can set on this engine, to check other lists against.
# The agent holds the same file, built in. Installed here, not with COPY --chmod,
# which would give the directories above it the file's mode.
FROM ${BASE_IMAGE} AS parameters
ARG PG_MAJOR
RUN --mount=type=bind,source=images,target=/images \
    install -D -m 0644 "/images/parameters-${PG_MAJOR}.json" "/out/usr/share/origin-database-agent/parameters-${PG_MAJOR}.json"

# supautils, from its source at a pinned version and checksum, as a package of
# our own: so the image's package database, and with it its SBOM, lists it.
# The patch leaves it its handling of extensions only, which images/supautils/
# origin_extensions.c does.
FROM ${BASE_IMAGE} AS supautils-source
ARG SUPAUTILS_VERSION
ARG SUPAUTILS_SHA256
ADD --checksum=sha256:${SUPAUTILS_SHA256} https://github.com/supabase/supautils/archive/refs/tags/v${SUPAUTILS_VERSION}.tar.gz /supautils.tar.gz

FROM ${BASE_IMAGE} AS supautils
ARG PG_MAJOR
ARG PGDG_COMPONENTS
ARG SNAPSHOT
ARG SOURCE_DATE_EPOCH
ARG SUPAUTILS_VERSION
RUN --mount=type=bind,from=pgdg-key,source=/pgdg.asc,target=/pgdg.asc \
    --mount=type=bind,from=supautils-source,source=/supautils.tar.gz,target=/supautils.tar.gz \
    --mount=type=bind,source=images,target=/images \
    set -eux; \
    export DEBIAN_FRONTEND=noninteractive; \
    . /images/apt-sources.sh; \
    # The server's headers, at the versions of the lock file's packages.
    locked() { sed -n "s/^$1=//p" "/images/pgdg-${PG_MAJOR}.lock"; }; \
    server="$(locked "postgresql-${PG_MAJOR}")"; \
    libpq="$(locked libpq5)"; \
    common="$(locked postgresql-common)"; \
    apt-get install -y --no-install-recommends gcc libc6-dev libicu-dev make patch \
      "postgresql-server-dev-${PG_MAJOR}=${server}" "postgresql-${PG_MAJOR}=${server}" \
      "libpq5=${libpq}" "libpq-dev=${libpq}" \
      "postgresql-common=${common}" "postgresql-common-dev=${common}" "postgresql-client-common=${common}"; \
    mkdir /src; \
    tar -xzf /supautils.tar.gz -C /src --strip-components=1; \
    patch -d /src -p1 --fuzz=0 < /images/supautils/extensions-only.patch; \
    cp /images/supautils/origin_extensions.[ch] /src/src/; \
    # No LLVM bitcode: nothing of it is called often enough to be compiled at run time.
    make -C /src -j"$(nproc)" PG_CONFIG="/usr/lib/postgresql/${PG_MAJOR}/bin/pg_config" with_llvm=no supautils.so; \
    pkg=/pkg; \
    install -D -m 0644 /src/supautils.so "${pkg}/usr/lib/postgresql/${PG_MAJOR}/lib/supautils.so"; \
    strip --strip-unneeded "${pkg}/usr/lib/postgresql/${PG_MAJOR}/lib/supautils.so"; \
    install -D -m 0644 /src/LICENSE "${pkg}/usr/share/doc/postgresql-${PG_MAJOR}-supautils/copyright"; \
    install -m 0644 /images/supautils/extensions-only.patch /images/supautils/origin_extensions.[ch] \
      "${pkg}/usr/share/doc/postgresql-${PG_MAJOR}-supautils/"; \
    mkdir "${pkg}/DEBIAN"; \
    printf '%s\n' \
      "Package: postgresql-${PG_MAJOR}-supautils" \
      "Version: ${SUPAUTILS_VERSION}+origin1" \
      'Architecture: amd64' \
      'Maintainer: Origin Cloud <https://github.com/origincloudhq/database-agent>' \
      "Depends: postgresql-${PG_MAJOR}" \
      'Description: supautils (Apache-2.0), patched to handle extension statements only' \
      > "${pkg}/DEBIAN/control"; \
    mkdir /out; \
    dpkg-deb --root-owner-group --build "${pkg}" /out/supautils.deb

# What the agent adds, as one layer. dist/ holds the agent that
# release/build.sh built.
FROM scratch AS overlay
COPY --from=walg /out/ /
COPY --from=parameters /out/ /
COPY --chmod=0755 dist/origin-database-agent /usr/local/bin/origin-database-agent

FROM ${BASE_IMAGE}
ARG PG_MAJOR
ARG PGDG_COMPONENTS
ARG SNAPSHOT
ARG SOURCE_DATE_EPOCH

RUN --mount=type=bind,from=pgdg-key,source=/pgdg.asc,target=/pgdg.asc \
    --mount=type=bind,from=supautils,source=/out,target=/supautils \
    --mount=type=bind,source=images,target=/images \
    set -eux; \
    export DEBIAN_FRONTEND=noninteractive; \
    . /images/apt-sources.sh; \
    # The service user, with the ids the data on the volume keeps. No cluster is made: the agent makes it.
    groupadd --system --gid 999 postgres; \
    useradd --system --uid 999 --gid 999 --home-dir /var/lib/postgresql --no-create-home --shell /usr/sbin/nologin postgres; \
    mkdir -p /etc/postgresql-common; \
    echo 'create_main_cluster = false' > /etc/postgresql-common/createcluster.conf; \
    # Exactly the packages of the lock file come from there, dependencies included:
    # one that is not pinned would differ from one day's build to the next.
    grep -v '^#' "/images/pgdg-${PG_MAJOR}.lock" | LC_ALL=C sort > /tmp/pinned; \
    apt-get install -y --no-install-recommends --print-uris $(cat /tmp/pinned) > /tmp/uris; \
    sed -n "s|^'${pgdg}/[^']*' \([^_]*\)_\([^_]*\)_.*|\1=\2|p" /tmp/uris | sed 's/%3a/:/g' | LC_ALL=C sort > /tmp/taken; \
    diff /tmp/pinned /tmp/taken || { echo "images/pgdg-${PG_MAJOR}.lock (<) is not what the build takes from PostgreSQL's repository (>)" >&2; exit 1; }; \
    apt-get install -y --no-install-recommends $(cat /tmp/pinned); \
    rm /tmp/pinned /tmp/uris /tmp/taken; \
    dpkg -i /supautils/supautils.deb; \
    ext_dir="/usr/share/postgresql/${PG_MAJOR}/extension"; \
    # PostGIS ships <name>-3.control, and links <name>.control to it. Each extension keeps one file, under its own name.
    for versioned in "${ext_dir}"/*-3.control; do \
      cp --remove-destination "${versioned}" "${versioned%-3.control}.control"; \
      rm "${versioned}"; \
    done; \
    # Only the allowlisted extensions: the others' files are removed.
    grep -v '^#' /images/extensions.allowlist | sort > /tmp/allowed; \
    for control in "${ext_dir}"/*.control; do \
      name="$(basename "${control}" .control)"; \
      if ! grep -qx "${name}" /tmp/allowed; then \
        rm -f "${control}" "${ext_dir}/${name}"--*.sql; \
      fi; \
    done; \
    rm /tmp/allowed; \
    # Nothing that differs from one build to the next, and nothing to install packages with later.
    # ssl-cert makes a key pair, and a link to it under the certificate's hash, on every install.
    find /etc/ssl -name '*snakeoil*' -delete; \
    find /etc/ssl/certs -xtype l -delete; \
    # systemd, which comes as a dependency, writes a random machine id. Images ship it empty.
    if [ -e /etc/machine-id ]; then : > /etc/machine-id; fi; \
    rm -f /etc/apt/sources.list.d/pgdg.sources /etc/apt/sources.list.d/debian.sources /etc/apt/apt.conf.d/10-snapshot /usr/share/keyrings/pgdg.asc; \
    # debconf writes its database in a different order on every install; it is only read to install packages.
    rm -rf /var/lib/apt/lists/* /var/cache/apt /var/log/apt /var/log/dpkg.log /var/log/alternatives.log /var/cache/ldconfig/aux-cache /var/cache/fontconfig /var/cache/debconf/*.dat /var/cache/debconf/*-old /var/lib/dpkg/*-old /etc/*-; \
    day="$((SOURCE_DATE_EPOCH / 86400))"; \
    awk -F: -v OFS=: -v day="${day}" '$3 != "" { $3 = day } { print }' /etc/shadow > /etc/shadow.new; \
    cat /etc/shadow.new > /etc/shadow; \
    rm /etc/shadow.new; \
    mkdir -p /etc/origin

COPY --from=overlay / /

ENV ORIGIN_DB_ENGINE=postgresql \
    ORIGIN_DB_ENGINE_MAJOR=${PG_MAJOR}
EXPOSE 5432
STOPSIGNAL SIGTERM
LABEL org.opencontainers.image.source="https://github.com/origincloudhq/database-agent" \
      org.opencontainers.image.title="Origin Cloud PostgreSQL ${PG_MAJOR} engine image" \
      org.opencontainers.image.licenses="Apache-2.0"
ENTRYPOINT ["/usr/local/bin/origin-database-agent"]
CMD ["run"]
