# Stage 1a: cargo-chef shared base
#
# `cargo-chef` produces a stable "recipe" (Cargo.toml/lock-derived) so the
# dep-cache layer only invalidates when *dependencies* change, not when
# workspace source changes. Replaces the previous hand-enumerated stub-lib
# trick (which silently omitted `engine-postgis` when the workspace grew)
# with a self-maintaining mechanism that picks up new crates automatically.
# The builder and runtime stages MUST share one Debian release: the binary
# picks up versioned glibc symbols from the BUILDER's distro, and a newer
# builder glibc than the runtime's fails at startup ("GLIBC_X.YY not
# found"). `rust:1.94-slim` silently rebased bookworm→trixie upstream on
# 2026-04-10; the mismatch stayed latent until a dependency first used a
# glibc-2.38 symbol (icechunk 2.1, #578) and then broke production. Pin
# the distro in BOTH stages' tags so a base-image rebase can never split
# the pair again.
# Keep the Rust version current with the stable toolchain CI and local
# builds use, at the newest `rust:<x.y>-slim-trixie` tag published. The
# `notices` stage below uses the same tag and cargo-chef version.
FROM rust:1.99-slim-trixie AS chef
WORKDIR /build
RUN cargo install cargo-chef --locked --version 0.1.71

# Stage 1b: derive recipe.json from the full workspace
#
# `cargo chef prepare` only reads Cargo.toml + Cargo.lock, so recipe.json is
# stable across source-only changes — the next stage's cache hits.
FROM chef AS planner
COPY . .
# NB: `cargo chef prepare` (0.1.71) takes no `--features` — the recipe captures
# the full manifest incl. the *optional* `icechunk` dep, so the builder's
# `cook --features icechunk` pre-warms those crates from it. (Newer cargo-chef
# adds `prepare --features`; not needed / not supported here.)
RUN cargo chef prepare --recipe-path recipe.json

# Stage 1c: builder
FROM chef AS builder
#
# System dependencies:
#  - `pkg-config`, `libssl-dev`, `clang` — needed by libaec-sys (GRIB
#    CCSDS compression). `clang` provides libclang for bindgen.
#  - `make` — pip-installed `cmake` ships a static binary but still
#    drives `make` for its Unix Makefiles generator. Without an explicit
#    `make` install, libaec-sys's build script fails with "CMake was
#    unable to find a build program corresponding to 'Unix Makefiles'".
#    `clang` Recommends `make` but `--no-install-recommends` blocks that.
#  - `cmake` via pip — libaec-sys requires cmake ≥3.26, but Bookworm
#    main ships 3.25. The bookworm-backports route (cmake 3.31) was
#    tried and abandoned: apt's solver fails to resolve `libjsoncpp25`
#    across the main/backports boundary on current `rust:1.94-slim` even
#    though the package is in main. `pip install --break-system-packages
#    cmake` ships a self-contained static binary that sidesteps the
#    system-package solver entirely. PEP 668 makes Debian's Python
#    "system-managed" — `--break-system-packages` is the documented way
#    to opt out for build-stage tooling. Build-stage only; never lands
#    in the runtime image.
RUN apt-get update && apt-get install -y --no-install-recommends \
        pkg-config libssl-dev clang make python3-pip ca-certificates && \
    pip install --break-system-packages cmake && \
    rm -rf /var/lib/apt/lists/*

# Cook the dep tree from the recipe. This is the layer that benefits most
# from cross-build caching — input is just `recipe.json` (manifests only),
# so it stays cache-valid until any Cargo.toml or Cargo.lock changes.
# Source changes do *not* invalidate it. `type=gha,mode=max` on the
# workflow's `cache-to` exports this layer.
#
# Cargo features compiled into the server. Defaults to `icechunk` (read
# transactional/versioned Icechunk Zarr repos; ~+8 MB, object_store S3 backend —
# no AWS SDK, #339). Build a leaner image without it via
# `--build-arg CARGO_FEATURES=""`, or pass a custom set. Threaded through BOTH
# `cook` and `build` so the cooked dep cache matches the final build.
ARG CARGO_FEATURES="icechunk"
COPY --from=planner /build/recipe.json recipe.json
# The root manifest's `[patch.crates-io]` puts third-party/libaec-sys, which
# builds libaec from the sources it holds, in place of crates.io's
# libaec-sys. The recipe holds no sources, and `grib`, cooked here, compiles
# against that crate, so it is copied in whole first.
COPY third-party/libaec-sys third-party/libaec-sys
# `--locked`: build strictly against the committed Cargo.lock (matches the
# release build) — important now that the default feature set pulls rev-pinned
# `[patch.crates-io]` git forks; no silent re-resolution in the shipped image.
RUN cargo chef cook --release --locked --recipe-path recipe.json -p server \
        ${CARGO_FEATURES:+--features "$CARGO_FEATURES"}

# Now copy the actual workspace source and build. Only the changed
# workspace member's crate needs to recompile; deps are already linked.
COPY . .
# Force the workspace crates to recompile against the REAL source.
#
# `cargo chef cook` (above) compiled every workspace crate as an empty stub.
# `COPY . .` then lays down the real sources, but BuildKit preserves their
# build-context mtime (the git-checkout time). When the `cook` layer is rebuilt
# (any Cargo.lock change busts its cache), its stub artifacts in `target/` end
# up with a *newer* mtime than these just-copied real sources — so cargo's
# mtime-based fingerprint decides the workspace crates are "up to date" and
# links the stale stub objects, silently shipping a binary that lags the
# source. (Observed in prod: an engine fix was present in the image's source
# but absent from its compiled binary.) `touch`ing the sources to "now"
# guarantees a real recompile of the workspace crates while still reusing
# cook's (untouched) dependency artifacts.
RUN find crates -type f -exec touch {} +
RUN cargo build --release --locked -p server \
        ${CARGO_FEATURES:+--features "$CARGO_FEATURES"}

# Stage 1d: third-party notices (#1081)
#
# The licences of everything compiled into the server, generated from
# Cargo.lock at build time instead of committed, so a dependency bump cannot
# leave them stale (scripts/third_party_notices.sh, about.toml). They cover
# every release target and the `icechunk` build, so they are the same for
# each image platform: the stage runs once, natively, on the build platform
# rather than under emulation, in parallel with the builder.
#
# Only the last two lines see the sources, and before them
# third-party/libaec-sys, the `[patch.crates-io]` crate that `cargo fetch`
# reads (see the builder). The pinned tool installs cache until their lines
# or the base image change. The crates of every release
# target are fetched into the image from the planner's recipe.json, the
# manifests and Cargo.lock that `cargo chef cook --no-build` lays out as a
# skeleton without compiling, so that layer caches like the builder's cook
# and crates.io is contacted again only when a dependency changes. The
# script's own `cargo fetch` then finds every crate already present.
FROM --platform=$BUILDPLATFORM rust:1.99-slim-trixie AS notices
WORKDIR /build
RUN cargo install cargo-chef --locked --version 0.1.71
RUN cargo install cargo-about --locked --version 0.9.2 --features cli
COPY --from=planner /build/recipe.json recipe.json
COPY third-party/libaec-sys third-party/libaec-sys
RUN cargo chef cook --no-build --recipe-path recipe.json && cargo fetch --locked
COPY . .
RUN scripts/third_party_notices.sh THIRD-PARTY-NOTICES.txt

# Stage 2: Runtime
FROM debian:trixie-slim

# The image is licensed MIT OR Apache-2.0 (#1081). The CI workflows set the
# same value through docker/metadata-action, whose labels override this one.
LABEL org.opencontainers.image.licenses="MIT OR Apache-2.0"

RUN apt-get update && apt-get install -y ca-certificates curl && rm -rf /var/lib/apt/lists/*

RUN groupadd -r dataserver && useradd -r -g dataserver dataserver
# Where `[server] state_dir` points in the documented examples (#1000). A
# named volume mounted here starts with this ownership, so the non-root
# runtime user can write its snapshots.
RUN mkdir -p /var/lib/meteocore && chown dataserver:dataserver /var/lib/meteocore

COPY --from=builder /build/target/release/server /usr/local/bin/dataserver
COPY LICENSE-MIT LICENSE-APACHE /usr/share/doc/meteocore/
COPY --from=notices /build/THIRD-PARTY-NOTICES.txt /usr/share/doc/meteocore/

WORKDIR /data
COPY config.toml ./

USER dataserver

EXPOSE 8000

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD curl -f http://localhost:8000/health || exit 1

CMD ["dataserver"]
