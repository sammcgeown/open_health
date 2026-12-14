//! Remote-ingest storage: the rows `oura push` reads from a Mac store and the server
//! writes into its own copy. Kept here, on its own SQLite connection to the same file,
//! rather than as methods on `oura_store::Store`, so this repo can use open_oura as
//! pinned instead of carrying a patched copy of it.
//!
//! Three streams travel, each with a per-`(serial, stream)` high-water mark of the
//! highest *source* row id the server has accepted, so `oura push` resumes with
//! `id > watermark`:
//!
//! - `events`: ring events, copied verbatim (same `body`, `decoded_json`,
//!   `captured_unix`). `INSERT OR IGNORE` on the table's unique key dedups a resend.
//! - `readings`: no unique key, so the watermark alone dedups.
//! - `phone_anchors`: the phone/host clock points taken at the end of each sync. They
//!   live outside `events` but are what `RingClock` dates most nights by, so a server
//!   without them would place sleep at the wrong time.
//!
//! Rows the server creates on its own (research markers, profile.json) are never
//! touched. See docs/kubernetes-deployment.md.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

/// Created by the server on first use. A Mac store never needs it.
const WATERMARK_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ingest_watermark (
    serial        TEXT NOT NULL,
    stream        TEXT NOT NULL,
    source_id_max INTEGER NOT NULL,
    PRIMARY KEY (serial, stream)
);";

/// One `events` row in transit. `source_id` is the source store's `events.id`, used
/// only to drive the watermark.
#[derive(Debug, Clone)]
pub struct IngestEvent {
    pub source_id: i64,
    pub tag: i64,
    pub name: String,
    pub ring_timestamp: i64,
    pub body: Vec<u8>,
    pub decoded_json: Option<String>,
    pub captured_unix: i64,
}

/// One `readings` row in transit (see [`IngestEvent`]).
#[derive(Debug, Clone)]
pub struct IngestReading {
    pub source_id: i64,
    pub kind: String,
    pub value: f64,
    pub unit: Option<String>,
    pub captured_unix: i64,
}

/// One `phone_anchors` row in transit (see [`IngestEvent`]).
#[derive(Debug, Clone)]
pub struct IngestPhoneAnchor {
    pub source_id: i64,
    pub ring_timestamp: i64,
    pub unix_time: i64,
    pub captured_unix: i64,
}

pub struct IngestDb {
    conn: Connection,
}

impl IngestDb {
    /// Server side. Open `path` for writing. The `oura_store::Store` opened on the same
    /// file must come first: it creates and migrates the ring-data tables.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening {} for ingest", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(WATERMARK_SCHEMA)?;
        Ok(Self { conn })
    }

    /// Source side (`oura push`). Never writes.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening {} read-only", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(Self { conn })
    }

    /// The highest source row id accepted for `(serial, stream)`, 0 if none yet.
    pub fn watermark(&self, serial: &str, stream: &str) -> Result<i64> {
        let v: Option<i64> = self
            .conn
            .query_row(
                "SELECT source_id_max FROM ingest_watermark WHERE serial = ?1 AND stream = ?2",
                params![serial, stream],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.unwrap_or(0))
    }

    fn has_table(&self, table: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Highest local row id of `table` for a serial (0 if none), so a pusher notices a
    /// rebuilt local DB (local max below the server watermark) and restarts from 0.
    pub fn max_id(&self, table: Table, serial: &str) -> Result<i64> {
        if !self.has_table(table.name())? {
            return Ok(0);
        }
        let sql = format!(
            "SELECT COALESCE(MAX(id), 0) FROM {} WHERE serial = ?1",
            table.name()
        );
        Ok(self.conn.query_row(&sql, params![serial], |r| r.get(0))?)
    }

    /// Up to `limit` `events` rows with `id > after_id`, in id order.
    pub fn events_since(&self, serial: &str, after_id: i64, limit: usize) -> Result<Vec<IngestEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, tag, name, ring_timestamp, body, decoded_json, captured_unix
             FROM events WHERE serial = ?1 AND id > ?2 ORDER BY id ASC LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![serial, after_id, limit as i64], |r| {
                Ok(IngestEvent {
                    source_id: r.get(0)?,
                    tag: r.get(1)?,
                    name: r.get(2)?,
                    ring_timestamp: r.get(3)?,
                    body: r.get(4)?,
                    decoded_json: r.get(5)?,
                    captured_unix: r.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Up to `limit` `readings` rows with `id > after_id`, in id order.
    pub fn readings_since(
        &self,
        serial: &str,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<IngestReading>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, value, unit, captured_unix
             FROM readings WHERE serial = ?1 AND id > ?2 ORDER BY id ASC LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![serial, after_id, limit as i64], |r| {
                Ok(IngestReading {
                    source_id: r.get(0)?,
                    kind: r.get(1)?,
                    value: r.get(2)?,
                    unit: r.get(3)?,
                    captured_unix: r.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Up to `limit` `phone_anchors` rows with `id > after_id`, in id order. Empty for
    /// a store written only by builds older than the phone-anchor table.
    pub fn phone_anchors_since(
        &self,
        serial: &str,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<IngestPhoneAnchor>> {
        if !self.has_table("phone_anchors")? {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT id, ring_timestamp, unix_time, captured_unix
             FROM phone_anchors WHERE serial = ?1 AND id > ?2 ORDER BY id ASC LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![serial, after_id, limit as i64], |r| {
                Ok(IngestPhoneAnchor {
                    source_id: r.get(0)?,
                    ring_timestamp: r.get(1)?,
                    unix_time: r.get(2)?,
                    captured_unix: r.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Server side: insert `events` rows verbatim (`INSERT OR IGNORE`) and advance the
    /// watermark, in one transaction. Returns `(rows_inserted, new_watermark)`.
    pub fn ingest_events(&self, serial: &str, rows: &[IngestEvent]) -> Result<(u32, i64)> {
        let tx = self.conn.unchecked_transaction()?;
        let mut inserted = 0u32;
        let mut watermark = self.watermark(serial, Table::Events.name())?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO events
                   (serial, tag, name, ring_timestamp, body, decoded_json, captured_unix)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for r in rows {
                inserted += stmt.execute(params![
                    serial,
                    r.tag,
                    r.name,
                    r.ring_timestamp,
                    r.body,
                    r.decoded_json,
                    r.captured_unix,
                ])? as u32;
                watermark = watermark.max(r.source_id);
            }
        }
        advance_watermark(&tx, serial, Table::Events.name(), watermark)?;
        tx.commit()?;
        Ok((inserted, watermark))
    }

    /// Server side: insert `readings` rows and advance the watermark, in one
    /// transaction. `readings` has no unique key, so rows at or below the watermark
    /// are skipped rather than double-inserted.
    pub fn ingest_readings(&self, serial: &str, rows: &[IngestReading]) -> Result<(u32, i64)> {
        let tx = self.conn.unchecked_transaction()?;
        let mut inserted = 0u32;
        let mut watermark = self.watermark(serial, Table::Readings.name())?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO readings (serial, kind, value, unit, captured_unix)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for r in rows {
                if r.source_id <= watermark {
                    continue;
                }
                inserted += stmt.execute(params![
                    serial,
                    r.kind,
                    r.value,
                    r.unit,
                    r.captured_unix,
                ])? as u32;
                watermark = watermark.max(r.source_id);
            }
        }
        advance_watermark(&tx, serial, Table::Readings.name(), watermark)?;
        tx.commit()?;
        Ok((inserted, watermark))
    }

    /// Server side: insert `phone_anchors` rows (`INSERT OR IGNORE` on the table's
    /// unique key) and advance the watermark, in one transaction.
    pub fn ingest_phone_anchors(
        &self,
        serial: &str,
        rows: &[IngestPhoneAnchor],
    ) -> Result<(u32, i64)> {
        let tx = self.conn.unchecked_transaction()?;
        let mut inserted = 0u32;
        let mut watermark = self.watermark(serial, Table::PhoneAnchors.name())?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO phone_anchors
                   (serial, ring_timestamp, unix_time, captured_unix)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for r in rows {
                inserted += stmt.execute(params![
                    serial,
                    r.ring_timestamp,
                    r.unix_time,
                    r.captured_unix,
                ])? as u32;
                watermark = watermark.max(r.source_id);
            }
        }
        advance_watermark(&tx, serial, Table::PhoneAnchors.name(), watermark)?;
        tx.commit()?;
        Ok((inserted, watermark))
    }

    /// Server side: record device identity and the Mac's last-sync time (for the
    /// dashboard freshness label) without touching the BLE cursor, in one transaction.
    pub fn ingest_device(
        &self,
        serial: &str,
        hardware_id: Option<&str>,
        firmware: Option<&str>,
        api_version: Option<&str>,
        mac: Option<&str>,
        last_sync_unix: i64,
    ) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO device (serial, hardware_id, firmware, api_version, mac, updated_unix)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(serial) DO UPDATE SET
               hardware_id=COALESCE(excluded.hardware_id, device.hardware_id),
               firmware=COALESCE(excluded.firmware, device.firmware),
               api_version=COALESCE(excluded.api_version, device.api_version),
               mac=COALESCE(excluded.mac, device.mac),
               updated_unix=excluded.updated_unix",
            params![serial, hardware_id, firmware, api_version, mac, now],
        )?;
        tx.execute(
            "INSERT INTO sync_state (serial, next_cursor, last_sync_unix)
             VALUES (?1, 0, ?2)
             ON CONFLICT(serial) DO UPDATE SET last_sync_unix=excluded.last_sync_unix",
            params![serial, last_sync_unix],
        )?;
        tx.commit()?;
        Ok(())
    }
}

/// The source tables that travel, and the watermark stream name each one uses.
#[derive(Debug, Clone, Copy)]
pub enum Table {
    Events,
    Readings,
    PhoneAnchors,
}

impl Table {
    pub fn name(self) -> &'static str {
        match self {
            Table::Events => "events",
            Table::Readings => "readings",
            Table::PhoneAnchors => "phone_anchors",
        }
    }
}

fn advance_watermark(tx: &Connection, serial: &str, stream: &str, source_id_max: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO ingest_watermark (serial, stream, source_id_max)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(serial, stream)
           DO UPDATE SET source_id_max = MAX(source_id_max, excluded.source_id_max)",
        params![serial, stream, source_id_max],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Mac store (source) and a server store (destination), each a temp file with
    /// the real open_oura schema. Fields drop in order, so the files go last.
    struct Pair {
        store: oura_store::Store,
        src: IngestDb,
        dst: IngestDb,
        _files: [TempDb; 2],
    }

    fn pair() -> Pair {
        let (s, d) = (TempDb::new(), TempDb::new());
        let store = oura_store::Store::open(&s.0).unwrap();
        drop(oura_store::Store::open(&d.0).unwrap());
        Pair {
            src: IngestDb::open_read_only(&s.0).unwrap(),
            dst: IngestDb::open(&d.0).unwrap(),
            store,
            _files: [s, d],
        }
    }

    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static N: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "oura-ingest-test-{}-{}.db",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&p);
            Self(p)
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", self.0.display()));
            }
        }
    }

    fn event(ts: u32) -> oura_protocol::events::RingEvent {
        oura_protocol::events::RingEvent {
            tag: 0x43,
            name: "debug_event",
            timestamp: ts,
            body: vec![ts as u8],
            decoded: None,
        }
    }

    #[test]
    fn events_roundtrip_is_idempotent_and_advances_the_watermark() {
        let p = pair();
        let (store, src, dst) = (&p.store, &p.src, &p.dst);
        for ts in [10, 20, 30] {
            assert!(store.insert_event("S1", &event(ts)).unwrap());
        }
        assert_eq!(dst.watermark("S1", "events").unwrap(), 0);

        let batch = src.events_since("S1", 0, 100).unwrap();
        assert_eq!(batch.len(), 3);
        let last = batch.last().unwrap().source_id;
        assert_eq!(dst.ingest_events("S1", &batch).unwrap(), (3, last));
        // Resending the same chunk inserts nothing and never regresses the watermark.
        assert_eq!(dst.ingest_events("S1", &batch).unwrap(), (0, last));

        // Incremental: a new source row resumes past the watermark.
        store.insert_event("S1", &event(40)).unwrap();
        let next = src.events_since("S1", dst.watermark("S1", "events").unwrap(), 100).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(dst.ingest_events("S1", &next).unwrap().0, 1);
        assert_eq!(src.max_id(Table::Events, "S1").unwrap(), next[0].source_id);
    }

    #[test]
    fn readings_watermark_prevents_duplicates() {
        let p = pair();
        let (store, src, dst) = (&p.store, &p.src, &p.dst);
        store.insert_reading("S1", "battery_percent", 90.0, "%").unwrap();
        store.insert_reading("S1", "battery_percent", 80.0, "%").unwrap();
        let batch = src.readings_since("S1", 0, 100).unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(dst.ingest_readings("S1", &batch).unwrap().0, 2);
        // No unique key: the watermark is the only dedup.
        assert_eq!(dst.ingest_readings("S1", &batch).unwrap().0, 0);
        assert_eq!(dst.readings_since("S1", 0, 100).unwrap().len(), 2);
    }

    #[test]
    fn phone_anchors_travel_and_reach_the_clock_stream() {
        let p = pair();
        let (store, src, dst) = (&p.store, &p.src, &p.dst);
        assert!(store.insert_phone_anchor("S1", 14_998_113, 1_797_269_082).unwrap());
        assert!(store.insert_phone_anchor("S1", 15_007_097, 1_797_269_981).unwrap());
        let batch = src.phone_anchors_since("S1", 0, 100).unwrap();
        assert_eq!(batch.len(), 2);
        let last = batch.last().unwrap().source_id;
        assert_eq!(dst.ingest_phone_anchors("S1", &batch).unwrap(), (2, last));
        assert_eq!(dst.ingest_phone_anchors("S1", &batch).unwrap(), (0, last));
        assert_eq!(dst.watermark("S1", "phone_anchors").unwrap(), last);

        // The server's RingClock reads them as phone time_sync rows.
        let n: i64 = dst
            .conn
            .query_row(
                "SELECT COUNT(*) FROM events_with_anchors
                 WHERE tag = 66 AND decoded_json LIKE '%\"source\":\"phone\"%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn device_sets_last_sync_without_a_cursor() {
        let p = pair();
        let dst = &p.dst;
        dst.ingest_device("S1", Some("HW"), Some("2.1.20"), Some("v1"), Some("AA:BB"), 1_700_000_000)
            .unwrap();
        let (last_sync, cursor): (i64, i64) = dst
            .conn
            .query_row(
                "SELECT last_sync_unix, next_cursor FROM sync_state WHERE serial = 'S1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_sync, 1_700_000_000);
        assert_eq!(cursor, 0);
    }
}
