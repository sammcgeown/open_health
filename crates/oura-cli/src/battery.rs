//! Low ring battery: the newest reading in the local store, and the alert rule shared
//! by `oura agent` (a macOS notification), the dashboard (`GET /api/battery`, a banner
//! and a browser notification) and the iOS app (a local notification).
//!
//! The rule, kept identical in all three clients: alert once when the battery reads
//! below the threshold, then stay quiet until a reading at least
//! [`REARM_MARGIN_PCT`] above it shows the ring was charged.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

/// Alert below this charge unless configured otherwise.
pub const DEFAULT_ALERT_PCT: u8 = 20;
/// How far above the threshold a reading must be to re-arm the alert (charged).
pub const REARM_MARGIN_PCT: u8 = 10;

/// The newest battery reading the ring has sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Reading {
    pub pct: u8,
    /// When the reading was synced (the ring sends one every few minutes, so this
    /// is within minutes of when it was taken for a ring that syncs regularly).
    pub captured_unix: i64,
}

/// The newest `battery_pct` in the store, by insertion order: syncs insert oldest to
/// newest, so the last row inserted is the latest reading. Read-only, and it stops at
/// the first match walking back from the newest row (milliseconds on a large store).
pub fn latest(db: &Path) -> Result<Option<Reading>> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {} read-only", db.display()))?;
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT decoded_json, captured_unix FROM events \
             WHERE name = 'debug_data' AND decoded_json LIKE '%\"battery_pct\"%' \
             ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .context("reading the latest battery level")?;
    Ok(row.and_then(|(json, captured_unix)| {
        let v: serde_json::Value = serde_json::from_str(&json).ok()?;
        let pct = u8::try_from(v["battery_pct"].as_i64()?).ok().filter(|p| *p <= 100)?;
        Some(Reading { pct, captured_unix })
    }))
}

/// Whether to alert, across successive readings.
#[derive(Debug, Clone)]
pub struct Alert {
    threshold: u8,
    armed: bool,
}

impl Alert {
    pub fn new(threshold: u8) -> Self {
        Alert { threshold, armed: true }
    }

    pub fn threshold(&self) -> u8 {
        self.threshold
    }

    /// Feed a reading; `true` when this one should raise an alert.
    pub fn observe(&mut self, pct: u8) -> bool {
        if pct < self.threshold {
            std::mem::replace(&mut self.armed, false)
        } else {
            if pct >= self.threshold.saturating_add(REARM_MARGIN_PCT) {
                self.armed = true;
            }
            false
        }
    }
}

/// The notification text, shared so the agent and the tests agree.
pub fn message(pct: u8) -> (String, String) {
    (
        format!("Ring battery low: {pct}%"),
        "Charge your Oura ring soon so it keeps tracking.".to_string(),
    )
}

/// Post a macOS notification through Notification Center. A bare command-line
/// binary can't use UserNotifications (it needs an app bundle), so this goes through
/// `osascript`, which posts it natively; macOS shows it as from Script Editor.
#[cfg(target_os = "macos")]
pub fn notify(title: &str, body: &str) -> Result<()> {
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let script = format!(
        "display notification {} with title {} subtitle \"open_health\" sound name \"default\"",
        quote(body),
        quote(title)
    );
    let status = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .status()
        .context("running osascript")?;
    anyhow::ensure!(status.success(), "osascript exited with {status}");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn notify(_title: &str, _body: &str) -> Result<()> {
    anyhow::bail!("desktop notifications are only implemented on macOS")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alerts_once_per_discharge_and_rearms_after_charging() {
        let mut alert = Alert::new(20);
        let seen: Vec<bool> = [45, 25, 19, 18, 12, 22, 25, 19, 31, 100, 17]
            .iter()
            .map(|&p| alert.observe(p))
            .collect();
        // 19 alerts; 18/12 stay quiet; 22/25 are not "charged" so 19 again stays quiet;
        // 31 (>= 20 + 10) re-arms, so 17 alerts again.
        assert_eq!(
            seen,
            [false, false, true, false, false, false, false, false, false, false, true]
        );
    }

    #[test]
    fn latest_reads_the_newest_battery_row() {
        let dir = std::env::temp_dir().join(format!("oura-battery-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("oura.db");
        let _ = std::fs::remove_file(&db);
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, \
                 decoded_json TEXT, captured_unix INTEGER);",
            )
            .unwrap();
            assert_eq!(latest(&db).unwrap(), None);
            for (name, json, cu) in [
                ("debug_data", r#"{"battery_pct":64,"kind":"battery_level_changed"}"#, 100),
                ("debug_data", r#"{"battery_pct":18,"kind":"battery_level_changed"}"#, 200),
                ("debug_data", r#"{"kind":"something_else"}"#, 300),
                ("temp_event", r#"{"battery_pct":99}"#, 400),
            ] {
                c.execute(
                    "INSERT INTO events (name, decoded_json, captured_unix) VALUES (?1, ?2, ?3)",
                    rusqlite::params![name, json, cu],
                )
                .unwrap();
            }
        }
        assert_eq!(latest(&db).unwrap(), Some(Reading { pct: 18, captured_unix: 200 }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notification_text_names_the_level() {
        let (title, body) = message(18);
        assert_eq!(title, "Ring battery low: 18%");
        assert!(body.contains("Charge"));
    }
}
