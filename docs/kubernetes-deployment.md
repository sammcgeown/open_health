# Design: dashboard on Kubernetes, ring sync on the Mac

Status: **phases 1–5 implemented** (server hardening, ingest + `oura push`, image +
manifests, `oura agent` + LaunchAgent; runbook:
[`deploy/k8s/README.md`](../deploy/k8s/README.md)). Phase 6 is still a proposal. None of it changes how the local `oura dashboard` works.

## Goal

- The **web dashboard** (`oura dashboard` + the Python model runners) runs as a
  service in Kubernetes, reachable from any browser you trust.
- A **local agent on the Mac** keeps doing the one thing only it can do — talk to the
  ring over Bluetooth — and pushes the new data to the cluster.
- The Mac's local store (`data/oura.db` and the files next to it) stays the
  **source of truth** for ring data. Pushing only ever **reads** it. The agent keeps
  no state in `data/`.

## Overview

```mermaid
flowchart LR
  subgraph Mac["Mac (LaunchAgent)"]
    ring((Oura ring)) -- BLE --> sync["oura sync"]
    sync -- writes --> db[("data/oura.db<br/>feature_modes.json<br/>oura.key")]
    db -- read-only --> push["oura push"]
    poll["oura agent<br/>(command poll)"] -.runs.-> sync
  end

  subgraph K8s["Kubernetes · namespace open-health"]
    ing["Ingress / Tailscale<br/>TLS + auth"] --> svc["Service :8090"]
    svc --> pod["Deployment (1 replica)<br/>oura dashboard --serve-mode remote"]
    pod --- pvc[("PVC: /var/lib/open-health<br/>oura.db · profile.json<br/>bedtime_overrides.json · nssa_cache.json")]
    pod --- models[("models volume (read-only)<br/>*.pt / *.bin")]
  end

  push -- "HTTPS, bearer token<br/>POST /api/ingest/*" --> ing
  poll -- "HTTPS long-poll<br/>GET /api/agent/commands" --> ing
  browser["Browser"] -- "HTTPS + SSO" --> ing
```

Every connection goes **out from the Mac**. The cluster never needs to reach the Mac,
so there's no port forwarding or inbound firewall rule at home.

## Why incremental ingest, not shipping the database file

There were three options:

| Option | Verdict |
|---|---|
| **A. Upload a snapshot of `oura.db`** (`Store::export_to`) after each sync and swap it in on the server | Simple, but it **overwrites state that is created on the server**: research markers live in `oura.db`'s `readings` table (`research_export::add_marker`), so a swap loses them. It also re-sends the whole file every time. |
| **B. Push new rows to an ingest API** | **Chosen.** The store is already built for it: `events` has `UNIQUE(serial, tag, ring_timestamp, body)`, so `INSERT OR IGNORE` makes every push idempotent. Rows the server creates are never touched. |
| C. Litestream/LiteFS replication | Adds object storage and a sidecar, and it is still a one-way replica, so it has the same overwrite problem as A. |

## Who owns which data

| Data | Written by | Lives on | Flow |
|---|---|---|---|
| `events`, `device`, `sync_state` | `oura sync` | Mac (source) → server (copy) | push |
| `readings` (battery, etc.) | `oura sync` | Mac → server | push |
| `readings` of kind research-marker | dashboard | **server only** | — |
| `feature_modes.json` | `oura sync`, feature toggle | Mac → server | push (whole file) |
| `profile.json`, `bedtime_overrides.json` | dashboard | **server only** | — |
| `nssa_cache.json`, `activity_cache.json`, `cva_cache.json` | model runners | server (cache, rebuildable) | — |
| `summary_cache.json` | dashboard | server (cache, rebuildable) | — |
| `oura.key` (ring auth key) | pairing | **Mac only — never pushed** | — |
| Oura model files | you | server, read-only volume | provisioned once |

The cluster never holds the ring key. That's deliberate: a compromised dashboard can
read your health data, but it can't take control of the ring.

## Component 1 — Mac agent

New CLI subcommands, so the agent is the same `oura` binary:

### `oura push --server https://health.example --token-file ~/.config/open-health/ingest.token`

1. `GET /api/ingest/state` → server returns, per serial, the highest **source** row ids
   it has accepted: `{ "serial": { "events": 123456, "readings": 789 } }`, plus its
   `decoder_version`.
2. Open the local DB with `Store::open_read_only` (or reuse the open `Store` when it
   runs straight after `sync`).
3. If the local max id is *below* the server watermark (local DB was rebuilt), restart
   from 0. Dedup makes that safe.
4. Send rows with `id > watermark` in chunks (~2,000 rows, gzip'd JSON; `body`
   base64): `POST /api/ingest/events`, `POST /api/ingest/readings`. Each chunk
   carries `{source_id_max, rows[]}`. The server commits the rows and advances the
   watermark **in the same transaction**, so a dropped connection just resends.
5. `POST /api/ingest/device` with the `device` row, `sync_state.last_sync_unix`
   (drives the dashboard's freshness label) and the contents of `feature_modes.json`.

The agent stores no state of its own. The watermark lives on the server, so wiping
the server's volume just means the next push re-sends everything (~8 MB today).

### `oura agent` (the long-running LaunchAgent)

- Every **15 min**: `oura sync` (existing code, existing retry logic) → `oura push`.
- Keeps a long-poll open on `GET /api/agent/commands` so the dashboard's buttons keep
  working (see Component 3).
- Runs as a **LaunchAgent** (per-user, `~/Library/LaunchAgents/…plist`), **not** a
  LaunchDaemon: Bluetooth access needs the user session's TCC grant. The first run
  shows the macOS Bluetooth prompt, which must be approved for the `oura` binary.
- The token is read from a `0600` file or the Keychain, never from argv.

## Component 2 — dashboard server changes

`crates/oura-cli/src/dashboard.rs` assumes it only ever runs on loopback. To run in a
pod it needs:

1. **A real HTTP layer (blocker).** `handle()` does a single `sock.read` into an
   8 KiB buffer and treats everything after `\r\n\r\n` as the body. Behind an ingress
   proxy, headers and body often arrive as separate reads, and ingest chunks are much
   larger than 8 KiB. Moving the router to `axum`/`hyper` (tokio is already a
   dependency) fixes this and gives proper `Content-Length` handling, streaming for
   `/api/live-hr`, and gzip request bodies.
2. **Configurable bind and host check.** Add `--bind 0.0.0.0` and
   `--allowed-host health.example` (repeatable). Keep the current loopback-only
   default for local use. Keep the `X-Oura-Dash` CSRF header check as it is.
3. **`--serve-mode remote`**, which:
   - turns off `/api/sync`, `/api/feature` and `/api/live-hr` as direct BLE calls and
     sends them through the agent command queue instead (Component 3);
   - returns 404 from `GET/POST /api/ring-key` (there is no key on the server);
   - turns on `/api/ingest/*` and `/api/agent/*`. Those require
     `Authorization: Bearer <token>`, checked in constant time against a mounted
     Secret.
4. **Ingest writes through `oura-store`** (`Store::open`, `insert_event` /
   `commit_batch`), so WAL mode, `synchronous=FULL` and decoding all stay in one
   place. If the agent's `decoder_version` doesn't match the server's, reject with
   `409` so the two binaries get upgraded together. (Or accept the push and run
   `redecode`.)
5. **Cache invalidation already works.** `cached_summary` keys on `oura.db`'s mtime,
   so a finished ingest invalidates the summary automatically. Optionally, warm the
   cache in the background after each ingest so the first page load after a sync is
   fast.
6. **`GET /healthz`**, which is cheap and doesn't touch the models. Probes must not hit
   `/api/summary`.
7. **Timezone.** The pod runs in UTC, so `local_tz_offset_hours()` is 0, which already
   makes the server use the browser's `?tz=`. Pass `--tz-offset 0` explicitly so that
   doesn't depend on the container's TZ.

## Component 3 — remote control through the agent (optional, phase 2)

The Sync button and capability toggles keep working without the cluster ever
reaching the Mac:

```
browser ──POST /api/sync──▶ server: enqueue {id, kind:"sync"}  ──▶ 202 {id}
agent   ──GET /api/agent/commands (long-poll 30 s)──▶ receives {id, kind:"sync"}
agent   runs run_sync() locally → oura push
agent   ──POST /api/agent/commands/{id}/result {ok, message}──▶ server
browser ──GET /api/commands/{id} (poll)──▶ {ok, message} → reload summary
```

- Queue: an in-memory `tokio` map in the single pod is fine. Commands expire after
  ~5 min, and the UI shows "agent offline" if the agent hasn't polled in more than
  60 s.
- `feature` commands carry `{feature, mode}`. The agent checks them against the same
  whitelist `run_feature` uses before touching the ring.
- **Live HR** would need streaming: the agent POSTs ndjson and the server relays it to
  the browser over SSE. That's the most complex piece, so **leave it local-only at
  first** (hide the button in remote mode).
- `app.js` needs one change: the sync/feature handlers become "submit, then poll the
  command id". `OuraApp.swift` doesn't change, because iOS syncs on its own.

## Component 4 — container image

Multi-stage `Dockerfile` at the repo root:

1. `rust:1-bookworm` → `cargo build --release -p oura-cli`. On Linux, `btleplug` pulls
   in `dbus` (`libdbus-sys`), so either install `libdbus-1-dev` in the build stage and
   `libdbus-1-3` at runtime (quick), or, better, put BLE behind a default `ble` cargo
   feature and build the server with `--no-default-features` (smaller and cleaner,
   with no Bluetooth stack in the pod).
2. `python:3.12-slim-bookworm` runtime: CPU-only torch from
   `https://download.pytorch.org/whl/cpu` (`torch==2.9.*`, `numpy`), copy `tools/`,
   `dashboard/web/` and the binary into `/app`, and set `WORKDIR /app` so
   `pyrunner::repo_root` finds `tools/run_activity_model.py`.
3. Env: `OURA_PYTHON=/usr/local/bin/python`, `OURA_MODELS_DIR=/models`,
   `OURA_DB_FILE=/var/lib/open-health/oura.db`. Run as a non-root UID with a
   read-only root filesystem.
4. **Don't bake the models into the image.** They're Oura's proprietary IP. Even a
   private registry image is easy to leak by accident. Mount them instead (below).
5. Build multi-arch (`linux/amd64,linux/arm64`) if the cluster has ARM nodes
   (Pi, Ampere).

## Component 5 — Kubernetes resources

```
namespace/open-health
├── deployment/open-health-dashboard   replicas: 1, strategy: Recreate
├── pvc/open-health-data               5Gi, RWO, block-backed (NOT NFS — SQLite WAL)
├── pvc/open-health-models             1Gi, RWO/ROX, mounted readOnly at /models
├── secret/open-health-ingest          ingest token (also on the Mac)
├── service/open-health                ClusterIP :8090
├── ingress (or Tailscale operator)    TLS + SSO, ingest/agent paths bypass SSO
├── networkpolicy                      ingress only from ingress-controller; egress DNS
│                                      + www.ebi.ac.uk:443 (DNA PGS fetch) only
└── cronjob/open-health-backup         nightly sqlite backup of server-only state
```

Key points:

- **One replica, `Recreate`.** SQLite is single-writer and the PVC is RWO, so a
  rolling update would deadlock on the volume or end up with two writers.
- **Resources:** start at `requests: {cpu: 500m, memory: 1Gi}`,
  `limits: {memory: 3Gi}`. The first `/api/summary` runs the sleep, CVA, activity
  and illness runners at the same time.
- **Probes:** `readinessProbe` and `livenessProbe` on `/healthz`. Add a
  `startupProbe` if you warm the cache on boot.
- **Models volume:** fill it once with
  `kubectl cp notes/models/ <pod>:/models` from a temporary pod, or an initContainer
  that pulls a private OCI artifact (`oras pull`) using a registry Secret. Or mount it
  writable, set `OURA_ALLOW_MODEL_UPLOAD=1`, and upload through the dashboard's
  Models panel (opt-in, because the dashboard has no login of its own).
- **Backups:** the Mac re-pushes ring data, so only **server-only** state needs
  backing up: `profile.json`, `bedtime_overrides.json`, and marker rows. A CronJob
  that runs `sqlite3 oura.db ".backup …"` plus a tarball of the sidecars to object
  storage (or a VolumeSnapshot, if your CSI driver supports them) is enough.

### Exposure and auth (pick one)

1. **Tailscale (recommended for a personal cluster).** Use the Tailscale Kubernetes
   operator to expose the Service on your tailnet only. The Mac and your phone are
   already on it, the URL isn't on the public internet, and you get TLS through
   MagicDNS certs. Keep the bearer token on the ingest endpoints anyway.
2. **Public ingress.** cert-manager TLS plus `oauth2-proxy` (or Authelia/Authentik)
   in front of `/`. Route `/api/ingest/*` and `/api/agent/*` through a second Ingress
   **without** SSO but with the bearer token, and rate-limit it.

This is health data. Don't expose the dashboard without an auth layer in front: the
app has no user auth of its own.

## Blood and DNA pages

Both read from local directories (`OURA_BLOOD_FILES`, `OURA_DNA_FILES`), and
`POST /api/blood/import` takes a **server-side file path**. In the cluster:

- Mount a third PVC for blood and DNA files, or turn those pages off in remote mode
  for the first release.
- Later: replace path import with a multipart upload endpoint. That needs the HTTP
  layer change from Component 2 anyway.

## Rollout plan

1. ✅ **Server hardening (no behavior change locally):** axum router, `--bind`,
   `--allowed-host`, `/healthz`, BLE cargo feature. The local `oura dashboard` keeps
   working exactly as it does now.
2. ✅ **Ingest:** `/api/ingest/*` + server watermark table + `oura push`. Test against a
   **copy** of the DB (`cp data/oura.db /tmp/…`), never `data/` itself. Check that
   the summary JSON from the server matches the local `/api/summary` for the same
   tz.
3. ✅ **Image + manifests:** root `Dockerfile` + allowlist `.dockerignore`, GHCR
   workflow, Kustomize `deploy/k8s/base` + `overlays/example` (Gateway API +
   cert-manager), models PVC + `load-models.sh`, nightly backup CronJob.
   `$OURA_ALLOWED_HOSTS` sets the allowed hosts from the pod spec. Implementation
   notes:
   - Ingest is enabled whenever `OURA_INGEST_TOKEN_FILE` is set; a separate
     `--serve-mode remote` flag was not needed for this phase.
   - The NSSA C ops are compiled in the image, since there's no compiler at runtime.
   - `/app/dna/scores` is a PVC subPath because `dna_dir()` is fixed to the repo root.
   - The illness runner now honours `OURA_MODELS_DIR`.
4. ✅ **`oura agent` + LaunchAgent plist**, scheduled sync → push
   (`deploy/macos/install-agent.sh`). Implementation notes:
   - Sync runs as a child `oura sync`, stopped once it has saved nothing for 5 min
     (`--sync-timeout`) or after 1 h. A slow link that keeps delivering batches is
     left to finish, and a stopped sync resumes from its checkpoint. That code is
     shared with the dashboard's Sync button in `sync_runner.rs`.
   - The token comes from a file or the macOS Keychain (`--token-keychain`), and
     `oura push` accepts either too.
   - `build.rs` embeds an `Info.plist` with `NSBluetoothAlwaysUsageDescription`, so a
     binary started by launchd can get its own Bluetooth grant.
   - The wait between cycles runs on the wall clock, so it survives the Mac sleeping.
   - The command long-poll is left for phase 5.
5. ✅ **Command queue** for Sync and feature toggles, plus the `app.js` changes.
   Implementation notes:
   - `--serve-mode auto|local|remote` (`$OURA_SERVE_MODE`). `auto`, the default,
     picks remote when an ingest token is set and the build has no Bluetooth (the
     image). Remote needs the ingest token: the agent's `/api/agent/*` calls use it.
   - The queue (`commands.rs`) is in memory in the single pod. A double click reuses
     the waiting command. Commands that wait 5 min, or run 25 min without a result,
     fail. A waiting command fails at once if the agent goes offline.
   - The agent counts as online if it polled in the last 90 s or is running a
     command. Offline clicks are refused (the button says "Mac offline") rather than
     queued for later.
   - `oura agent` long-polls (25 s) beside its schedule, sharing one Bluetooth lock
     with it. A Sync click that arrives during a scheduled sync waits for it and
     reports its result instead of syncing a second time. It re-checks feature requests against `sync_runner::FEATURES`. A
     successful toggle is mirrored into the server's `feature_modes.json`.
   - `GET /api/config` tells the page the mode, the optional pages and the agent's
     state. Remote mode hides live HR and the ring-key tools (those routes don't
     exist there).
   - `--disable-blood` / `--disable-dna` (`$OURA_DISABLE_BLOOD`, `$OURA_DISABLE_DNA`)
     remove those pages, their APIs and their header links in either mode.
6. (Later) live HR relay, blood/DNA uploads (the models upload endpoint is a
   template for these).

## Open questions

- ~~Where is the cluster, and is it on Tailscale?~~ The target is a homelab cluster
  with a Cilium Gateway on a LAN-only LB pool, cert-manager and Vault Secrets
  Operator, and no Tailscale. The example overlay follows that pattern. SSO is still
  undecided.
- ~~ARM nodes?~~ The target cluster is amd64. CI builds amd64 by default, and arm64 can be added on demand.
- Should the local Mac dashboard keep running as well? If it does, `profile.json`
  will drift between the two copies. Simplest answer: the server owns it, and the
  agent can pull it down if the local dashboard is still needed.
