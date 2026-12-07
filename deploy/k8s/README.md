# Running the dashboard on Kubernetes

Runbook for phase 3 of [docs/kubernetes-deployment.md](../../docs/kubernetes-deployment.md).
The web dashboard runs in a pod. The Mac keeps the ring (Bluetooth) and delivers new
data with `oura push`.

```
deploy/k8s/
├── base/                 site-neutral: namespace, PVCs, Deployment, Service,
│                         NetworkPolicies, nightly backup CronJob
├── overlays/example/     Gateway API + cert-manager, ingest-token Secret,
│                         hostname / storage class / image placeholders
└── load-models.sh        fills the models PVC from notes/models
```

## 1. Image

```bash
docker build -t open-health-dashboard .                                    # CI / big builder
podman build --build-arg CARGO_PROFILE_RELEASE_LTO=thin -t open-health-dashboard .  # 2 GiB VM
```

`.github/workflows/dashboard-image.yml` builds `linux/amd64` and pushes to
`ghcr.io/<owner>/open-health-dashboard`:

| Trigger | Tags |
|---|---|
| push to any branch (image-affecting paths) | `:<full commit SHA>`, `:dev` |
| tag `v1.2.3` | `:1.2.3`, `:1.2`, `:1`, `:latest` |
| tag `v1.3.0-rc.1` (pre-release) | `:1.3.0-rc.1` only |
| pull request | build only, nothing pushed |

`:dev` follows the newest branch build and `:latest` the newest release. In an overlay,
pin a commit SHA or a version, not a moving tag. To cut a release:
`git tag v0.1.0 && git push origin v0.1.0`. For arm64 (a Pi or Ampere cluster), run
the workflow manually with `platforms=linux/amd64,linux/arm64`. The arm64 build runs
under emulation, so it is slow. New GHCR packages are private: either make the package
public (the image holds no data or models) or give the cluster an `imagePullSecret`.

What's in the image:

- `oura` built with `--no-default-features` (no Bluetooth or dbus), Python 3.12, CPU-only
  torch, `tools/`, `dashboard/web/`, `dna/catalog.json`, and the NSSA native ops,
  precompiled under the name `tools/nssa_ops.py` looks for.
- **No** health data and **no** models. `.dockerignore` is an allowlist, so
  `oura.db`, `data/`, `*.key` and `notes/models` never reach the builder.
- Runs as UID 10001 with a read-only root filesystem. It writes only to
  `/var/lib/open-health` (the PVC) and `/tmp`.

| Env (set in the image) | Value |
|---|---|
| `OURA_DB_FILE` | `/var/lib/open-health/oura.db` (sidecar JSON files are stored next to it) |
| `OURA_MODELS_DIR` | `/models` (read-only PVC) |
| `OURA_PYTHON` | `/usr/local/bin/python` |
| `OURA_BLOOD_FILES` / `OURA_DNA_FILES` | `/var/lib/open-health/{blood,dna}` |
| `OURA_ALLOWED_HOSTS` | *set by the overlay*: the hostname browsers use, comma-separated |
| `OURA_INGEST_TOKEN_FILE` | *set by the base*: the mounted `open-health-ingest` Secret |

## 2. Overlay

Copy `overlays/example`. The best place for the copy is your GitOps repo, with its
`resources` pointing at this base via a pinned remote ref. Then replace the
placeholders:

- `health.example.com`: in the `OURA_ALLOWED_HOSTS` patch, the Gateway listener and the HTTPRoute.
- `ghcr.io/OWNER/...` and its tag (pin a version or a full commit SHA, not `:dev`/`:latest`).
- `my-block-storage`: the data PVC **must** be block storage (Longhorn, Ceph
  RBD, …), not NFS, because SQLite WAL needs it.
- `my-gateway-class`, `my-cluster-issuer`, and, if you use Cilium, an LB-IPAM pool
  label to keep the address LAN-only.
- The ingest token. The example generates the Secret from a gitignored
  `ingest.token` file. With Vault Secrets Operator, drop the `secretGenerator` and add
  a `VaultStaticSecret` with `destination.name: open-health-ingest` holding a `token`
  key, plus `rolloutRestartTargets: [{kind: Deployment, name: open-health-dashboard}]`.

> ⚠ The dashboard has **no user authentication**. Keep it on a private address
> (LAN-only LB pool or Tailscale) or put SSO in front of everything except
> `/api/ingest/`. That path is protected by the bearer token instead.

```bash
openssl rand -hex 32 | tr -d '\n' > deploy/k8s/overlays/<yours>/ingest.token
kubectl apply -k deploy/k8s/overlays/<yours>       # or commit it for Argo CD
```

## 3. Models

The pod starts without models. Every night then shows the built-in "signal estimate".
To load the real models once:

```bash
deploy/k8s/load-models.sh notes/models     # scales the dashboard to 0 while copying
```

It copies every top-level `*.pt` / `*.bin` from that directory (about 60 MB). The runners
need at least `sleepstaging_2_6_0.pt` + `sleepstaging_2_6_0_classifier.bin`,
`cva_1_3_0.pt`, `automatic_activity_detection_3_1_12.pt`,
`steps_motion_decoder_2_0_0.pt` and `illness_detection_0_5_1.pt`.

**Or upload them in the browser.** The dashboard's Models panel (chip icon) lists each
slot and its file. It can also upload, delete and swap files (yours or Oura's) when
the server allows it. In your overlay, make the models mount writable and turn the
flag on:

```yaml
patches:
  - target: { kind: Deployment, name: open-health-dashboard }
    patch: |-
      - op: add
        path: /spec/template/spec/containers/0/env/-
        value: { name: OURA_ALLOW_MODEL_UPLOAD, value: "1" }
      - op: remove
        path: /spec/template/spec/containers/0/volumeMounts/2/readOnly   # the models mount
      - op: remove
        path: /spec/template/spec/volumes/1/persistentVolumeClaim/readOnly
```

The dashboard has no login, so anyone who can reach it can then replace a model.
TorchScript loaded by the runners is code, so only do this behind your own
authentication (or on a LAN you trust). Uploads are streamed to disk (limit 1 GiB) and
saved atomically. If a reverse proxy sits in front, raise its request-body limit
(e.g. nginx `client_max_body_size 64m`); Cilium / Envoy Gateway don't cap it by default.

## 4. Push data from the Mac

Use the same token as the Secret. Keep it in a `0600` file or the Keychain, never on
the command line:

```bash
install -m 600 deploy/k8s/overlays/<yours>/ingest.token ~/.config/open-health/ingest.token
# or: security add-generic-password -s open-health-ingest -a open-health -w   (prompts)

oura push  --server https://health.example.com --token-file ~/.config/open-health/ingest.token
oura agent --server https://health.example.com --token-file … --once     # one sync → push
```

The first push sends everything (~100k+ events). After that, pushes are incremental and
idempotent. To keep it running, install the agent as a LaunchAgent. It runs sync →
push every 15 min, comes back after a reboot, and restarts if it crashes:

```bash
cargo build --release -p oura-cli
deploy/macos/install-agent.sh --server https://health.example.com \
    --token-file ~/.config/open-health/ingest.token        # or --token-keychain open-health-ingest
tail -f ~/Library/Logs/open-health/agent.log
deploy/macos/install-agent.sh --uninstall
```

- The installer copies `oura` to `~/Library/Application Support/open-health/` and
  ad-hoc signs it. That binds the `Info.plist` embedded by `build.rs`, which carries
  `NSBluetoothAlwaysUsageDescription`, so macOS asks whether **oura** may use
  Bluetooth on the first run. Allow it. Re-running the installer after a rebuild
  changes the signature, so macOS asks again.
- The DB defaults to `data/oura.db`, with the ring key found next to it. The agent
  only reads it to push and keeps no state of its own.
- A failed sync still pushes, and a failed push is retried on the next cycle. Waits
  run on the wall clock, so a Mac waking from sleep catches up straight away.
- If you click Sync on a local `oura dashboard` while the agent is mid-sync, one of
  the two misses the ring and retries on its next run.

## Checks

```bash
kubectl -n open-health get pods,pvc
curl -s https://health.example.com/healthz                      # → ok
kubectl -n open-health logs deploy/open-health-dashboard
kubectl -n open-health create job --from=cronjob/open-health-backup backup-now
```

## Not yet in remote mode

- **Sync / feature toggles / Live HR** buttons: the pod has no Bluetooth, so they
  report an error. They move to the agent command queue in phase 5.
- **`/api/ring-key`** is still mounted, but it can't do anything. No key file exists
  on the PVC, so GET and POST both fail with "started without --key-file". Never
  copy `oura.key` into the volume. Phase 5 (`--serve-mode remote`) removes the route.
- **Blood / DNA**: the directories exist on the PVC. Files have to be copied in with
  `kubectl cp`, and an upload endpoint is still to do.
