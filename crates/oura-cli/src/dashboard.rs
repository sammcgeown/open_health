//! `oura dashboard` — a local web health dashboard following
//! `notes/dashboard-v2-brainstorm.md`.
//!
//! Rust owns the DB + every non-model calculation (per-night HRV/RHR/skin-temp,
//! SpO2 % via Oura's calibration, device/data-health, baselines + deltas, the
//! digest) and the HTTP server. The torch models (sleep hypnogram, activity, CVA)
//! run through the Python runners, shelled out exactly like `oura sessions`. All
//! data stays on this machine.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::{anyhow, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path as AxumPath, RawQuery, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
    Router,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
use tokio::net::TcpListener;

use oura_store::Store;

use crate::commands::{CommandQueue, EnqueueError, Kind};
use crate::ingest::{
    DeviceChunk, EventChunk, EventRow, PhoneAnchorChunk, PhoneAnchorRow, ReadingChunk, ReadingRow,
};
use crate::ingest_store::{IngestDb, Table};

use oura_summary::{profile_path, write_bedtime_override, ModelInputs, ModelOutputs, ModelRunner};
// Re-exported so `dashboard::Demographics` (main.rs) and the profile/feature
// handlers keep working after the summary logic moved into `oura-summary`.
pub use oura_summary::{read_profile, write_feature_mode, write_profile, Demographics};

const INDEX_HTML: &str = include_str!("../../../dashboard/web/index.html");
const STYLES_CSS: &str = include_str!("../../../dashboard/web/styles.css");
const APP_JS: &str = include_str!("../../../dashboard/web/app.js");
const DNA_HTML: &str = include_str!("../../../dashboard/web/dna.html");
const DNA_JS: &str = include_str!("../../../dashboard/web/dna.js");
const DNA_CSS: &str = include_str!("../../../dashboard/web/dna.css");
const BLOOD_HTML: &str = include_str!("../../../dashboard/web/blood.html");
const BLOOD_JS: &str = include_str!("../../../dashboard/web/blood.js");
const BLOOD_CSS: &str = include_str!("../../../dashboard/web/blood.css");

fn read_ring_key(path: Option<&Path>) -> Result<String> {
    let path = path.ok_or_else(|| anyhow!("dashboard was started without --key-file"))?;
    let key = std::fs::read_to_string(path)
        .with_context(|| format!("reading key file {}", path.display()))?;
    validate_ring_key(&key)
}

fn write_ring_key(path: Option<&Path>, key: &str) -> Result<String> {
    let path = path.ok_or_else(|| anyhow!("dashboard was started without --key-file"))?;
    let key = validate_ring_key(key)?;
    std::fs::write(path, format!("{key}\n"))
        .with_context(|| format!("writing key file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

fn validate_ring_key(key: &str) -> Result<String> {
    let key = key.trim();
    if key.len() != 32 || !key.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return Err(anyhow!("auth key must be exactly 16 bytes of hex"));
    }
    Ok(key.to_ascii_lowercase())
}

// ── python model orchestration (shared with `oura sessions` via `pyrunner`) ────
fn repo_root() -> Option<PathBuf> {
    crate::pyrunner::repo_root(Path::new("tools/run_activity_model.py"))
}

fn python_bin(root: &Path) -> PathBuf {
    crate::pyrunner::venv_python(root)
}

/// Bound model subprocesses and drain stdout concurrently (large results must not
/// fill the pipe while the parent waits). A stalled runner is killed and reaped.
fn model_output(
    mut command: Command,
    input: Option<&[u8]>,
    timeout: std::time::Duration,
) -> Option<Value> {
    use std::io::{Read, Write};
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take(32 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    if let Some(input) = input {
        if child
            .stdin
            .take()
            .and_then(|mut pipe| pipe.write_all(input).ok())
            .is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return None;
        }
    }
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => {
                tracing::warn!("model runner timed out or could not be monitored");
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let bytes = reader.join().ok()?.ok()?;
    if !status?.success() {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn run_py_json(root: &Path, py: &Path, script: &str, args: &[String]) -> Option<Value> {
    run_py_json_stdin_optional(root, py, script, args, None)
}

fn run_py_json_stdin(
    root: &Path,
    py: &Path,
    script: &str,
    args: &[String],
    input: &[u8],
) -> Option<Value> {
    run_py_json_stdin_optional(root, py, script, args, Some(input))
}

fn run_py_json_stdin_optional(
    root: &Path,
    py: &Path,
    script: &str,
    args: &[String],
    input: Option<&[u8]>,
) -> Option<Value> {
    let mut command = Command::new(py);
    command.current_dir(root).arg(root.join(script)).args(args);
    model_output(command, input, std::time::Duration::from_secs(180))
}

/// The web dashboard's [`ModelRunner`]: shells out to the Python torch runners,
/// exactly as before, and falls back to Rust signal-based sleep staging when the
/// Python environment or private `.pt` model file is unavailable on a user's PC.
struct PythonRunner;
impl ModelRunner for PythonRunner {
    fn run(&self, input: ModelInputs) -> ModelOutputs {
        let ModelInputs {
            db,
            tz,
            demo,
            sleep_ranges,
        } = input;
        let root = repo_root();
        let py = root.as_deref().map(python_bin);
        let sleep_stdin = serde_json::to_vec(sleep_ranges).unwrap_or_default();
        let sleep_args = vec![
            db.display().to_string(),
            tz.to_string(),
            "--json".into(),
            "--batch".into(),
        ];
        let cva_args = vec![
            db.display().to_string(),
            "--json".into(),
            "--sex".into(),
            demo.sex.to_string(),
            "--age".into(),
            demo.age.to_string(),
            "--height".into(),
            demo.height_m.to_string(),
            "--weight".into(),
            demo.weight_kg.to_string(),
            "--ring".into(),
            demo.ring_size.to_string(),
            // one estimate per local day too, for the vascular-age history chart
            "--daily".into(),
            "--tz".into(),
            tz.to_string(),
        ];
        let act_args = vec![
            db.display().to_string(),
            "--tz".into(),
            tz.to_string(),
            "--json".into(),
        ];
        let illness_args = vec![db.display().to_string(), tz.to_string(), "--json".into()];

        let (mut sleep_batch, cva, activity, illness) = match (root.as_deref(), py.as_deref()) {
            (Some(r), Some(p)) => std::thread::scope(|s| {
                let sh = s.spawn(|| {
                    run_py_json_stdin(r, p, "tools/run_sleep_model.py", &sleep_args, &sleep_stdin)
                });
                let ch = s.spawn(|| run_py_json(r, p, "tools/run_cva_model.py", &cva_args));
                let ah = s.spawn(|| run_py_json(r, p, "tools/run_activity_model.py", &act_args));
                let ih = s.spawn(|| run_py_json(r, p, "tools/run_illness_model.py", &illness_args));
                (
                    sh.join().ok().flatten(),
                    ch.join().ok().flatten(),
                    ah.join().ok().flatten(),
                    ih.join().ok().flatten(),
                )
            }),
            _ => (None, None, None, None),
        };
        if sleep_batch_needs_fallback(sleep_batch.as_ref(), sleep_ranges.len())
            && !sleep_ranges.is_empty()
        {
            let signals = oura_summary::stage_nights_from_signals(db, sleep_ranges);
            sleep_batch = merge_sleep_fallback(sleep_batch, signals);
        }
        ModelOutputs {
            sleep_batch,
            cva,
            activity,
            illness,
        }
    }
}

/// Whether the Python sleep batch must be topped up from the signal estimator.
///
/// `run_sleep_model.py --batch` returns one entry per sleep range, in order: a staged
/// dict, or `null` for a window it couldn't stage (no torch/models, or NSSA inputs
/// missing), still exiting 0. A top-up is needed when the batch is missing, the wrong
/// length (the per-range contract was broken), or carries any null night. Kept beside
/// [`merge_sleep_fallback`] so the "when to fall back" and the "what to replace" stay
/// in agreement — this predicate is the line whose all-or-nothing form was the bug.
fn sleep_batch_needs_fallback(batch: Option<&Value>, range_count: usize) -> bool {
    match batch.and_then(|v| v.as_array()) {
        None => true,
        Some(a) => a.len() != range_count || a.iter().any(Value::is_null),
    }
}

/// Fill the Python sleep batch's missing per-night entries with the signal-derived
/// fallback. `signals` is authoritative on night count and order (exactly one entry
/// per sleep range), so the merged result has one entry per range: the Python staging
/// where present, otherwise the signal estimate.
///
/// A Python `null` (window the model couldn't stage) is replaced by its signal
/// estimate — otherwise the night keeps its physiology but shows no sleep at all.
/// Nights Python staged are preserved. A Python entry with no signal counterpart
/// (length mismatch — not expected from the current producer) is dropped, since
/// without a range it cannot be mapped onto a night anyway; a missing Python entry is
/// simply the signal estimate. If signals are unavailable, the Python batch is
/// returned untouched.
fn merge_sleep_fallback(python: Option<Value>, signals: Option<Value>) -> Option<Value> {
    let Some(Value::Array(sig)) = signals else {
        return python;
    };
    let py = match python {
        Some(Value::Array(py)) => py,
        _ => Vec::new(),
    };
    let merged = sig
        .into_iter()
        .enumerate()
        .map(|(i, s)| match py.get(i) {
            Some(p) if !p.is_null() => p.clone(),
            _ => s,
        })
        .collect();
    Some(Value::Array(merged))
}

/// `build_summary` for the web dashboard — runs the models via Python.
fn build_summary(db: &Path, tz: f64) -> Result<Value> {
    oura_summary::build_summary(db, tz, &PythonRunner)
}

// ── summary cache ─────────────────────────────────────────────────────────────
// build_summary spawns torch subprocesses (~seconds); summary_cache keeps the result
// (memory + summary_cache.json) until an input changes, and the warmer below rebuilds
// it in the background once new data has landed, so a page load is a lookup.

fn summary_token(db: &Path) -> crate::summary_cache::Token {
    let repo = repo_root();
    crate::summary_cache::Token::read(
        db,
        repo.as_deref(),
        crate::models::models_dir(repo.as_deref()).as_deref(),
        oura_store::storage::DECODER_VERSION,
    )
}

/// Cached `build_summary`: recompute only when one of its inputs changed.
fn cached_summary(db: &Path, tz: f64) -> Result<crate::summary_cache::Summary> {
    let _ = oura_store::storage::Store::migrate_if_writable(db);
    crate::summary_cache::get_or_build(db, tz, || summary_token(db), || build_summary(db, tz))
}

/// How often the warmer looks for changed inputs. A push or sync arrives as a burst of
/// writes; a rebuild starts once the inputs have held still for one whole interval, so
/// it runs once per sync rather than once per chunk.
const WARM_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// Keep the summary built: poll the inputs and rebuild when they changed and have
/// settled. Every writer counts the same way — a local sync, an agent push, a profile
/// or bedtime edit, a model upload, the CLI in another process — with no wiring per
/// handler. A build that fails is not retried until the inputs change again.
fn spawn_summary_warmer(db: PathBuf, default_tz: f64) {
    tokio::spawn(async move {
        let mut seen: Option<crate::summary_cache::Token> = None;
        let mut failed: Option<(crate::summary_cache::Token, f64)> = None;
        loop {
            let db = db.clone();
            let (s, f) = (seen.take(), failed.take());
            match tokio::task::spawn_blocking(move || warm_tick(&db, default_tz, s, f)).await {
                Ok((s, f)) => (seen, failed) = (s, f),
                Err(e) => tracing::warn!("summary warmer: {e}"),
            }
            tokio::time::sleep(WARM_POLL).await;
        }
    });
}

type Warm = (
    Option<crate::summary_cache::Token>,
    Option<(crate::summary_cache::Token, f64)>,
);

fn warm_tick(
    db: &Path,
    default_tz: f64,
    seen: Option<crate::summary_cache::Token>,
    failed: Option<(crate::summary_cache::Token, f64)>,
) -> Warm {
    let token = summary_token(db);
    let tz = crate::summary_cache::last_tz(db).unwrap_or(default_tz);
    let settled = seen.as_ref() == Some(&token);
    if crate::summary_cache::is_fresh(db, tz, &token)
        || failed.as_ref() == Some(&(token.clone(), tz))
        // still changing (a sync mid-flight): look again next poll. The very first
        // tick goes ahead: there is nothing to show yet, and a matching disk copy
        // loads without a build.
        || (!settled && seen.is_some())
    {
        return (Some(token), failed);
    }
    match cached_summary(db, tz) {
        Ok(_) => (Some(token), None),
        Err(e) => {
            tracing::warn!("background summary build failed: {e}");
            (Some(token.clone()), Some((token, tz)))
        }
    }
}

/// Everything a request handler needs. Cheap to clone (the one allocation, the
/// allowed-host list, is shared behind an `Arc`), so axum can hand each handler its
/// own copy.
#[derive(Clone)]
struct AppState {
    db: PathBuf,
    tz: f64,
    name: String,
    key_file: Option<PathBuf>,
    allowed_hosts: Arc<Vec<String>>,
    /// Present only when `--ingest-token-file` was given: enables `/api/ingest/*` for
    /// a pushing agent. `None` for a normal local dashboard, so those routes don't
    /// exist and nothing about local behavior changes.
    ingest: Option<IngestConfig>,
    /// `--allow-model-upload`: the Models panel may upload/delete/swap model files.
    /// Listing them (`GET /api/models`) is always available.
    model_uploads: bool,
    /// Remote mode: the ring is on the Mac, so Sync and feature toggles are queued
    /// for the agent (commands.rs) instead of run here. `None` in local mode.
    remote: Option<Arc<CommandQueue>>,
    /// Which optional pages are served.
    pages: Pages,
}

/// How the dashboard reaches the ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ServeMode {
    /// Remote when an ingest token is set and this build has no Bluetooth (the
    /// container image), else local.
    Auto,
    /// The ring is reachable from this machine: Sync, feature toggles and live heart
    /// rate run here over Bluetooth.
    Local,
    /// The ring is on a Mac running `oura agent`: Sync and feature toggles are queued
    /// for it; live heart rate and the ring-key tools are off (no key on the server).
    Remote,
}

/// Optional pages (`--disable-blood`, `--disable-dna`). A disabled page's routes
/// and API don't exist, and its header link is hidden.
#[derive(Clone, Copy, Debug)]
pub struct Pages {
    pub blood: bool,
    pub dna: bool,
}

/// Everything `oura dashboard` was started with.
pub struct ServeOptions {
    pub bind: IpAddr,
    pub port: u16,
    pub db: PathBuf,
    pub tz: f64,
    pub name: String,
    pub key_file: Option<PathBuf>,
    pub allowed_hosts: Vec<String>,
    pub ingest_token: Option<String>,
    pub model_uploads: bool,
    pub mode: ServeMode,
    pub pages: Pages,
    pub seed: Demographics,
}

/// Server-side ingest state: the bearer token to check and the one writable store the
/// ingest handlers share (SQLite is single-writer, so the `Mutex` serializes writes;
/// summary reads still use their own read-only connections under WAL).
#[derive(Clone)]
struct IngestConfig {
    token: Arc<String>,
    store: Arc<Mutex<IngestStores>>,
}

/// The ring-data store (schema, migrations, decoder version) and the ingest rows
/// connection, both on the one server `oura.db`.
struct IngestStores {
    store: Store,
    rows: IngestDb,
}

pub async fn serve(opts: ServeOptions) -> Result<()> {
    let ServeOptions {
        bind,
        port,
        db,
        tz,
        name,
        key_file,
        allowed_hosts,
        ingest_token,
        model_uploads,
        mode,
        pages,
        seed,
    } = opts;
    // seed profile.json from the CLI demographics on first run; afterwards the
    // file is the editable source of truth.
    if !profile_path(&db).exists() {
        let _ = write_profile(&db, &seed.to_json());
    }
    // Remote ingest is opt-in: only when a token is configured do we open the store
    // writable and expose /api/ingest/*. A token read from a file may carry a trailing
    // newline — trim it so it matches the Authorization header byte-for-byte.
    let ingest = match ingest_token {
        Some(token) => {
            let token = token.trim().to_string();
            if token.is_empty() {
                return Err(anyhow!("ingest token is empty"));
            }
            // Store first: it creates and migrates the tables the rows connection writes.
            let store = Store::open(&db).context("opening store for ingest")?;
            let rows = IngestDb::open(&db)?;
            Some(IngestConfig {
                token: Arc::new(token),
                store: Arc::new(Mutex::new(IngestStores { store, rows })),
            })
        }
        None => None,
    };
    let remote = match mode {
        ServeMode::Local => false,
        ServeMode::Remote => true,
        ServeMode::Auto => ingest.is_some() && !cfg!(feature = "ble"),
    };
    if remote && ingest.is_none() {
        return Err(anyhow!(
            "--serve-mode remote needs --ingest-token-file: the Mac agent authenticates \
             with that token to pick up commands"
        ));
    }
    let remote = remote.then(|| Arc::new(CommandQueue::new()));
    // Loopback Host values are always accepted, so the local UI keeps working
    // exactly as before; `--allowed-host` only *adds* names for a proxy/ingress.
    let mut hosts = vec![format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    // Drop blanks (e.g. an empty $OURA_ALLOWED_HOSTS): "" would match a request that
    // sends no Host header at all and slip past the guard.
    hosts.extend(
        allowed_hosts
            .into_iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty()),
    );
    spawn_summary_warmer(db.clone(), tz);
    let state = AppState {
        db,
        tz,
        name,
        key_file,
        allowed_hosts: Arc::new(hosts),
        ingest,
        model_uploads,
        remote,
        pages,
    };
    let listener = TcpListener::bind((bind, port))
        .await
        .context("binding port")?;
    println!("open_oura dashboard running — open http://{bind}:{port} in your browser");
    if state.remote.is_some() {
        println!("remote mode: Sync and feature toggles are run by `oura agent` on your Mac");
    }
    axum::serve(listener, router(state))
        .await
        .context("serving dashboard")?;
    Ok(())
}

/// One BLE operation at a time: `sync`, `feature` and `live-hr` shell out to our own
/// binary, which owns the ring. Held while the subprocess runs.
static BLE_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn router(state: AppState) -> Router {
    // static assets: on-disk under dashboard/web/ when present (editable without a
    // recompile), else the copy embedded at build time — see `asset`.
    macro_rules! file {
        ($name:expr, $embed:expr, $ctype:expr) => {
            get(|| async { asset_resp($name, $embed, $ctype) })
        };
    }
    const HTML: &str = "text/html; charset=utf-8";
    const CSS: &str = "text/css; charset=utf-8";
    const JS: &str = "text/javascript; charset=utf-8";
    let mut app = Router::new()
        .route("/", file!("index.html", INDEX_HTML, HTML))
        .route("/index.html", file!("index.html", INDEX_HTML, HTML))
        .route("/styles.css", file!("styles.css", STYLES_CSS, CSS))
        .route("/app.js", file!("app.js", APP_JS, JS))
        .route("/icons/{*path}", get(icons))
        // Liveness/readiness probe: cheap, never touches the DB or the models, and
        // (via `guard`) answers without a valid Host so a kubelet probe using the
        // pod IP still works.
        .route(
            "/healthz",
            get(|| async { resp(StatusCode::OK, "text/plain; charset=utf-8", b"ok".to_vec()) }),
        )
        .route("/api/config", get(api_config))
        .route("/api/battery", get(api_battery))
        .route("/api/summary", get(api_summary))
        .route("/api/hourly-hr", get(api_hourly_hr))
        .route("/api/research-export", get(api_research_export))
        .route("/api/research-marker", post(api_research_marker))
        .route("/api/profile", get(api_get_profile).post(api_post_profile))
        .route("/api/bedtime", post(api_bedtime))
        .route("/api/models", get(api_models))
        .route("/api/models/assign", post(api_models_assign))
        // uploads stream to disk with their own size cap (models::MAX_UPLOAD_BYTES)
        .route(
            "/api/models/file",
            post(api_models_upload)
                .delete(api_models_delete)
                .layer(DefaultBodyLimit::disable()),
        );
    if state.pages.dna {
        app = app
            .route("/dna", file!("dna.html", DNA_HTML, HTML))
            .route("/dna.html", file!("dna.html", DNA_HTML, HTML))
            .route("/dna.js", file!("dna.js", DNA_JS, JS))
            .route("/dna.css", file!("dna.css", DNA_CSS, CSS))
            .route("/api/dna/files", get(api_dna_files))
            .route("/api/dna/report", get(api_dna_report))
            .route("/api/dna/fetch", post(api_dna_fetch))
            .route("/api/dna/lookup", get(api_dna_lookup));
    }
    if state.pages.blood {
        app = app
            .route("/blood", file!("blood.html", BLOOD_HTML, HTML))
            .route("/blood.html", file!("blood.html", BLOOD_HTML, HTML))
            .route("/blood.js", file!("blood.js", BLOOD_JS, JS))
            .route("/blood.css", file!("blood.css", BLOOD_CSS, CSS))
            .route("/api/blood/report", get(api_blood_report))
            .route("/api/blood/import-dir", post(api_blood_import_dir))
            .route("/api/blood/import", post(api_blood_import));
    }
    // The ring: driven over Bluetooth from here (local), or through the Mac agent's
    // command queue (remote). Remote has no live heart rate (it would need a streaming
    // relay) and no ring-key tools (the key never leaves the Mac).
    if state.remote.is_some() {
        app = app
            .route("/api/sync", post(api_sync_remote))
            .route("/api/feature", post(api_feature_remote))
            .route("/api/commands/{id}", get(api_command_status))
            .route("/api/agent/commands", get(api_agent_next))
            .route("/api/agent/commands/{id}/result", post(api_agent_result));
    } else {
        app = app
            .route("/api/ring-key", get(api_get_ring_key).post(api_post_ring_key))
            .route("/api/sync", post(api_sync))
            .route("/api/live-hr", post(api_live_hr))
            .route("/api/feature", post(api_feature));
    }
    // Remote ingest routes exist only when a token is configured. They carry whole
    // event/reading chunks, so they get a generous body limit (the rest of the app
    // keeps axum's small default). `guard` authenticates them by bearer token.
    if state.ingest.is_some() {
        let ingest = Router::new()
            .route("/api/ingest/state", get(api_ingest_state))
            .route("/api/ingest/events", post(api_ingest_events))
            .route("/api/ingest/readings", post(api_ingest_readings))
            .route("/api/ingest/phone-anchors", post(api_ingest_phone_anchors))
            .route("/api/ingest/device", post(api_ingest_device))
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024));
        app = app.merge(ingest);
    }
    app.fallback(|| async { resp(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec()) })
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// Host + CSRF guard, run before every route (replaces the inline checks the
/// hand-rolled server did at the top of each request).
async fn guard(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    // Health probe must answer without a valid Host (a kubelet probe uses the pod IP).
    if path == "/healthz" {
        return next.run(req).await;
    }
    // Machine-to-machine ingest: authenticated by a constant-time bearer-token check,
    // not the browser Host/CSRF guards (an agent isn't a browser and sets no Host of
    // ours). Routes only exist when ingest is configured; this is defence in depth.
    if path.starts_with("/api/ingest/") || path.starts_with("/api/agent/") {
        let Some(ingest) = st.ingest.as_ref() else {
            return resp(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec());
        };
        let presented = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        if !ct_eq(presented.as_bytes(), ingest.token.as_bytes()) {
            return resp(StatusCode::UNAUTHORIZED, "text/plain", b"unauthorized".to_vec());
        }
        return next.run(req).await;
    }
    // Loopback / allowed-host guard (DNS-rebind protection).
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !st.allowed_hosts.iter().any(|h| h == host) {
        return resp(StatusCode::FORBIDDEN, "text/plain", b"forbidden".to_vec());
    }
    // CSRF guard for mutating/disclosing endpoints: a same-origin fetch can set this
    // header; an <img>/<form> or cross-origin fetch cannot (no CORS preflight is ever
    // approved). GET /api/ring-key is guarded too — it discloses the ring auth key.
    let csrf_ok = req.headers().contains_key("x-oura-dash");
    let needs_csrf = matches!(
        (req.method().as_str(), path.as_str()),
        ("POST", "/api/profile")
            | ("POST", "/api/research-marker")
            | ("POST", "/api/bedtime")
            | ("POST", "/api/sync")
            | ("POST", "/api/live-hr")
            | ("POST", "/api/feature")
            | ("POST", "/api/ring-key")
            | ("GET", "/api/ring-key")
            | ("POST", "/api/dna/fetch")
            | ("POST", "/api/blood/import-dir")
            | ("POST", "/api/blood/import")
            | ("POST", "/api/models/file")
            | ("DELETE", "/api/models/file")
            | ("POST", "/api/models/assign")
    ) || (req.method() == "GET" && path.starts_with("/api/commands/"));
    if needs_csrf && !csrf_ok {
        return resp(StatusCode::FORBIDDEN, "text/plain", b"forbidden".to_vec());
    }
    next.run(req).await
}

/// Vendored SVG icons (Phosphor), served from disk under dashboard/web/icons/.
async fn icons(AxumPath(path): AxumPath<String>) -> Response {
    if path.ends_with(".svg") && !path.contains("..") {
        if let Some(root) = repo_root() {
            if let Ok(bytes) = std::fs::read(root.join("dashboard/web/icons").join(&path)) {
                return resp(StatusCode::OK, "image/svg+xml", bytes);
            }
        }
    }
    resp(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec())
}

/// Serve a web asset: prefer the on-disk file under `dashboard/web/` (so the UI
/// can be edited and refreshed without recompiling) and fall back to the copy
/// embedded at build time.
fn asset(name: &str, embedded: &'static str) -> Vec<u8> {
    if let Some(root) = repo_root() {
        if let Ok(bytes) = std::fs::read(root.join("dashboard/web").join(name)) {
            return bytes;
        }
    }
    embedded.as_bytes().to_vec()
}

/// Look up a `key` in a `a=b&c=d` query string, percent-decoding the value.
fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

/// Minimal application/x-www-form-urlencoded decode: `%XX` escapes and `+` → space.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Build a response with the `no-store` cache policy the dashboard always uses.
fn resp(status: StatusCode, ctype: &str, body: Vec<u8>) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .expect("valid response")
}

fn json_resp(v: &Value) -> Response {
    resp(
        StatusCode::OK,
        "application/json",
        serde_json::to_vec(v).unwrap_or_default(),
    )
}

/// A single newline-delimited JSON line as a complete `application/x-ndjson` body —
/// for the live-HR early replies (ring busy, or no auth key) the page consumes the
/// same way it consumes the stream.
fn ndjson_line(v: &Value) -> Response {
    resp(
        StatusCode::OK,
        "application/x-ndjson",
        format!("{v}\n").into_bytes(),
    )
}

fn asset_resp(name: &str, embedded: &'static str, ctype: &str) -> Response {
    resp(StatusCode::OK, ctype, asset(name, embedded))
}

fn busy_json() -> Value {
    json!({
        "ok": false,
        "error": "Ring is busy; wait for the current operation to finish.",
        "message": "Ring is busy; wait for the current operation to finish."
    })
}

/// The browser's requested tz (query `?tz=`) is honoured only when the server wasn't
/// pinned to a fixed offset (`--tz-offset 0`, which `local_tz_offset_hours()` returns
/// in UTC containers). Mirrors the old inline logic.
fn effective_tz(tz: f64, query: &str) -> f64 {
    if tz == 0.0 {
        query_param(query, "tz")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|h| h.is_finite() && (-24.0..=24.0).contains(h))
            .unwrap_or(tz)
    } else {
        tz
    }
}

/// Run a blocking, JSON-returning closure off the async executor (CPU/IO-heavy work:
/// genome parsing, PDF scraping, EBI fetch) and wrap the result as a JSON response.
async fn blocking_json<F>(f: F) -> Response
where
    F: FnOnce() -> Value + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(v) => json_resp(&v),
        Err(e) => json_resp(&json!({ "error": e.to_string() })),
    }
}

/// Constant-time byte equality for the ingest bearer token (the length is allowed to
/// leak; the secret's content is not).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

// ── remote ingest handlers ───────────────────────────────────────────────────────
// Enabled only when `--ingest-token-file` was set (see `router`). `guard` has already
// checked the bearer token. Each writes through the single shared `Store` behind a
// blocking task so SQLite's single writer never blocks the async runtime.

/// Run a blocking closure with the shared ingest store locked. `None` state → 404.
async fn with_ingest_store<F>(st: &AppState, f: F) -> Response
where
    F: FnOnce(&IngestStores) -> (StatusCode, Value) + Send + 'static,
{
    let Some(ingest) = st.ingest.clone() else {
        return resp(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec());
    };
    let store = ingest.store.clone();
    match tokio::task::spawn_blocking(move || {
        let guard = store.lock().expect("ingest store mutex poisoned");
        f(&guard)
    })
    .await
    {
        Ok((status, body)) => resp(
            status,
            "application/json",
            serde_json::to_vec(&body).unwrap_or_default(),
        ),
        Err(e) => json_resp(&json!({ "ok": false, "message": e.to_string() })),
    }
}

/// `GET /api/ingest/state` — the server's decoder version and per-serial watermarks.
async fn api_ingest_state(State(st): State<AppState>) -> Response {
    with_ingest_store(&st, |s| {
        let build = || -> anyhow::Result<Value> {
            let mut serials = serde_json::Map::new();
            for serial in s.store.device_serials()? {
                let mut marks = serde_json::Map::new();
                for table in [Table::Events, Table::Readings, Table::PhoneAnchors] {
                    marks.insert(table.name().into(), s.rows.watermark(&serial, table.name())?.into());
                }
                serials.insert(serial, Value::Object(marks));
            }
            Ok(json!({
                "decoder_version": s.store.decoder_version()?,
                "serials": serials,
            }))
        };
        match build() {
            Ok(v) => (StatusCode::OK, v),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "message": e.to_string() }),
            ),
        }
    })
    .await
}

/// `POST /api/ingest/events` — insert an event chunk and advance the watermark.
async fn api_ingest_events(State(st): State<AppState>, body: Bytes) -> Response {
    let chunk: EventChunk = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => return ingest_bad_request(&e.to_string()),
    };
    with_ingest_store(&st, move |s| {
        if let Some(r) = decoder_guard(&s.store, chunk.decoder_version) {
            return r;
        }
        let rows = match chunk
            .rows
            .into_iter()
            .map(EventRow::into_store)
            .collect::<anyhow::Result<Vec<_>>>()
        {
            Ok(r) => r,
            Err(e) => return ingest_error(&e.to_string()),
        };
        match s.rows.ingest_events(&chunk.serial, &rows) {
            Ok((inserted, watermark)) => ingest_ack(inserted, watermark),
            Err(e) => ingest_error(&e.to_string()),
        }
    })
    .await
}

/// `POST /api/ingest/readings` — insert a readings chunk and advance the watermark.
async fn api_ingest_readings(State(st): State<AppState>, body: Bytes) -> Response {
    let chunk: ReadingChunk = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => return ingest_bad_request(&e.to_string()),
    };
    with_ingest_store(&st, move |s| {
        if let Some(r) = decoder_guard(&s.store, chunk.decoder_version) {
            return r;
        }
        let rows: Vec<_> = chunk.rows.into_iter().map(ReadingRow::into_store).collect();
        match s.rows.ingest_readings(&chunk.serial, &rows) {
            Ok((inserted, watermark)) => ingest_ack(inserted, watermark),
            Err(e) => ingest_error(&e.to_string()),
        }
    })
    .await
}

/// `POST /api/ingest/phone-anchors` — insert phone clock anchors and advance the
/// watermark.
async fn api_ingest_phone_anchors(State(st): State<AppState>, body: Bytes) -> Response {
    let chunk: PhoneAnchorChunk = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => return ingest_bad_request(&e.to_string()),
    };
    with_ingest_store(&st, move |s| {
        if let Some(r) = decoder_guard(&s.store, chunk.decoder_version) {
            return r;
        }
        let rows: Vec<_> = chunk.rows.into_iter().map(PhoneAnchorRow::into_store).collect();
        match s.rows.ingest_phone_anchors(&chunk.serial, &rows) {
            Ok((inserted, watermark)) => ingest_ack(inserted, watermark),
            Err(e) => ingest_error(&e.to_string()),
        }
    })
    .await
}

/// `POST /api/ingest/device` — device identity, last-sync time, and feature_modes.json.
async fn api_ingest_device(State(st): State<AppState>, body: Bytes) -> Response {
    let chunk: DeviceChunk = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => return ingest_bad_request(&e.to_string()),
    };
    let db = st.db.clone();
    with_ingest_store(&st, move |s| {
        if let Err(e) = s.rows.ingest_device(
            &chunk.serial,
            chunk.hardware_id.as_deref(),
            chunk.firmware.as_deref(),
            chunk.api_version.as_deref(),
            chunk.mac.as_deref(),
            chunk.last_sync_unix,
        ) {
            return ingest_error(&e.to_string());
        }
        // feature_modes.json is a server-written sidecar next to oura.db.
        if let Some(Value::Object(map)) = chunk.feature_modes {
            oura_summary::write_feature_modes(&db, map);
        }
        ingest_ack(0, 0)
    })
    .await
}

fn decoder_guard(store: &Store, client_version: i64) -> Option<(StatusCode, Value)> {
    match store.decoder_version() {
        Ok(server_version) if server_version == client_version => None,
        Ok(server_version) => Some((
            StatusCode::CONFLICT,
            json!({
                "ok": false,
                "message": format!(
                    "decoder version mismatch: server v{server_version}, client v{client_version}"
                ),
            }),
        )),
        Err(e) => Some((
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "message": e.to_string() }),
        )),
    }
}

fn ingest_ack(inserted: u32, watermark: i64) -> (StatusCode, Value) {
    (
        StatusCode::OK,
        json!({ "ok": true, "inserted": inserted, "watermark": watermark }),
    )
}

fn ingest_error(message: &str) -> (StatusCode, Value) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "ok": false, "message": message }),
    )
}

fn ingest_bad_request(message: &str) -> Response {
    resp(
        StatusCode::BAD_REQUEST,
        "application/json",
        serde_json::to_vec(&json!({ "ok": false, "message": message })).unwrap_or_default(),
    )
}

// ── route handlers ─────────────────────────────────────────────────────────────
// Each is the body of one arm of the old `handle` match; the host/CSRF checks and
// the BLE gate that used to sit at the top of `handle` now live in `guard` and in
// the three ring handlers respectively.

async fn api_blood_report() -> Response {
    blocking_json(crate::blood::report).await
}

async fn api_blood_import_dir() -> Response {
    blocking_json(crate::blood::import_dir).await
}

async fn api_blood_import(body: String) -> Response {
    let req = serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
    let path = req["path"].as_str().unwrap_or("").to_string();
    blocking_json(move || crate::blood::import_path(&path)).await
}

async fn api_dna_files() -> Response {
    blocking_json(crate::dna::list_files).await
}

async fn api_dna_report(RawQuery(q): RawQuery) -> Response {
    // parsing a genome is CPU/IO-heavy → off the async executor; cached per
    // (genome, selected scores).
    let query = q.unwrap_or_default();
    let file = query_param(&query, "file").unwrap_or_default();
    let scores = query_param(&query, "scores").unwrap_or_default();
    blocking_json(move || crate::dna::report(&file, &scores)).await
}

async fn api_dna_fetch(body: String) -> Response {
    // downloads a PUBLIC PGS Catalog score definition from EBI (no genome data
    // leaves). CSRF-gated like the other action endpoints (see `guard`).
    let req = serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
    let id = req["pgs_id"].as_str().unwrap_or("").to_string();
    blocking_json(move || crate::dna::fetch(&id)).await
}

async fn api_dna_lookup(RawQuery(q): RawQuery) -> Response {
    let query = q.unwrap_or_default();
    let file = query_param(&query, "file").unwrap_or_default();
    let needle = query_param(&query, "q").unwrap_or_default();
    blocking_json(move || crate::dna::lookup(&file, &needle)).await
}

async fn api_summary(State(st): State<AppState>, RawQuery(q): RawQuery) -> Response {
    // building the summary shells out to torch models → off the async executor;
    // cached (and kept built by the warmer) so a load is normally a lookup. The cache
    // holds the serialized body, sent as is.
    let tz = effective_tz(st.tz, q.as_deref().unwrap_or(""));
    let db = st.db.clone();
    match tokio::task::spawn_blocking(move || cached_summary(&db, tz)).await {
        Ok(Ok(v)) => resp(StatusCode::OK, "application/json", v.to_vec()),
        Ok(Err(e)) => json_resp(&json!({ "error": e.to_string() })),
        Err(e) => json_resp(&json!({ "error": e.to_string() })),
    }
}

async fn api_hourly_hr(State(st): State<AppState>, RawQuery(q): RawQuery) -> Response {
    // HR bars per `minutes` slot (default hourly, the iOS HeartRate screen's data);
    // `days` = 0 → all of them, the day page picks out the day it shows.
    let query = q.unwrap_or_default();
    let tz = effective_tz(st.tz, &query);
    let days = query_param(&query, "days")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let minutes = query_param(&query, "minutes")
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let db = st.db.clone();
    match tokio::task::spawn_blocking(move || {
        oura_summary::hourly_hr::hr_bins(&db, tz, days, minutes)
    })
    .await
    {
        Ok(Ok(v)) => json_resp(&v),
        Ok(Err(e)) => json_resp(&json!({ "error": e.to_string() })),
        Err(e) => json_resp(&json!({ "error": e.to_string() })),
    }
}

async fn api_research_export(State(st): State<AppState>, RawQuery(q): RawQuery) -> Response {
    // ZIP of raw per-beat / per-window CSVs for [start, end) — the same
    // `research_export` the iOS app and `oura research-export` use.
    let query = q.unwrap_or_default();
    let base_tz = st.tz;
    let db = st.db.clone();
    let built = tokio::task::spawn_blocking(move || {
        use oura_summary::research_export as rx;
        let num = |k: &str| query_param(&query, k).and_then(|v| v.parse::<f64>().ok());
        let (Some(start), Some(end)) = (num("start"), num("end")) else {
            return Ok::<_, anyhow::Error>(None); // → 400
        };
        let streams: Vec<_> = query_param(&query, "streams")
            .unwrap_or_default()
            .split(',')
            .filter_map(rx::Stream::from_id)
            .collect();
        let tz = num("tz").unwrap_or(effective_tz(base_tz, &query));
        let export = rx::build(
            &db,
            &rx::Request {
                start_unix: start,
                end_unix: end,
                streams,
                tz_offset_hours: tz,
            },
        )?;
        let name = rx::bundle_name(start, tz);
        Ok(Some((rx::to_zip(&export, &name)?, name)))
    })
    .await;
    match built {
        Ok(Ok(Some((zip, name)))) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/zip")
            .header(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}.zip\""),
            )
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(zip))
            .expect("valid response"),
        Ok(Ok(None)) => resp(
            StatusCode::BAD_REQUEST,
            "text/plain",
            b"start and end (unix seconds) are required".to_vec(),
        ),
        Ok(Err(e)) => resp(StatusCode::BAD_REQUEST, "text/plain", e.to_string().into_bytes()),
        Err(e) => resp(StatusCode::BAD_REQUEST, "text/plain", e.to_string().into_bytes()),
    }
}

async fn api_research_marker(State(st): State<AppState>, body: String) -> Response {
    let label = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v["label"].as_str().map(str::to_owned))
        .unwrap_or_default();
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64 / 1000.0)
        .unwrap_or(0.0);
    match oura_summary::research_export::add_marker(&st.db, now, &label) {
        Ok(()) => json_resp(&json!({ "ok": true, "unix": now })),
        Err(e) => json_resp(&json!({ "error": e.to_string() })),
    }
}

async fn api_get_profile(State(st): State<AppState>) -> Response {
    json_resp(&read_profile(&st.db).to_json())
}

async fn api_post_profile(State(st): State<AppState>, body: String) -> Response {
    match serde_json::from_str::<Value>(body.trim_end_matches('\0')) {
        Ok(v) => match write_profile(&st.db, &v) {
            Ok(d) => json_resp(&d.to_json()),
            Err(e) => json_resp(&json!({ "error": e.to_string() })),
        },
        Err(e) => json_resp(&json!({ "error": e.to_string() })),
    }
}

async fn api_bedtime(State(st): State<AppState>, body: String) -> Response {
    let req = serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
    let raw_start_ds = req["raw_start_ds"].as_i64();
    let captured_unix = req["captured_unix"].as_i64();
    let reset = req["reset"].as_bool().unwrap_or(false);
    let (start_ds, end_ds) = if reset {
        (None, None)
    } else {
        match (req["start_ds"].as_i64(), req["end_ds"].as_i64()) {
            (Some(s), Some(e)) => (Some(s), Some(e)),
            _ => {
                return json_resp(&json!({ "ok": false, "error": "start_ds and end_ds are required" }))
            }
        }
    };
    let Some(raw_start_ds) = raw_start_ds else {
        return json_resp(&json!({ "ok": false, "error": "raw_start_ds is required" }));
    };
    match write_bedtime_override(&st.db, raw_start_ds, captured_unix, start_ds, end_ds) {
        Ok(v) => json_resp(&v),
        Err(e) => json_resp(&json!({ "ok": false, "error": e.to_string() })),
    }
}

async fn api_get_ring_key(State(st): State<AppState>) -> Response {
    match read_ring_key(st.key_file.as_deref()) {
        Ok(key) => json_resp(&json!({ "ok": true, "key": key })),
        Err(e) => json_resp(&json!({ "ok": false, "message": e.to_string() })),
    }
}

async fn api_post_ring_key(State(st): State<AppState>, body: String) -> Response {
    let req = serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
    match write_ring_key(st.key_file.as_deref(), req["key"].as_str().unwrap_or("")) {
        Ok(_) => json_resp(&json!({ "ok": true })),
        Err(e) => json_resp(&json!({ "ok": false, "message": e.to_string() })),
    }
}

async fn api_sync(State(st): State<AppState>) -> Response {
    let _guard = match BLE_GATE.try_lock() {
        Ok(g) => g,
        Err(_) => return json_resp(&busy_json()),
    };
    let (db, name, key_file) = (st.db.clone(), st.name.clone(), st.key_file.clone());
    let sync = move || {
        let stall = crate::sync_runner::SYNC_STALL_TIMEOUT;
        crate::sync_runner::run_sync(&db, &name, key_file.as_deref(), stall)
    };
    match tokio::task::spawn_blocking(sync).await {
        Ok(Ok(msg)) => json_resp(&json!({ "ok": true, "message": msg })),
        Ok(Err(e)) => json_resp(&json!({ "ok": false, "message": e.to_string() })),
        Err(e) => json_resp(&json!({ "ok": false, "message": e.to_string() })),
    }
}

// ── what this server offers (the page adapts to it) ───────────────────────────

/// Mode, optional pages and, in remote mode, whether the Mac agent is polling. The
/// page hides what this server can't do (live heart rate and ring-key tools in
/// remote mode; disabled pages) and labels the Sync button accordingly.
async fn api_config(State(st): State<AppState>) -> Response {
    let remote = st.remote.as_ref();
    json_resp(&json!({
        "mode": if remote.is_some() { "remote" } else { "local" },
        "pages": { "blood": st.pages.blood, "dna": st.pages.dna },
        "live_hr": remote.is_none(),
        "ring_key": remote.is_none(),
        "agent": remote.map(|q| q.agent_status()),
        // which build is serving: the footer shows it (build.rs: OURA_BUILD_COMMIT)
        "build": {
            "version": env!("CARGO_PKG_VERSION"),
            "commit": option_env!("OURA_BUILD_COMMIT"),
        },
    }))
}

/// The newest ring battery reading, for the page's low-battery banner and browser
/// notification (polled; far cheaper than rebuilding the summary). The threshold and
/// the once-per-discharge rule live in the page, per browser — see battery.rs.
async fn api_battery(State(st): State<AppState>) -> Response {
    let db = st.db.clone();
    match tokio::task::spawn_blocking(move || crate::battery::latest(&db)).await {
        Ok(Ok(reading)) => json_resp(&json!({
            "reading": reading,
            "default_alert_pct": crate::battery::DEFAULT_ALERT_PCT,
            "rearm_margin_pct": crate::battery::REARM_MARGIN_PCT,
        })),
        Ok(Err(e)) => json_resp(&json!({ "reading": null, "error": format!("{e:#}") })),
        Err(e) => json_resp(&json!({ "reading": null, "error": e.to_string() })),
    }
}

// ── remote mode: commands for the Mac agent — see commands.rs ─────────────────

fn enqueue_resp(st: &AppState, kind: Kind) -> Response {
    let Some(q) = st.remote.as_ref() else {
        return resp(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec());
    };
    match q.enqueue(kind) {
        Ok(id) => json_resp(&json!({ "ok": true, "queued": true, "id": id })),
        Err(EnqueueError::AgentOffline(seen)) => {
            let when = match seen {
                Some(s) if s < 120 => format!(" (last seen {s} s ago)"),
                Some(s) if s < 2 * 3600 => format!(" (last seen {} min ago)", s / 60),
                Some(s) => format!(" (last seen {} h ago)", s / 3600),
                None => " (it hasn't connected since the server started)".into(),
            };
            json_resp(&json!({
                "ok": false,
                "agent_offline": true,
                "message": format!("Your Mac agent is offline{when}. Wake the Mac, or check `oura agent` is running."),
            }))
        }
        Err(EnqueueError::TooMany) => json_resp(&json!({
            "ok": false,
            "message": "Too many commands are waiting for your Mac agent; try again shortly.",
        })),
    }
}

async fn api_sync_remote(State(st): State<AppState>) -> Response {
    enqueue_resp(&st, Kind::Sync)
}

async fn api_feature_remote(State(st): State<AppState>, body: String) -> Response {
    let req = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
    let feature = req["feature"].as_str().unwrap_or("").to_string();
    let mode = req["mode"].as_str().unwrap_or("").to_string();
    if let Err(e) = crate::sync_runner::check_feature(&feature, &mode) {
        return json_resp(&json!({ "ok": false, "message": e.to_string() }));
    }
    enqueue_resp(&st, Kind::Feature { feature, mode })
}

/// The browser polls this after queueing a command.
async fn api_command_status(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match st.remote.as_ref().and_then(|q| q.status(&id)) {
        Some(v) => json_resp(&v),
        None => resp(
            StatusCode::NOT_FOUND,
            "application/json",
            br#"{"state":"unknown","ok":false,"message":"That command expired."}"#.to_vec(),
        ),
    }
}

/// The agent's long-poll: `GET /api/agent/commands?wait=25` → 200 with a command,
/// or 204 when none arrived in time. Bearer-authenticated by `guard`.
async fn api_agent_next(State(st): State<AppState>, RawQuery(q): RawQuery) -> Response {
    let Some(queue) = st.remote.as_ref() else {
        return resp(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec());
    };
    let wait = query_param(&q.unwrap_or_default(), "wait")
        .and_then(|w| w.parse::<u64>().ok())
        .map_or(crate::commands::MAX_WAIT, std::time::Duration::from_secs);
    match queue.next(wait).await {
        Some((id, cmd)) => {
            tracing::info!(%id, command = %cmd, "agent picked up a command");
            json_resp(&cmd)
        }
        None => resp(StatusCode::NO_CONTENT, "text/plain", Vec::new()),
    }
}

/// The agent reports a command's outcome: `{ok, message}`.
async fn api_agent_result(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body: String,
) -> Response {
    let Some(queue) = st.remote.as_ref() else {
        return resp(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec());
    };
    let req = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
    let ok = req["ok"].as_bool().unwrap_or(false);
    let message = req["message"].as_str().unwrap_or("").chars().take(500).collect();
    match queue.complete(&id, ok, message) {
        Some(kind) => {
            tracing::info!(%id, ok, "agent finished a command");
            // The agent recorded the new mode in the Mac's feature_modes.json; mirror
            // it here so this server's page shows it before the next sync's events.
            if let (true, Kind::Feature { feature, mode }) = (ok, kind) {
                write_feature_mode(&st.db, &feature, if mode == "off" { 0 } else { 1 });
            }
            json_resp(&json!({ "ok": true }))
        }
        None => resp(StatusCode::NOT_FOUND, "text/plain", b"unknown command".to_vec()),
    }
}

// ── model management (Models panel) — see models.rs ───────────────────────────

fn model_error(e: crate::models::ModelError) -> Response {
    let crate::models::ModelError(status, message) = e;
    resp(
        status,
        "application/json",
        serde_json::to_vec(&json!({ "ok": false, "error": message })).unwrap_or_default(),
    )
}

/// The models directory, or the reason uploads/edits aren't possible right now.
fn models_dir_for_write(st: &AppState) -> Result<PathBuf, crate::models::ModelError> {
    use crate::models::ModelError;
    if !st.model_uploads {
        return Err(ModelError(
            StatusCode::FORBIDDEN,
            "Model uploads are off. Start the dashboard with --allow-model-upload \
             (or OURA_ALLOW_MODEL_UPLOAD=1) and make the models directory writable."
                .into(),
        ));
    }
    crate::models::models_dir(repo_root().as_deref()).ok_or_else(|| {
        ModelError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "no models directory: set OURA_MODELS_DIR".into(),
        )
    })
}

/// Slots (with their default and active files) and the files in the models dir, from
/// `tools/model_slots.py`, plus whether this server accepts uploads.
async fn api_models(State(st): State<AppState>) -> Response {
    let listing = tokio::task::spawn_blocking(|| {
        let root = repo_root()?;
        let py = python_bin(&root);
        run_py_json(&root, &py, "tools/model_slots.py", &[])
    })
    .await
    .ok()
    .flatten();
    let mut v = listing.unwrap_or_else(|| {
        json!({
            "error": "couldn't list models (is Python available?)",
            "models_dir": crate::models::models_dir(repo_root().as_deref()),
            "slots": [],
            "files": [],
        })
    });
    v["uploads_enabled"] = json!(st.model_uploads);
    v["max_upload_bytes"] = json!(crate::models::MAX_UPLOAD_BYTES);
    json_resp(&v)
}

/// `POST /api/models/file?name=X[&replace=1]`, body = the raw file.
async fn api_models_upload(
    State(st): State<AppState>,
    RawQuery(q): RawQuery,
    req: Request,
) -> Response {
    let dir = match models_dir_for_write(&st) {
        Ok(d) => d,
        Err(e) => return model_error(e),
    };
    let q = q.unwrap_or_default();
    let name = query_param(&q, "name").unwrap_or_default();
    let replace = query_param(&q, "replace").is_some_and(|v| v == "1");
    let body = req.into_body();
    match crate::models::save_upload(&dir, &name, replace, body, crate::models::MAX_UPLOAD_BYTES)
        .await
    {
        Ok((size, sha256)) => {
            tracing::info!(%name, size, %sha256, "model uploaded");
            json_resp(&json!({ "ok": true, "name": name, "size": size, "sha256": sha256 }))
        }
        Err(e) => model_error(e),
    }
}

/// `DELETE /api/models/file?name=X`.
async fn api_models_delete(State(st): State<AppState>, RawQuery(q): RawQuery) -> Response {
    let dir = match models_dir_for_write(&st) {
        Ok(d) => d,
        Err(e) => return model_error(e),
    };
    let name = query_param(&q.unwrap_or_default(), "name").unwrap_or_default();
    match crate::models::delete(&dir, &name) {
        Ok(()) => {
            tracing::info!(%name, "model deleted");
            json_resp(&json!({ "ok": true }))
        }
        Err(e) => model_error(e),
    }
}

/// `POST /api/models/assign` `{"slot": "cva", "file": "mine.pt" | null}`.
async fn api_models_assign(State(st): State<AppState>, body: String) -> Response {
    let dir = match models_dir_for_write(&st) {
        Ok(d) => d,
        Err(e) => return model_error(e),
    };
    let req = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
    let slot = req["slot"].as_str().unwrap_or("");
    match crate::models::assign(&dir, slot, req["file"].as_str()) {
        Ok(()) => {
            tracing::info!(%slot, file = ?req["file"].as_str(), "model slot assigned");
            json_resp(&json!({ "ok": true }))
        }
        Err(e) => model_error(e),
    }
}

async fn api_feature(State(st): State<AppState>, body: String) -> Response {
    let _guard = match BLE_GATE.try_lock() {
        Ok(g) => g,
        Err(_) => return json_resp(&busy_json()),
    };
    let req = serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
    let feature = req["feature"].as_str().unwrap_or("").to_string();
    let mode = req["mode"].as_str().unwrap_or("").to_string();
    let (db, name, key_file) = (st.db.clone(), st.name.clone(), st.key_file.clone());
    match tokio::task::spawn_blocking(move || {
        crate::sync_runner::run_feature(&db, &name, key_file.as_deref(), &feature, &mode)
    })
    .await
    {
        Ok(Ok(msg)) => json_resp(&json!({ "ok": true, "message": msg })),
        Ok(Err(e)) => json_resp(&json!({ "ok": false, "message": e.to_string() })),
        Err(e) => json_resp(&json!({ "ok": false, "message": e.to_string() })),
    }
}

/// How long one dashboard live heart-rate session streams (the page can stop it early).
const LIVE_HR_SECONDS: u64 = 60;

/// Stream live heart rate as newline-delimited JSON. A spawned task owns the
/// `oura live-hr` child (BLE stays in the CLI, as for sync) and feeds ndjson lines
/// into the response body through a channel. Lines: `{"status":"live"}` once
/// connected, `{"bpm":..,"ibi_ms":..}` per beat, then `{"done":true}` or
/// `{"error":".."}`. When the browser disconnects, hyper drops the body, the channel
/// receiver drops, the next `send_line` fails, and the child is killed
/// (`kill_on_drop`) — the ring leaves live mode on its own within ~20 s. The BLE gate
/// is held for the whole session by moving the guard into the task.
async fn api_live_hr(State(st): State<AppState>) -> Response {
    let guard = match BLE_GATE.try_lock() {
        Ok(g) => g,
        Err(_) => return ndjson_line(&busy_json()),
    };
    let Some(key_file) = st.key_file.clone() else {
        return ndjson_line(&json!({
            "error": "live heart rate needs the ring's auth key: start the dashboard with --key-file"
        }));
    };
    let (db, name) = (st.db.clone(), st.name.clone());
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        let _guard = guard; // held until the session ends
        let _ = live_hr_stream(&tx, &db, &name, &key_file).await;
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
        .expect("valid response")
}

async fn live_hr_stream(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    db: &Path,
    name: &str,
    key_file: &Path,
) -> Result<()> {
    let exe = std::env::current_exe().context("locating oura binary")?;
    let mut child = tokio::process::Command::new(&exe)
        .arg("--db")
        .arg(db)
        .arg("--name")
        .arg(name)
        .arg("--scan-timeout")
        .arg("120") // a worn ring advertises only in sparse bursts
        .arg("--key-file")
        .arg(key_file)
        .arg("live-hr")
        .arg("--seconds")
        .arg(LIVE_HR_SECONDS.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("running `oura live-hr`")?;
    let stderr = child.stderr.take().context("child stderr")?;
    let stderr_task = tokio::spawn(read_stderr_tail(stderr));
    let mut lines = tokio::io::BufReader::new(child.stdout.take().context("child stdout")?).lines();
    let session = tokio::time::timeout(std::time::Duration::from_secs(210), async {
        while let Some(line) = lines.next_line().await? {
            let msg = if line.starts_with("Streaming live heart rate") {
                json!({ "status": "live" })
            } else if let Some((bpm, ibi_ms)) = parse_beat_line(&line) {
                json!({ "bpm": bpm, "ibi_ms": ibi_ms })
            } else {
                continue;
            };
            // a send error means the browser hung up → stop; kill_on_drop reaps the child
            send_line(tx, &msg).await?;
        }
        Ok::<_, anyhow::Error>(child.wait().await?.success())
    })
    .await;
    let ok = match session {
        Ok(Ok(ok)) => ok,
        _ => {
            // Retain the BLE gate until the process is killed and reaped.
            let _ = child.kill().await;
            let _ = child.wait().await;
            stderr_task.abort();
            let _ = send_line(tx, &json!({"error": "Live heart rate stopped or timed out."})).await;
            return Ok(());
        }
    };
    let stderr = stderr_task.await.unwrap_or_default();
    let last = if ok {
        json!({ "done": true })
    } else {
        let msg = stderr
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("live heart rate failed");
        json!({ "error": msg.trim() })
    };
    let _ = send_line(tx, &last).await;
    Ok(())
}

async fn read_stderr_tail(mut reader: impl tokio::io::AsyncRead + Unpin) -> String {
    let mut tail = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > 8192 {
            tail.drain(..tail.len() - 8192);
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

/// Push one ndjson line into the response body's channel. An `Err` means the
/// receiver (the HTTP body) was dropped — i.e. the browser disconnected.
async fn send_line(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    v: &Value,
) -> Result<()> {
    tx.send(Ok(Bytes::from(format!("{v}\n"))))
        .await
        .map_err(|_| anyhow!("live client disconnected"))
}

/// Parse one `oura live-hr` beat line, e.g. `  81 bpm (IBI 733 ms)`.
fn parse_beat_line(line: &str) -> Option<(u16, u16)> {
    let (bpm, ibi) = line.trim().strip_suffix(" ms)")?.split_once(" bpm (IBI ")?;
    Some((bpm.parse().ok()?, ibi.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn fallback_fills_only_null_nights_and_keeps_python_stages() {
        // Python staged nights 0 and 2 but emitted null for night 1 (NSSA could not
        // stage it, or no torch). The fallback must fill exactly night 1 from signals
        // and leave the Python results untouched.
        let python = json!([{"source": "nssa", "stages": [1, 2]}, null, {"source": "nssa"}]);
        let signals = json!([{"source": "signals"}, {"source": "signals", "stages": [2, 3]}, {"source": "signals"}]);
        let out = merge_sleep_fallback(Some(python), Some(signals)).unwrap();
        assert_eq!(
            out,
            json!([
                {"source": "nssa", "stages": [1, 2]},
                {"source": "signals", "stages": [2, 3]},
                {"source": "nssa"},
            ])
        );
    }

    #[test]
    fn fallback_takes_whole_signal_array_when_python_absent_or_empty() {
        let signals = json!([{"source": "signals"}]);
        // Python crashed (no torch) → None.
        assert_eq!(
            merge_sleep_fallback(None, Some(signals.clone())),
            Some(signals.clone())
        );
        // Python returned an empty batch.
        assert_eq!(
            merge_sleep_fallback(Some(json!([])), Some(signals.clone())),
            Some(signals)
        );
    }

    #[test]
    fn fallback_length_follows_signals_one_per_range() {
        // Signals are authoritative on night count/order (one per range). A Python
        // batch shorter than signals must not drop the uncovered nights, and a Python
        // batch longer must not append orphans that map to no range.
        let signals = json!([{"n": 0}, {"n": 1}]);
        // Python shorter (only night 0 staged): night 1 comes from signals.
        assert_eq!(
            merge_sleep_fallback(Some(json!([{"py": 0}])), Some(signals.clone())),
            Some(json!([{"py": 0}, {"n": 1}]))
        );
        // Python longer: the orphan third entry is dropped.
        assert_eq!(
            merge_sleep_fallback(
                Some(json!([null, {"py": 1}, {"orphan": true}])),
                Some(signals)
            ),
            Some(json!([{"n": 0}, {"py": 1}]))
        );
    }

    #[test]
    fn fallback_is_a_noop_when_signals_unavailable() {
        // No events to stage from: keep whatever Python returned rather than blanking.
        let python = json!([null]);
        assert_eq!(
            merge_sleep_fallback(Some(python.clone()), None),
            Some(python)
        );
    }

    #[test]
    fn needs_fallback_fires_on_null_missing_or_wrong_length_only() {
        // The gate that was the bug: a fully-staged batch of the right length needs
        // nothing; a null night, a missing batch, or a per-range count mismatch do.
        assert!(!sleep_batch_needs_fallback(Some(&json!([{"s": 1}, {"s": 2}])), 2));
        assert!(sleep_batch_needs_fallback(Some(&json!([{"s": 1}, null])), 2));
        assert!(sleep_batch_needs_fallback(None, 2));
        assert!(sleep_batch_needs_fallback(Some(&json!([{"s": 1}])), 2)); // too short
        assert!(sleep_batch_needs_fallback(Some(&json!([])), 1)); // empty vs one range
        assert!(!sleep_batch_needs_fallback(Some(&json!([])), 0)); // no ranges, no work
    }


    #[tokio::test]
    async fn live_stderr_is_drained_without_unbounded_retention() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let task = tokio::spawn(async move {
            writer.write_all(&vec![b'x'; 200000]).await.unwrap();
            writer.write_all(b"\nlast error\n").await.unwrap();
        });
        let tail = tokio::time::timeout(std::time::Duration::from_secs(2), read_stderr_tail(reader)).await.unwrap();
        task.await.unwrap();
        assert_eq!(tail.len(), 8192);
        assert!(tail.ends_with("last error\n"));
    }

    #[test]
    fn stalled_runner_is_killed_and_reaped() {
        let mut command = Command::new("python3");
        command.args(["-c", "import time; time.sleep(30)"]);
        assert!(model_output(command, None, std::time::Duration::from_millis(60)).is_none());
    }
    #[test]
    fn large_runner_output_does_not_deadlock_and_input_reaches_eof() {
        let mut command = Command::new("python3");
        command.args([
            "-c",
            "import json,sys; print(json.dumps({'input':sys.stdin.read(),'data':'x'*200000}))",
        ]);
        let value =
            model_output(command, Some(b"window"), std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(value["input"], "window");
        assert_eq!(value["data"].as_str().unwrap().len(), 200000);
    }
    #[test]
    fn parses_live_hr_beat_lines() {
        assert_eq!(parse_beat_line("  81 bpm (IBI 733 ms)"), Some((81, 733)));
        assert_eq!(
            parse_beat_line("No beats captured. Make sure the ring is worn."),
            None
        );
    }
}
