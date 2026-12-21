# syntax=docker/dockerfile:1.7
#
# open_health web dashboard server image (docs/kubernetes-deployment.md, Component 4).
#
#   docker build -t open-health-dashboard .
#
# Contains NO health data and NO Oura models: .dockerignore is an allowlist, and the
# models are mounted read-only at /models at runtime. The ring sync stays on the Mac
# (`oura push`); this image is built without Bluetooth (`--no-default-features`).

ARG RUST_VERSION=1
ARG PYTHON_VERSION=3.12
ARG DEBIAN=bookworm

# ---------------------------------------------------------------- 1. oura binary
FROM rust:${RUST_VERSION}-${DEBIAN} AS build
# Fat LTO (the workspace release profile) needs >2 GiB to link. On a small builder
# (e.g. the default podman/Docker Desktop VM) pass --build-arg CARGO_PROFILE_RELEASE_LTO=thin.
ARG CARGO_PROFILE_RELEASE_LTO=true
# The commit being built, for the dashboard footer (crates/oura-cli/build.rs). The
# context has no .git, so CI passes it: --build-arg OURA_BUILD_SHA=$(git rev-parse HEAD)
ARG OURA_BUILD_SHA=
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
# include_str!'d into the binary as the fallback when dashboard/web/ isn't on disk
COPY dashboard/web dashboard/web
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target,sharing=locked \
    OURA_BUILD_SHA="$OURA_BUILD_SHA" cargo build --release --locked -p oura-cli --no-default-features \
 && install -Dm755 target/release/oura /out/oura

# ------------------------------------------------- 2. NSSA custom ops (native C)
# tools/nssa_ops.py compiles apps/ios/OuraApp/NssaOps.c with `cc` on first use and
# caches it as $XDG_CACHE_HOME/open_health/nssa_ops_<sha256(c+h)[:16]>.so. The
# runtime image has no compiler (and a read-only root), so build it here under the
# exact name the loader looks for. Without it the runner falls back to pure Python
# (~50x slower on the biquad), so this is a speed-up, not a correctness need.
FROM python:${PYTHON_VERSION}-slim-${DEBIAN} AS nssa
RUN apt-get update \
 && apt-get install -y --no-install-recommends gcc libc6-dev \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY apps/ios/OuraApp/NssaOps.c apps/ios/OuraApp/NssaOps.h ./
RUN tag=$(cat NssaOps.c NssaOps.h | sha256sum | cut -c1-16) \
 && mkdir -p /out/open_health \
 && cc -O2 -ffp-contract=off -shared -fPIC NssaOps.c -o "/out/open_health/nssa_ops_${tag}.so" -lm

# ----------------------------------------------------------------- 3. runtime
FROM python:${PYTHON_VERSION}-slim-${DEBIAN}
# CPU-only torch (the runners never touch a GPU); versions match the repo venv
ARG TORCH_VERSION=2.9.1
ARG NUMPY_VERSION=2.5.5
RUN pip install --no-cache-dir \
      --index-url https://download.pytorch.org/whl/cpu \
      --extra-index-url https://pypi.org/simple \
      "torch==${TORCH_VERSION}" "numpy==${NUMPY_VERSION}"

# /app is the "repo root" the binary finds by walking up from its cwd to
# tools/run_activity_model.py (pyrunner::repo_root): runners, on-disk web assets
# and the DNA catalog all resolve from there.
WORKDIR /app
COPY tools tools
COPY dashboard/web dashboard/web
COPY dna/catalog.json dna/catalog.json
COPY apps/ios/OuraApp/NssaOps.c apps/ios/OuraApp/NssaOps.h apps/ios/OuraApp/
COPY --from=nssa /out /opt/open-health/cache
COPY --from=build /out/oura /usr/local/bin/oura
# precompile so imports are fast and nothing tries to write __pycache__ at runtime
RUN python -m compileall -q tools \
 && mkdir -p dna/files dna/scores

ENV OURA_PYTHON=/usr/local/bin/python \
    OURA_MODELS_DIR=/models \
    OURA_DB_FILE=/var/lib/open-health/oura.db \
    OURA_BLOOD_FILES=/var/lib/open-health/blood \
    OURA_DNA_FILES=/var/lib/open-health/dna \
    XDG_CACHE_HOME=/opt/open-health/cache \
    HOME=/tmp \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1

# Non-root; the pod spec adds a read-only root filesystem with writable
# /var/lib/open-health (PVC) and /tmp (emptyDir).
USER 10001:10001
EXPOSE 8090
ENTRYPOINT ["oura"]
# --tz-offset 0: the server is in UTC and uses the browser's ?tz= (don't depend on
# the container's TZ). Pass --allowed-host / $OURA_ALLOWED_HOSTS for the public name
# and $OURA_INGEST_TOKEN_FILE to enable /api/ingest/*.
CMD ["dashboard", "--bind", "0.0.0.0", "--port", "8090", "--tz-offset", "0"]
