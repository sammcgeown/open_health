//! The dashboard summary cache: `build_summary` runs the whole history through the
//! Rust aggregations and four Python model runners (seconds of CPU on every core), so
//! its result is kept — in memory and in `summary_cache.json` next to the DB, so a
//! restart doesn't pay for it again — and reused until an input changes.
//!
//! What is kept is the serialized response body, not the `Value`: a load sends it as
//! is, and the disk copy is byte-identical to what was built (re-parsing the JSON
//! would shift some floats by an ulp).
//!
//! [`Token`] is everything the summary depends on. Every part is cheap to read (file
//! stats and three tiny SQLite queries), so the request path checks it on each load and
//! the [warmer](crate::dashboard) polls it to rebuild in the background once new data
//! has landed, before anyone opens the page.
//!
//! One build runs at a time ([`get_or_build`] holds a lock across it): a page load that
//! arrives mid-build waits for that build and gets its result, rather than starting a
//! second one on top.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bump when the on-disk layout changes.
const FILE_VERSION: u32 = 1;

/// A built summary: its JSON, ready to send.
pub type Summary = Arc<Vec<u8>>;

/// The inputs a summary was built from. Equal tokens → the same summary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Token {
    /// mtimes (ns since the epoch): oura.db, profile.json, feature_modes.json,
    /// bedtime_overrides.json, and the models directory (an upload, delete or slot
    /// change renames a file into it).
    files: [Option<u128>; 5],
    /// The store's decoder version: a historical re-decode rewrites decoded_json.
    decoder: i64,
    /// SQLite's insert high-water mark per table (`sqlite_sequence`) and the latest
    /// device / sync stamps. Read through SQLite, so rows still sitting in the WAL —
    /// which leave oura.db's mtime alone until a checkpoint — count as a change.
    data: Vec<(String, i64)>,
    /// The code that computes it: this binary (mtime, size) and the newest Python
    /// runner source, so an upgrade or an edited runner never serves an old answer
    /// from disk.
    code: (Option<(u128, u64)>, Option<u128>),
}

impl Token {
    /// Read every input's current state.
    pub fn read(db: &Path, repo: Option<&Path>, models_dir: Option<&Path>, decoder: i64) -> Self {
        Token {
            files: [
                mtime(db),
                mtime(&oura_summary::profile_path(db)),
                mtime(&oura_summary::feature_modes_path(db)),
                mtime(&oura_summary::bedtime_overrides_path(db)),
                models_dir.and_then(mtime),
            ],
            decoder,
            data: data_marks(db),
            code: (exe_stamp(), repo.and_then(|r| newest_py(&r.join("tools")))),
        }
    }
}

fn nanos(t: SystemTime) -> Option<u128> {
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_nanos())
}

fn mtime(p: &Path) -> Option<u128> {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(nanos)
}

fn exe_stamp() -> Option<(u128, u64)> {
    let meta = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
    Some((nanos(meta.modified().ok()?)?, meta.len()))
}

/// The newest mtime among `dir/*.py` (the runners and the modules they import).
fn newest_py(dir: &Path) -> Option<u128> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "py"))
        .filter_map(|e| e.metadata().ok()?.modified().ok().and_then(nanos))
        .max()
}

fn data_marks(db: &Path) -> Vec<(String, i64)> {
    use rusqlite::{Connection, OpenFlags};
    let Ok(conn) = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let mut marks: Vec<(String, i64)> = conn
        .prepare("SELECT name, seq FROM sqlite_sequence ORDER BY name")
        .and_then(|mut st| {
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap_or_default();
    for (name, sql) in [
        (
            "device.updated_unix",
            "SELECT MAX(updated_unix) FROM device",
        ),
        (
            "sync_state.last_sync_unix",
            "SELECT MAX(last_sync_unix) FROM sync_state",
        ),
    ] {
        if let Ok(Some(v)) = conn.query_row(sql, [], |r| r.get::<_, Option<i64>>(0)) {
            marks.push((name.into(), v));
        }
    }
    marks
}

/// Where the disk copy lives: next to the DB, like the runners' caches.
pub fn file_path(db: &Path) -> PathBuf {
    db.parent()
        .map(|d| d.join("summary_cache.json"))
        .unwrap_or_else(|| PathBuf::from("summary_cache.json"))
}

/// The disk copy: this header as one JSON line, then the summary's bytes verbatim
/// (compact JSON has no raw newline, so the first one ends the header).
#[derive(Serialize, Deserialize)]
struct Header {
    version: u32,
    tz: f64,
    token: Token,
}

struct OnDisk {
    header: Header,
    summary: Vec<u8>,
}

struct Entry {
    db: PathBuf,
    tz: f64,
    token: Token,
    value: Summary,
}

static MEMORY: Mutex<Option<Entry>> = Mutex::new(None);
static BUILD: Mutex<()> = Mutex::new(());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // a panicked build leaves nothing half-written behind the lock
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn memory_hit(db: &Path, tz: f64, token: &Token) -> Option<Summary> {
    lock(&MEMORY)
        .as_ref()
        .filter(|e| e.db == db && e.tz == tz && &e.token == token)
        .map(|e| e.value.clone())
}

fn remember(db: &Path, tz: f64, token: Token, value: Summary) {
    *lock(&MEMORY) = Some(Entry {
        db: db.to_path_buf(),
        tz,
        token,
        value,
    });
}

fn read_disk(db: &Path) -> Option<OnDisk> {
    let mut bytes = std::fs::read(file_path(db)).ok()?;
    let end = bytes.iter().position(|&b| b == b'\n')?;
    let header: Header = serde_json::from_slice(&bytes[..end]).ok()?;
    if header.version != FILE_VERSION {
        return None;
    }
    let summary = bytes.split_off(end + 1);
    Some(OnDisk { header, summary })
}

/// Just the header: what [`last_tz`] needs, without reading the summary.
fn read_disk_header(db: &Path) -> Option<Header> {
    use std::io::BufRead;
    let mut line = Vec::new();
    std::io::BufReader::new(std::fs::File::open(file_path(db)).ok()?)
        .read_until(b'\n', &mut line)
        .ok()?;
    let header: Header = serde_json::from_slice(line.strip_suffix(b"\n")?).ok()?;
    (header.version == FILE_VERSION).then_some(header)
}

fn write_disk(db: &Path, tz: f64, token: &Token, value: &[u8]) {
    use std::io::Write;
    let path = file_path(db);
    let tmp = path.with_file_name(format!(".summary_cache.json.{}.tmp", std::process::id()));
    let header = Header {
        version: FILE_VERSION,
        tz,
        token: token.clone(),
    };
    let written = std::fs::File::create(&tmp).and_then(|f| {
        let mut w = std::io::BufWriter::new(f);
        serde_json::to_writer(&mut w, &header)?;
        w.write_all(b"\n")?;
        w.write_all(value)?;
        w.flush()
    });
    // atomic replace: a reader never sees half a file; a read-only data dir just
    // means no disk copy
    if written.and_then(|_| std::fs::rename(&tmp, &path)).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Whether the summary for `tz` built from `token` is ready to serve.
pub fn is_fresh(db: &Path, tz: f64, token: &Token) -> bool {
    memory_hit(db, tz, token).is_some()
}

/// The offset the page last asked for (browsers send theirs), so a background
/// rebuild prepares the summary the next load will request.
pub fn last_tz(db: &Path) -> Option<f64> {
    if let Some(e) = lock(&MEMORY).as_ref().filter(|e| e.db == db) {
        return Some(e.tz);
    }
    read_disk_header(db).map(|h| h.tz)
}

/// The summary for `tz`, from memory or disk when `token` still matches, else built
/// (once, under the build lock) with `build`. A result is kept only if the inputs
/// didn't change while it was being built: one that predates a sync landing mid-build
/// is returned to its caller but not cached, so the next load rebuilds.
pub fn get_or_build(
    db: &Path,
    tz: f64,
    token: impl Fn() -> Token,
    build: impl FnOnce() -> Result<Value>,
) -> Result<Summary> {
    if let Some(v) = memory_hit(db, tz, &token()) {
        return Ok(v);
    }
    let _one_build = lock(&BUILD);
    // re-read: whoever held the lock may just have built exactly this
    let before = token();
    if let Some(v) = memory_hit(db, tz, &before) {
        return Ok(v);
    }
    if let Some(disk) = read_disk(db).filter(|d| d.header.tz == tz && d.header.token == before) {
        let value = Arc::new(disk.summary);
        remember(db, tz, before, value.clone());
        return Ok(value);
    }
    let value = Arc::new(serde_json::to_vec(&build()?)?);
    if token() == before {
        write_disk(db, tz, &before, &value);
        remember(db, tz, before, value.clone());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn token(n: i64) -> Token {
        Token {
            files: [None; 5],
            decoder: 1,
            data: vec![("events".into(), n)],
            code: (None, None),
        }
    }

    fn v(s: Summary) -> Option<i64> {
        serde_json::from_slice::<Value>(&s).unwrap()["v"].as_i64()
    }

    // MEMORY/BUILD are process-wide: one test drives every case in sequence.
    #[test]
    fn reuses_until_the_token_changes_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("summary_cache_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("oura.db");
        let builds = Cell::new(0);
        let build = |v: f64| {
            builds.set(builds.get() + 1);
            Ok(serde_json::json!({ "v": v as i64, "f": v + 0.1 + 1796980490.2505097 }))
        };

        let built = get_or_build(&db, 0.0, || token(1), || build(1.0)).unwrap();
        assert_eq!(v(built.clone()), Some(1));
        assert!(is_fresh(&db, 0.0, &token(1)));
        get_or_build(&db, 0.0, || token(1), || build(99.0)).unwrap();
        assert_eq!(builds.get(), 1, "same token: served from memory");
        assert_eq!(last_tz(&db), Some(0.0));

        // a "restart": memory gone, the disk copy still matches — byte for byte
        *lock(&MEMORY) = None;
        assert_eq!(last_tz(&db), Some(0.0));
        let from_disk = get_or_build(&db, 0.0, || token(1), || build(99.0)).unwrap();
        assert_eq!(builds.get(), 1, "served from disk");
        assert_eq!(from_disk, built);

        // new data → rebuilt; another tz → rebuilt
        assert!(!is_fresh(&db, 0.0, &token(2)));
        assert_eq!(
            v(get_or_build(&db, 0.0, || token(2), || build(2.0)).unwrap()),
            Some(2)
        );
        assert_eq!(
            v(get_or_build(&db, 1.0, || token(2), || build(3.0)).unwrap()),
            Some(3)
        );
        assert_eq!(builds.get(), 3);

        // inputs changed mid-build: returned but not kept
        let n = Cell::new(4);
        let moving = || {
            let t = token(n.get());
            n.set(n.get() + 1);
            t
        };
        assert_eq!(
            v(get_or_build(&db, 1.0, moving, || build(4.0)).unwrap()),
            Some(4)
        );
        assert!(!is_fresh(&db, 1.0, &token(5)));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
