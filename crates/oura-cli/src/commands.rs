//! Remote control through the Mac agent (docs/kubernetes-deployment.md, Component 3).
//!
//! In remote mode the dashboard server can't reach the ring: Bluetooth lives on the
//! Mac. So the Sync button and the capability toggles queue a *command* here; the
//! agent long-polls for it, runs it against the ring, pushes, and reports back; the
//! browser polls the command until it's done.
//!
//! ```text
//! browser ──POST /api/sync──────────────────▶ enqueue  ──▶ {queued, id}
//! agent   ──GET  /api/agent/commands (≤25 s)─▶ next     ──▶ {id, kind, …} | 204
//! agent   ──POST /api/agent/commands/{id}/result {ok, message}
//! browser ──GET  /api/commands/{id} (poll)───▶ status   ──▶ {state, ok, message}
//! ```
//!
//! The queue is in memory: the server runs as a single pod, and a command lost to a
//! restart is simply re-clicked. Commands expire, so a click made while the agent is
//! away never fires hours later.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::Notify;

/// The agent counts as online if it polled this recently. It polls back to back
/// (each poll waits at most `MAX_WAIT`), so a gap this long means it's gone.
pub const AGENT_ONLINE: Duration = Duration::from_secs(90);
/// Longest single long-poll the server holds open.
pub const MAX_WAIT: Duration = Duration::from_secs(25);
/// A command nobody picked up in this long fails instead of firing later.
const PENDING_TTL: Duration = Duration::from_secs(5 * 60);
/// A claimed command with no result after this long failed on the Mac (a sync is
/// stopped after 1 h at most — `sync_runner::SYNC_MAX_DURATION` — then it pushes).
const CLAIMED_TTL: Duration = Duration::from_secs(75 * 60);
/// Finished commands are kept this long for the browser to read.
const DONE_TTL: Duration = Duration::from_secs(10 * 60);
/// Guard against a runaway client filling memory.
const MAX_COMMANDS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Sync,
    Feature { feature: String, mode: String },
}

impl Kind {
    fn to_json(&self) -> Value {
        match self {
            Kind::Sync => json!({ "kind": "sync" }),
            Kind::Feature { feature, mode } => {
                json!({ "kind": "feature", "feature": feature, "mode": mode })
            }
        }
    }
}

#[derive(Debug, Clone)]
enum State {
    Pending,
    Claimed,
    Done { ok: bool, message: String },
}

#[derive(Debug)]
struct Command {
    id: String,
    kind: Kind,
    state: State,
    /// When it was queued, claimed or finished (whichever is latest).
    since: Instant,
}

#[derive(Default)]
struct Inner {
    cmds: VecDeque<Command>,
    last_poll: Option<Instant>,
}

#[derive(Default)]
pub struct CommandQueue {
    inner: Mutex<Inner>,
    notify: Notify,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EnqueueError {
    /// No agent has polled within `AGENT_ONLINE` (seconds since it last did).
    AgentOffline(Option<u64>),
    TooMany,
}

impl CommandQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue `kind` and return its id. An identical command that's still waiting or
    /// running is reused, so double-clicking Sync doesn't sync twice.
    pub fn enqueue(&self, kind: Kind) -> Result<String, EnqueueError> {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        g.prune(now);
        if !g.agent_online(now) {
            return Err(EnqueueError::AgentOffline(
                g.last_poll.map(|t| now.duration_since(t).as_secs()),
            ));
        }
        if let Some(c) = g
            .cmds
            .iter()
            .find(|c| c.kind == kind && !matches!(c.state, State::Done { .. }))
        {
            return Ok(c.id.clone());
        }
        if g.cmds.len() >= MAX_COMMANDS {
            return Err(EnqueueError::TooMany);
        }
        let id = new_id();
        g.cmds.push_back(Command {
            id: id.clone(),
            kind,
            state: State::Pending,
            since: now,
        });
        drop(g);
        self.notify.notify_one();
        Ok(id)
    }

    /// The agent's long-poll: claim the oldest pending command, waiting up to `wait`
    /// for one. Returns `(id, command JSON)`.
    pub async fn next(&self, wait: Duration) -> Option<(String, Value)> {
        let deadline = tokio::time::Instant::now() + wait.min(MAX_WAIT);
        loop {
            // register interest before checking, so a command queued in between
            // still wakes us
            let notified = self.notify.notified();
            {
                let now = Instant::now();
                let mut g = self.inner.lock().unwrap();
                g.last_poll = Some(now);
                g.prune(now);
                if let Some(c) = g
                    .cmds
                    .iter_mut()
                    .find(|c| matches!(c.state, State::Pending))
                {
                    c.state = State::Claimed;
                    c.since = now;
                    let mut v = c.kind.to_json();
                    v["id"] = json!(c.id);
                    return Some((c.id.clone(), v));
                }
            }
            // `last_poll` is stamped when a poll starts, not when it times out: if
            // the agent died mid-poll, the timeout must not make it look alive
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    /// Record the agent's result. Returns the command's kind (the server mirrors a
    /// successful feature toggle into its own feature_modes.json), or `None` if the
    /// id is unknown or no longer claimed.
    pub fn complete(&self, id: &str, ok: bool, message: String) -> Option<Kind> {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        g.last_poll = Some(now);
        let c = g
            .cmds
            .iter_mut()
            .find(|c| c.id == id && matches!(c.state, State::Claimed))?;
        c.state = State::Done { ok, message };
        c.since = now;
        Some(c.kind.clone())
    }

    /// What the browser polls: `{state: pending|running|done, ok?, message?}`.
    pub fn status(&self, id: &str) -> Option<Value> {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        g.prune(now);
        let c = g.cmds.iter().find(|c| c.id == id)?;
        let mut v = match &c.state {
            State::Pending => json!({ "state": "pending" }),
            State::Claimed => json!({ "state": "running" }),
            State::Done { ok, message } => {
                json!({ "state": "done", "ok": ok, "message": message })
            }
        };
        v["id"] = json!(c.id);
        Some(v)
    }

    /// `{online, busy, last_seen_s}` for the UI.
    pub fn agent_status(&self) -> Value {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        g.prune(now);
        json!({
            "online": g.agent_online(now),
            "busy": g.running(),
            "last_seen_s": g.last_poll.map(|t| now.duration_since(t).as_secs()),
        })
    }
}

impl Inner {
    /// Whether some command is being run by the agent right now.
    fn running(&self) -> bool {
        self.cmds.iter().any(|c| matches!(c.state, State::Claimed))
    }

    /// Polled recently, or busy running a command (it doesn't poll meanwhile).
    fn agent_online(&self, now: Instant) -> bool {
        self.running()
            || self
                .last_poll
                .is_some_and(|t| now.duration_since(t) <= AGENT_ONLINE)
    }

    /// Fail stale commands and drop old results. A command still waiting when the
    /// agent goes offline fails at once, so the page isn't left waiting for minutes.
    fn prune(&mut self, now: Instant) {
        let offline = !self.agent_online(now);
        for c in self.cmds.iter_mut() {
            let age = now.duration_since(c.since);
            let expired = match c.state {
                State::Pending if offline => {
                    Some("Your Mac agent went offline before it picked this up.")
                }
                State::Pending if age > PENDING_TTL => {
                    Some("Your Mac agent didn't pick this up in time. Is it running?")
                }
                State::Claimed if age > CLAIMED_TTL => {
                    Some("Your Mac agent started this but never reported back.")
                }
                _ => None,
            };
            if let Some(msg) = expired {
                c.state = State::Done {
                    ok: false,
                    message: msg.into(),
                };
                c.since = now;
            }
        }
        self.cmds.retain(|c| {
            !(matches!(c.state, State::Done { .. }) && now.duration_since(c.since) > DONE_TTL)
        });
    }
}

fn new_id() -> String {
    let mut b = [0u8; 8];
    let _ = getrandom::fill(&mut b);
    hex::encode(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(f: &str) -> Kind {
        Kind::Feature {
            feature: f.into(),
            mode: "off".into(),
        }
    }

    #[tokio::test]
    async fn refuses_commands_until_an_agent_has_polled() {
        let q = CommandQueue::new();
        assert_eq!(q.enqueue(Kind::Sync), Err(EnqueueError::AgentOffline(None)));
        assert_eq!(q.agent_status()["online"], false);
        assert!(q.next(Duration::from_millis(10)).await.is_none());
        assert_eq!(q.agent_status()["online"], true);
        assert!(q.enqueue(Kind::Sync).is_ok());
    }

    #[tokio::test]
    async fn full_round_trip_and_dedupe() {
        let q = CommandQueue::new();
        q.next(Duration::from_millis(1)).await;
        let a = q.enqueue(Kind::Sync).unwrap();
        assert_eq!(q.enqueue(Kind::Sync).unwrap(), a, "double click reuses it");
        let b = q.enqueue(feature("spo2")).unwrap();
        assert_ne!(a, b);
        assert_eq!(q.status(&a).unwrap()["state"], "pending");

        let (id, cmd) = q.next(Duration::from_millis(1)).await.unwrap();
        assert_eq!((id.as_str(), &cmd["kind"]), (a.as_str(), &json!("sync")));
        assert_eq!(q.status(&a).unwrap()["state"], "running");
        assert_eq!(q.enqueue(Kind::Sync).unwrap(), a, "still running: reused");

        let (id2, cmd2) = q.next(Duration::from_millis(1)).await.unwrap();
        assert_eq!(id2, b);
        assert_eq!(cmd2["feature"], "spo2");

        assert_eq!(q.complete(&a, true, "synced".into()), Some(Kind::Sync));
        assert!(q.complete(&a, true, "again".into()).is_none(), "only once");
        assert!(q.complete("nope", true, String::new()).is_none());
        let s = q.status(&a).unwrap();
        assert_eq!(
            (s["state"].as_str(), s["ok"].as_bool()),
            (Some("done"), Some(true))
        );
        assert_eq!(s["message"], "synced");
        // done: a new click is a new command
        assert_ne!(q.enqueue(Kind::Sync).unwrap(), a);
    }

    #[tokio::test]
    async fn a_waiting_poll_wakes_when_a_command_arrives() {
        let q = std::sync::Arc::new(CommandQueue::new());
        q.next(Duration::from_millis(1)).await;
        let q2 = q.clone();
        let poll = tokio::spawn(async move { q2.next(Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let id = q.enqueue(Kind::Sync).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(1), poll)
            .await
            .expect("woke promptly")
            .unwrap();
        assert_eq!(got.unwrap().0, id);
    }

    #[test]
    fn stale_commands_expire() {
        let now = Instant::now();
        let cmds = VecDeque::from([
            Command {
                id: "p".into(),
                kind: Kind::Sync,
                state: State::Pending,
                since: now - PENDING_TTL - Duration::from_secs(1),
            },
            Command {
                id: "c".into(),
                kind: feature("spo2"),
                state: State::Claimed,
                since: now - CLAIMED_TTL - Duration::from_secs(1),
            },
            Command {
                id: "d".into(),
                kind: feature("ambient"),
                state: State::Done {
                    ok: true,
                    message: String::new(),
                },
                since: now - DONE_TTL - Duration::from_secs(1),
            },
        ]);
        let mut inner = Inner {
            cmds,
            last_poll: Some(now), // online: only age expires these
        };
        inner.prune(now);
        let cmds = inner.cmds;
        let ids: Vec<_> = cmds.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["p", "c"], "old results dropped");
        assert!(cmds
            .iter()
            .all(|c| matches!(c.state, State::Done { ok: false, .. })));
    }

    #[tokio::test]
    async fn a_busy_agent_stays_online_and_a_vanished_one_fails_waiting_commands() {
        let q = CommandQueue::new();
        q.next(Duration::from_millis(1)).await;
        let a = q.enqueue(Kind::Sync).unwrap();
        q.next(Duration::from_millis(1)).await.unwrap(); // claimed: agent is busy
        let long_ago = Instant::now() - AGENT_ONLINE - Duration::from_secs(5);
        q.inner.lock().unwrap().last_poll = Some(long_ago);
        // not polling, but running a command: still online, more work can queue
        assert_eq!(q.agent_status()["online"], true);
        assert_eq!(q.agent_status()["busy"], true);
        let b = q.enqueue(feature("spo2")).unwrap();
        // the agent finishes A, then disappears without polling again
        q.complete(&a, true, "ok".into()).unwrap();
        q.inner.lock().unwrap().last_poll = Some(long_ago);
        let s = q.status(&b).unwrap();
        assert_eq!(
            (s["state"].as_str(), s["ok"].as_bool()),
            (Some("done"), Some(false))
        );
        assert!(s["message"].as_str().unwrap().contains("went offline"));
        assert!(q.enqueue(Kind::Sync).is_err());
    }
}
