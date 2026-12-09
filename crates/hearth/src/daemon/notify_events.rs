//! Notifications, batch 2: which events are sent, and how they are kept from becoming spam.
//!
//! - Every event can be switched on or off (`notify/events.json`); each has a default.
//! - **De-duplication:** a problem ("Jellyfin is unhealthy") is told once. The set of problems already
//!   told is kept in `notify/state.json`, so a restart of the daemon doesn't repeat them. When the
//!   problem goes away, one recovery message is sent.
//! - **Batching:** messages are queued and sent together every few seconds; a burst becomes one message.
//! - **Rate limit:** at most [`HOURLY_CAP`] messages an hour.
//! - Triggers: finished jobs (update applied / failed / rolled back, backup failed) and a monitor that
//!   looks every minute at app health, disk space, a pending reboot, certificates and waiting updates.
//!
//! A broken channel never blocks any of this: sending happens in its own task and only logs failures.

use super::State;
use super::api::ApiError;
use super::auth::Principal;
use super::notify::{self, Level, Message};
use axum::extract::{Path as AxPath, State as AxState};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use hearth_core::Error;
use hearth_core::model::{AppState, AppSummary, Job, JobStatus, scopes};
use hearth_core::output::Envelope;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// At most this many messages an hour; the rest are dropped with a log line.
const HOURLY_CAP: usize = 20;
/// Lines in a combined message before "…and N more".
const COMBINED_LINES: usize = 8;

// ----- the events -----

pub struct EventDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub default_on: bool,
}

pub const EVENTS: &[EventDef] = &[
    EventDef {
        id: "updates_available",
        label: "Updates are waiting",
        description: "One digest of app and system updates, when the list changes (at most once a day).",
        default_on: true,
    },
    EventDef {
        id: "update_applied",
        label: "An update was applied",
        description: "An app update finished successfully.",
        default_on: true,
    },
    EventDef {
        id: "update_failed",
        label: "An update failed or was rolled back",
        description: "An app or system update did not work.",
        default_on: true,
    },
    EventDef {
        id: "app_unhealthy",
        label: "An app is unhealthy or crash-looping",
        description: "Told once, with one message when it is healthy again.",
        default_on: true,
    },
    EventDef {
        id: "disk_full",
        label: "A disk is nearly full",
        description: "90% full or more; one message when it is back under 85%.",
        default_on: true,
    },
    EventDef {
        id: "backup_failed",
        label: "A backup failed",
        description: "A backup job did not finish.",
        default_on: true,
    },
    EventDef {
        id: "reboot_pending",
        label: "A reboot is needed",
        description: "After system updates (Hearth never reboots by itself).",
        default_on: true,
    },
    EventDef {
        id: "clock_unsynced",
        label: "The clock isn't kept right",
        description: "Network time has been off or unsynchronised for 5 minutes; a wrong clock breaks HTTPS and backups.",
        default_on: true,
    },
    EventDef {
        id: "cleanup_done",
        label: "A Docker cleanup freed space",
        description: "After a (scheduled or manual) cleanup that removed old images.",
        default_on: true,
    },
    EventDef {
        id: "cert_expiring",
        label: "An HTTPS certificate is about to expire",
        description: "Less than 14 days left, which means automatic renewal isn't working.",
        default_on: true,
    },
];

fn def(id: &str) -> Option<&'static EventDef> {
    EVENTS.iter().find(|e| e.id == id)
}

// ----- the de-duplication state machine (pure, so it can be tested) -----

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Entry {
    fingerprint: String,
    since: i64,
    last_sent: i64,
}

type Active = HashMap<String, Entry>;

/// Should `key` be announced now? Records it as told when yes.
/// `fingerprint` describes the problem's content; when it changes the problem is announced again,
/// but not sooner than `min_repeat` seconds after the last time.
fn raise_decision(active: &mut Active, key: &str, fingerprint: &str, now: i64, min_repeat: i64) -> bool {
    match active.get_mut(key) {
        None => {
            active.insert(
                key.to_string(),
                Entry {
                    fingerprint: fingerprint.to_string(),
                    since: now,
                    last_sent: now,
                },
            );
            true
        }
        Some(e) if e.fingerprint == fingerprint => false,
        Some(e) if now - e.last_sent < min_repeat => false,
        Some(e) => {
            e.fingerprint = fingerprint.to_string();
            e.last_sent = now;
            true
        }
    }
}

/// Forgets `key`; true when it had been announced (so a recovery message is due).
fn resolve_decision(active: &mut Active, key: &str) -> bool {
    active.remove(key).is_some()
}

/// Disk thresholds with a gap, so a disk hovering at 90% doesn't flip back and forth.
#[derive(Debug, PartialEq)]
enum DiskAction {
    Raise,
    Resolve,
    Nothing,
}

fn disk_action(used_percent: u64, announced: bool) -> DiskAction {
    if used_percent >= 90 && !announced {
        DiskAction::Raise
    } else if used_percent < 85 && announced {
        DiskAction::Resolve
    } else {
        DiskAction::Nothing
    }
}

// ----- the notifier -----

/// Events that go through during quiet hours: something is broken and waiting helps nobody.
/// (Everything else, recoveries included, is held until quiet hours end.)
pub const URGENT_EVENTS: &[&str] = &["update_failed", "app_unhealthy", "backup_failed", "disk_full"];

pub fn is_urgent_event(id: &str) -> bool {
    URGENT_EVENTS.contains(&id)
}

/// One message on its way: queued for the next send, or held for the end of quiet hours.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub msg: Message,
    /// The problem this announces (see [`Notifier::raise`]), so a recovery can cancel it while held.
    #[serde(default)]
    pub key: Option<String>,
    /// Goes through quiet hours.
    #[serde(default)]
    pub urgent: bool,
    /// Never merged with other messages (the weekly digest).
    #[serde(default)]
    pub standalone: bool,
}

/// Held messages kept at most; the oldest are dropped first.
const HELD_MAX: usize = 200;

pub struct Notifier {
    dir: PathBuf,
    queue: Mutex<Vec<Item>>,
    /// Messages waiting for quiet hours to end (`notify/held.json`, so a restart doesn't lose them).
    held: Mutex<Vec<Item>>,
    active: Mutex<Active>,
    sent: Mutex<VecDeque<i64>>,
    /// Seconds between sends of the queue (`HEARTH_NOTIFY_FLUSH_SECS` shortens it for tests).
    flush_secs: u64,
}

impl Notifier {
    pub fn new(state_dir: &Path) -> Notifier {
        let dir = state_dir.join("notify");
        let active = std::fs::read_to_string(dir.join("state.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let held = std::fs::read_to_string(dir.join("held.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let flush_secs = std::env::var("HEARTH_NOTIFY_FLUSH_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| (1..=600).contains(n))
            .unwrap_or(15);
        Notifier {
            dir,
            queue: Mutex::default(),
            held: Mutex::new(held),
            active: Mutex::new(active),
            sent: Mutex::default(),
            flush_secs,
        }
    }

    pub(super) fn flush_secs(&self) -> u64 {
        self.flush_secs
    }

    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    fn configured(&self) -> bool {
        self.dir.join("telegram.json").exists()
    }

    fn enabled_map(&self) -> HashMap<String, bool> {
        std::fs::read_to_string(self.dir.join("events.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        match self.enabled_map().get(id) {
            Some(on) => *on,
            None => def(id).is_some_and(|d| d.default_on),
        }
    }

    pub fn set_enabled(&self, id: &str, on: bool) -> Result<(), String> {
        let mut m = self.enabled_map();
        m.insert(id.to_string(), on);
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        write_file(
            &self.dir.join("events.json"),
            &serde_json::to_string_pretty(&m).map_err(|e| e.to_string())?,
        )
    }

    /// Worth doing at all: the event is on and a channel exists.
    fn wanted(&self, event: &str) -> bool {
        self.is_enabled(event) && self.configured()
    }

    fn save_active(&self, active: &Active) {
        if let Ok(t) = serde_json::to_string(active) {
            let _ = std::fs::create_dir_all(&self.dir);
            let _ = write_file(&self.dir.join("state.json"), &t);
        }
    }

    fn save_held(&self, held: &[Item]) {
        let _ = std::fs::create_dir_all(&self.dir);
        if held.is_empty() {
            let _ = std::fs::remove_file(self.dir.join("held.json"));
        } else if let Ok(t) = serde_json::to_string(held) {
            let _ = write_file(&self.dir.join("held.json"), &t);
        }
    }

    fn push(&self, item: Item) {
        self.queue.lock().unwrap_or_else(|p| p.into_inner()).push(item);
    }

    /// How many messages wait for quiet hours to end.
    pub fn held_count(&self) -> usize {
        self.held.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    /// Queues a one-off message (something happened).
    pub fn emit(&self, event: &str, msg: Message) {
        if !self.wanted(event) {
            return;
        }
        self.push(Item {
            msg,
            key: None,
            urgent: is_urgent_event(event),
            standalone: false,
        });
    }

    /// Queues the weekly digest. It is its own message, and `now` (the "send one now" button) skips quiet hours.
    pub fn digest(&self, msg: Message, now: bool) {
        self.push(Item {
            msg,
            key: None,
            urgent: now,
            standalone: true,
        });
    }

    /// Queues `msg` unless this problem was already told (see [`raise_decision`]).
    pub fn raise(&self, event: &str, key: &str, fingerprint: &str, min_repeat: i64, msg: Message) {
        if !self.wanted(event) {
            return;
        }
        let send = {
            let mut a = self.active.lock().unwrap_or_else(|p| p.into_inner());
            let send = raise_decision(&mut a, key, fingerprint, super::db::now(), min_repeat);
            if send {
                self.save_active(&a);
            }
            send
        };
        if send {
            self.push(Item {
                msg,
                key: Some(key.to_string()),
                urgent: is_urgent_event(event),
                standalone: false,
            });
        }
    }

    /// The problem is gone. Sends `recovery` if it had been told (and the event is still on).
    ///
    /// If the announcement is still waiting for quiet hours to end, it is cancelled; with a `recovery`
    /// the morning message then says only "`subject` had a problem and recovered", without it nothing is said.
    pub fn resolve(&self, event: &str, key: &str, subject: &str, recovery: Option<Message>) {
        let was = {
            let mut a = self.active.lock().unwrap_or_else(|p| p.into_inner());
            let was = resolve_decision(&mut a, key);
            if was {
                self.save_active(&a);
            }
            was
        };
        if !was {
            return;
        }
        let cancelled = self.cancel_waiting(key);
        if let Some(msg) = recovery
            && self.wanted(event)
        {
            let msg = if cancelled && !subject.is_empty() {
                Message {
                    level: Level::Ok,
                    title: format!("{subject} had a problem and recovered"),
                    lines: vec![],
                    silent: msg.silent,
                    link: msg.link,
                }
            } else {
                msg
            };
            self.push(Item {
                msg,
                key: None,
                urgent: false,
                standalone: false,
            });
        }
    }

    /// Removes the not-yet-sent announcement of `key` (only a held or, during quiet hours, a queued one).
    fn cancel_waiting(&self, key: &str) -> bool {
        let mut cancelled = false;
        {
            let mut h = self.held.lock().unwrap_or_else(|p| p.into_inner());
            let before = h.len();
            h.retain(|i| i.key.as_deref() != Some(key));
            if h.len() != before {
                cancelled = true;
                self.save_held(&h);
            }
        }
        if super::notify_quiet::is_quiet_now(&self.dir) {
            let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
            let before = q.len();
            q.retain(|i| i.urgent || i.key.as_deref() != Some(key));
            cancelled |= q.len() != before;
        }
        cancelled
    }

    fn is_active(&self, key: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(key)
    }

    fn active_keys(&self, prefix: &str) -> Vec<String> {
        let a = self.active.lock().unwrap_or_else(|p| p.into_inner());
        a.keys().filter(|k| k.starts_with(prefix)).cloned().collect()
    }

    fn drain_items(&self) -> Vec<Item> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(|p| p.into_inner()))
    }

    #[cfg(test)]
    fn drain(&self) -> Vec<Message> {
        self.drain_items().into_iter().map(|i| i.msg).collect()
    }

    /// One send round: what goes out now, given whether quiet hours are on. Held messages are kept on disk.
    fn plan_round(&self, quiet: bool, silent_urgent: bool, host: &str) -> Vec<Message> {
        let queued = self.drain_items();
        let mut held = self.held.lock().unwrap_or_else(|p| p.into_inner());
        if queued.is_empty() && (quiet || held.is_empty()) {
            return Vec::new();
        }
        let (send, new_held) = plan(quiet, silent_urgent, queued, std::mem::take(&mut *held), host);
        *held = new_held;
        self.save_held(&held);
        send
    }

    /// Counts a send against the hourly cap; false when the cap is reached.
    fn allow(&self, now: i64) -> bool {
        let mut s = self.sent.lock().unwrap_or_else(|p| p.into_inner());
        while s.front().is_some_and(|t| now - t >= 3600) {
            s.pop_front();
        }
        if s.len() >= HOURLY_CAP {
            return false;
        }
        s.push_back(now);
        true
    }
}

fn write_file(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

// ----- batching -----

fn severity(l: Level) -> u8 {
    match l {
        Level::Ok => 0,
        Level::Info => 1,
        Level::Warn => 2,
        Level::Failed => 3,
    }
}

fn emoji(l: Level) -> &'static str {
    match l {
        Level::Ok => "✅",
        Level::Failed => "❌",
        Level::Warn => "⚠️",
        Level::Info => "ℹ️",
    }
}

/// Several queued messages become one: identical ones are merged, a lone one is sent as it is.
fn combine(msgs: Vec<Message>, host: &str) -> Option<Message> {
    combine_with(msgs, host, "")
}

/// [`combine`], with `prefix` in front of the title ("While you were away: ").
fn combine_with(msgs: Vec<Message>, host: &str, prefix: &str) -> Option<Message> {
    let mut unique: Vec<Message> = Vec::new();
    for m in msgs {
        if !unique.iter().any(|u| u.title == m.title && u.lines == m.lines) {
            unique.push(m);
        }
    }
    if unique.len() <= 1 {
        return unique.pop().map(|mut m| {
            m.title = format!("{prefix}{}", m.title);
            m
        });
    }
    let level = unique
        .iter()
        .map(|m| m.level)
        .max_by_key(|l| severity(*l))
        .unwrap_or(Level::Info);
    let mut lines: Vec<String> = unique
        .iter()
        .take(COMBINED_LINES)
        .map(|m| {
            let first = m.lines.first().map(|l| l.as_str()).unwrap_or("");
            let text = if first.is_empty() {
                m.title.clone()
            } else {
                format!("{}: {first}", m.title)
            };
            format!("{} {}", emoji(m.level), short(&text, 140))
        })
        .collect();
    if unique.len() > COMBINED_LINES {
        lines.push(format!("…and {} more", unique.len() - COMBINED_LINES));
    }
    Some(Message {
        level,
        title: format!("{prefix}{} notifications from {host}", unique.len()),
        lines,
        silent: unique.iter().all(|m| m.silent),
        link: unique.iter().find_map(|m| m.link.clone()),
    })
}

/// The first line of `text`, at most `max` characters.
pub(super) fn short(text: &str, max: usize) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max {
        first.to_string()
    } else {
        first.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// Decides what goes out this round (pure, so it can be tested). Returns the messages to send now and
/// the messages that stay held.
///
/// - Quiet hours: urgent messages go out at once (silently when `silent_urgent`); everything else is held.
/// - Otherwise: if something was held, it goes out as one "While you were away" message, and urgent
///   messages are not mixed into it; with nothing held, all queued messages are combined as usual.
/// - Standalone messages (the digest) are never combined; "send now" ones skip quiet hours.
fn plan(
    quiet: bool,
    silent_urgent: bool,
    queued: Vec<Item>,
    held: Vec<Item>,
    host: &str,
) -> (Vec<Message>, Vec<Item>) {
    let mut urgent = Vec::new();
    let mut normal = Vec::new();
    let mut alone_now = Vec::new();
    let mut alone_later = Vec::new();
    for it in queued {
        match (it.standalone, it.urgent) {
            (true, true) => alone_now.push(it),
            (true, false) => alone_later.push(it),
            (false, true) => urgent.push(it),
            (false, false) => normal.push(it),
        }
    }
    let texts = |v: Vec<Item>| v.into_iter().map(|i| i.msg).collect::<Vec<_>>();
    let mut send = Vec::new();
    if quiet {
        let mut held = held;
        held.extend(normal);
        held.extend(alone_later);
        if held.len() > HELD_MAX {
            let extra = held.len() - HELD_MAX;
            held.drain(..extra);
        }
        if let Some(mut m) = combine(texts(urgent), host) {
            m.silent = silent_urgent;
            send.push(m);
        }
        send.extend(texts(alone_now));
        return (send, held);
    }
    let (held_alone, held_normal): (Vec<Item>, Vec<Item>) = held.into_iter().partition(|i| i.standalone);
    if held_normal.is_empty() {
        let mut all = urgent;
        all.extend(normal);
        send.extend(combine(texts(all), host));
    } else {
        send.extend(combine(texts(urgent), host));
        let mut later = held_normal;
        later.extend(normal);
        send.extend(combine_with(texts(later), host, "While you were away: "));
    }
    send.extend(texts(held_alone));
    send.extend(texts(alone_later));
    send.extend(texts(alone_now));
    (send, Vec::new())
}

/// Sends what has been queued, every few seconds. Failures are logged and shown in Settings.
pub async fn dispatcher(state: State) {
    let every = Duration::from_secs(state.notifier.flush_secs);
    loop {
        tokio::time::sleep(every).await;
        if state.notifier.configured() {
            super::notify_quiet::digest_tick(&state).await;
        }
        let sched = super::notify_quiet::load(state.notifier.dir());
        let quiet = super::notify_quiet::quiet_active(&sched, super::notify_quiet::now());
        for msg in state
            .notifier
            .plan_round(quiet, sched.quiet.silent_urgent, &state.hostname)
        {
            if !state.notifier.allow(super::db::now()) {
                tracing::warn!("notification dropped: more than {HOURLY_CAP} an hour");
                continue;
            }
            if let Err(e) = notify::send(&state, &msg).await {
                tracing::warn!("notification not delivered: {e}");
            }
        }
    }
}

// ----- messages -----

/// A link to a Hearth page, when the server has a public address.
pub(super) fn link(state: &State, path: &str) -> Option<String> {
    state.domain_base().map(|b| format!("https://{b}{path}"))
}

pub(super) fn msg(
    level: Level,
    title: impl Into<String>,
    lines: Vec<String>,
    link: Option<String>,
) -> Message {
    Message {
        level,
        title: title.into(),
        lines,
        silent: false,
        link,
    }
}

/// What a finished job means for the person, if anything. Error texts are cut to one short line.
fn job_message(job: &Job) -> Option<(&'static str, Level, String, Vec<String>)> {
    let what = |s: &str| s.to_string();
    let reason = job
        .error
        .as_deref()
        .map(|e| short(e, 160))
        .filter(|e| !e.is_empty());
    match (job.kind.as_str(), job.status) {
        ("update", JobStatus::Succeeded) => Some((
            "update_applied",
            Level::Ok,
            format!("{} was updated", job.app),
            vec![what("Open Hearth to check that it works.")],
        )),
        ("update", JobStatus::RolledBack) => Some((
            "update_failed",
            Level::Warn,
            format!("Update of {} was rolled back", job.app),
            vec![
                reason.unwrap_or_else(|| "The new version didn't start properly.".into()),
                what("The old version is running again. Open Hearth to see the log."),
            ],
        )),
        ("update", JobStatus::RollbackFailed) => Some((
            "update_failed",
            Level::Failed,
            format!("Update of {} failed and the rollback failed too", job.app),
            vec![
                reason.unwrap_or_default(),
                what("The app may be down. Open Hearth now."),
            ],
        )),
        ("update", JobStatus::Failed) | ("system-upgrade", JobStatus::Failed) => Some((
            "update_failed",
            Level::Failed,
            if job.kind == "update" {
                format!("Update of {} failed", job.app)
            } else {
                "System updates failed".to_string()
            },
            vec![
                reason.unwrap_or_default(),
                what("Open Hearth → Updates to see what happened."),
            ],
        )),
        ("offbox-backup", JobStatus::Failed) => Some((
            "backup_failed",
            Level::Failed,
            "Off-box backup failed".to_string(),
            vec![
                reason.unwrap_or_default(),
                what("Open Hearth → Backups to try again."),
            ],
        )),
        ("backup", JobStatus::Failed) => Some((
            "backup_failed",
            Level::Failed,
            format!("Backup of {} failed", job.app),
            vec![reason.unwrap_or_default(), what("Open Hearth to try again.")],
        )),
        _ => None,
    }
}

/// Called when a job has finished.
pub fn job_finished(state: &State, job: &Job) {
    let Some((event, level, title, lines)) = job_message(job) else {
        return;
    };
    let path = if job.kind == "system-upgrade" {
        "/system".to_string()
    } else {
        format!("/apps/{}", job.app)
    };
    let m = msg(level, title, lines, link(state, &path));
    state.notifier.emit(event, m);
}

// ----- the monitor -----

/// Test-only stand-in for what the monitor sees. With `HEARTH_NOTIFY_FAKE_FILE` pointing at a JSON file
/// that has `"on": true`, the monitor uses these values *instead of* the real apps, disks, reboot status,
/// certificates and updates (so end-to-end tests can trigger each event). The file is re-read every round.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Fake {
    on: bool,
    /// App id -> why it is bad ("reports unhealthy").
    apps: HashMap<String, String>,
    /// Mount point -> percent used.
    disks: HashMap<String, u64>,
    reboot: bool,
    /// Certificate name -> days left.
    certs: HashMap<String, i64>,
    /// Titles of apps with an update waiting.
    update_apps: Vec<String>,
    /// How many system packages have an update.
    update_system: usize,
    /// The clock isn't synchronised.
    clock_unsynced: bool,
}

fn fake_data() -> Option<Fake> {
    let path = std::env::var("HEARTH_NOTIFY_FAKE_FILE")
        .ok()
        .filter(|p| !p.is_empty())?;
    let fake: Fake = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    fake.on.then_some(fake)
}

/// Seconds between monitor rounds (`HEARTH_NOTIFY_MONITOR_SECS` shortens it for tests).
fn monitor_every() -> Option<u64> {
    std::env::var("HEARTH_NOTIFY_MONITOR_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n| (1..=3600).contains(n))
}

/// Looks at the server every minute and raises or resolves problems.
pub async fn monitor(state: State) {
    let every = monitor_every();
    tokio::time::sleep(Duration::from_secs(every.unwrap_or(90))).await;
    let mut watch = AppWatch::default();
    loop {
        // With a test interval set, only the fake data is looked at: the real server must not
        // add messages to the end-to-end tests that run beside this one.
        let fake = fake_data();
        if state.notifier.configured() && (every.is_none() || fake.is_some()) {
            check_apps(&state, &mut watch, fake.as_ref()).await;
            check_disks(&state, fake.as_ref()).await;
            check_reboot(&state, fake.as_ref());
            check_certs(&state, fake.as_ref());
            check_updates(&state, fake.as_ref()).await;
            check_clock(&state, &mut watch, fake.as_ref()).await;
        }
        tokio::time::sleep(Duration::from_secs(every.unwrap_or(60))).await;
    }
}

#[derive(Default)]
struct AppWatch {
    bad_polls: HashMap<String, u32>,
    restarts: HashMap<String, u64>,
    /// Rounds in a row the clock was off.
    clock_bad: u32,
}

/// Why this app needs attention, if it does.
fn app_problem(a: &AppSummary, desired_running: bool, restart_jump: bool) -> Option<&'static str> {
    if a.health.as_deref() == Some("unhealthy") {
        Some("reports unhealthy")
    } else if a.state == AppState::Unhealthy {
        Some("keeps restarting or isn't settled")
    } else if restart_jump {
        Some("restarted several times in the last minute")
    } else if desired_running && matches!(a.state, AppState::Stopped | AppState::Partial) {
        Some("isn't running")
    } else {
        None
    }
}

/// Polls in a row an app must be bad before it is announced (updates restart apps for a moment).
const BAD_POLLS: u32 = 2;

/// The app problem is told (after [`BAD_POLLS`] bad rounds in a row) or its recovery.
fn app_verdict(state: &State, watch: &mut AppWatch, id: &str, title: &str, problem: Option<String>) {
    let key = format!("app:{id}");
    match problem {
        Some(why) => {
            let n = watch.bad_polls.entry(id.to_string()).or_insert(0);
            *n += 1;
            if *n >= BAD_POLLS {
                let m = msg(
                    Level::Failed,
                    format!("{title} {why}"),
                    vec!["Open Hearth to see its log and restart it.".into()],
                    link(state, &format!("/apps/{id}")),
                );
                state.notifier.raise("app_unhealthy", &key, "", 0, m);
            }
        }
        None => {
            watch.bad_polls.remove(id);
            let m = msg(
                Level::Ok,
                format!("{title} is healthy again"),
                vec![],
                link(state, &format!("/apps/{id}")),
            );
            state.notifier.resolve("app_unhealthy", &key, title, Some(m));
        }
    }
}

async fn check_apps(state: &State, watch: &mut AppWatch, fake: Option<&Fake>) {
    if let Some(f) = fake {
        for (id, why) in &f.apps {
            app_verdict(state, watch, id, id, Some(why.clone()));
        }
        for key in state.notifier.active_keys("app:") {
            let id = key.trim_start_matches("app:").to_string();
            if !f.apps.contains_key(&id) {
                app_verdict(state, watch, &id, &id, None);
            }
        }
        return;
    }
    let (apps, warnings) = super::apps::list(state).await;
    if apps.is_empty() && !warnings.is_empty() {
        return; // Docker didn't answer: that tells nothing about the apps.
    }
    let busy: Vec<String> = state
        .jobs
        .list()
        .into_iter()
        .filter(|j| j.status == JobStatus::Running)
        .map(|j| j.app)
        .collect();
    let mut seen = Vec::new();
    for d in apps {
        let a = d.summary;
        seen.push(a.id.clone());
        if busy.contains(&a.id) {
            watch.bad_polls.remove(&a.id);
            continue;
        }
        let restarts: u64 = a.containers.iter().filter_map(|c| c.restart_count).sum();
        let jump = watch
            .restarts
            .insert(a.id.clone(), restarts)
            .is_some_and(|prev| restarts >= prev + 3);
        let desired = state.with_db(|db| db.desired(&a.id)).ok().flatten();
        let problem = app_problem(&a, desired == Some(super::db::Desired::Running), jump).map(str::to_string);
        app_verdict(state, watch, &a.id, &a.title, problem);
    }
    // Apps that were removed can't recover: forget them quietly.
    for key in state.notifier.active_keys("app:") {
        if !seen.iter().any(|id| format!("app:{id}") == key) {
            state.notifier.resolve("app_unhealthy", &key, "", None);
        }
    }
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

async fn check_disks(state: &State, fake: Option<&Fake>) {
    // (mount, percent used, bytes free)
    let disks: Vec<(String, u64, u64)> = match fake {
        Some(f) => f
            .disks
            .iter()
            .map(|(m, p)| (m.clone(), *p, 100u64.saturating_sub(*p) * 1_000_000_000))
            .collect(),
        None => super::stats::collect()
            .await
            .disks
            .into_iter()
            .filter(|d| d.total_bytes > 0)
            .map(|d| {
                let used = d.total_bytes.saturating_sub(d.available_bytes);
                (d.mount, used * 100 / d.total_bytes, d.available_bytes)
            })
            .collect(),
    };
    for (mount, pct, free) in disks {
        let key = format!("disk:{mount}");
        match disk_action(pct, state.notifier.is_active(&key)) {
            DiskAction::Raise => {
                let m = msg(
                    Level::Warn,
                    "Disk nearly full",
                    vec![
                        format!("{mount} is {pct}% full, {} free.", gb(free)),
                        "Free some space, or remove old images in Hearth.".into(),
                    ],
                    link(state, "/system"),
                );
                state.notifier.raise("disk_full", &key, "", 0, m);
            }
            DiskAction::Resolve => {
                let m = msg(
                    Level::Ok,
                    "Disk space is back to normal",
                    vec![format!("{mount} is {pct}% full.")],
                    None,
                );
                state
                    .notifier
                    .resolve("disk_full", &key, &format!("Disk {mount}"), Some(m));
            }
            DiskAction::Nothing => {}
        }
    }
}

fn check_reboot(state: &State, fake: Option<&Fake>) {
    let (needed, reason) = match fake {
        Some(f) => (f.reboot, "A new kernel is installed.".to_string()),
        None => {
            let r = state.system.get().reboot;
            (
                r.needed,
                r.reasons.first().map(|s| short(s, 140)).unwrap_or_default(),
            )
        }
    };
    if needed {
        let m = msg(
            Level::Warn,
            "A reboot is needed",
            vec![reason, "Hearth never reboots by itself: pick a good time.".into()],
            link(state, "/system"),
        );
        // Once per pending reboot; a reminder after a week if it is still pending.
        state.notifier.raise("reboot_pending", "reboot", "", 7 * 86400, m);
    } else {
        state.notifier.resolve("reboot_pending", "reboot", "", None);
    }
}

fn check_certs(state: &State, fake: Option<&Fake>) {
    let now = super::db::now();
    let certs: Vec<(String, i64)> = match fake {
        Some(f) => f.certs.iter().map(|(n, d)| (n.clone(), *d)).collect(),
        None => super::domain::status(state)
            .certificates
            .into_iter()
            .map(|c| (c.name, (c.expires_at - now) / 86400))
            .collect(),
    };
    for (name, days) in certs {
        let key = format!("cert:{name}");
        if days < 14 {
            let m = msg(
                Level::Warn,
                format!("Certificate for {name} expires in {} days", days.max(0)),
                vec!["Automatic renewal isn't working. Open Settings → HTTPS and press Renew now.".into()],
                link(state, "/settings#https"),
            );
            state.notifier.raise("cert_expiring", &key, "", 0, m);
        } else {
            let m = msg(
                Level::Ok,
                format!("Certificate for {name} was renewed"),
                vec![],
                None,
            );
            state
                .notifier
                .resolve("cert_expiring", &key, &format!("Certificate for {name}"), Some(m));
        }
    }
}

/// Rounds in a row the clock must be off before it is announced (it needs a few minutes after boot).
const CLOCK_BAD_ROUNDS: u32 = 5;

async fn check_clock(state: &State, watch: &mut AppWatch, fake: Option<&Fake>) {
    let clock = match fake {
        Some(f) => Some(super::doctor::ClockState {
            synced: !f.clock_unsynced,
            ntp_on: true,
        }),
        None => super::doctor::clock_state().await,
    };
    // Unknown (the clock service didn't answer) says nothing either way.
    let Some(c) = clock else { return };
    if c.synced {
        watch.clock_bad = 0;
        let m = msg(
            Level::Ok,
            "The clock is right again",
            vec![],
            link(state, "/system?tab=doctor"),
        );
        state
            .notifier
            .resolve("clock_unsynced", "clock", "The clock", Some(m));
        return;
    }
    watch.clock_bad += 1;
    if watch.clock_bad >= CLOCK_BAD_ROUNDS {
        let why = if c.ntp_on {
            "Network time is on but the clock isn't synchronised."
        } else {
            "Network time is switched off, so the clock can drift."
        };
        let m = msg(
            Level::Warn,
            "The clock isn't kept right",
            vec![
                why.into(),
                "A wrong clock breaks HTTPS certificates and backup dates.".into(),
            ],
            link(state, "/system?tab=doctor"),
        );
        state.notifier.raise("clock_unsynced", "clock", "", 0, m);
    }
}

/// Titles of apps with an update waiting, and the ids and number of security fixes of system updates.
async fn waiting_updates(state: &State) -> (Vec<String>, Vec<String>, usize) {
    let (apps, _) = super::apps::list(state).await;
    let mut names: Vec<String> = apps
        .iter()
        .filter(|d| {
            d.summary
                .images
                .iter()
                .any(|i| i.latest.as_ref().is_some_and(|l| l.update_available))
        })
        .map(|d| d.summary.title.clone())
        .collect();
    names.sort();
    let sys = state.system.get().updates;
    let security = sys.iter().filter(|u| u.security).count();
    let mut ids: Vec<String> = sys.iter().map(|u| u.id.clone()).collect();
    ids.sort();
    (names, ids, security)
}

/// What the digest and the "updates are waiting" message say about updates, from [`waiting_updates`].
pub(super) async fn update_lines(state: &State) -> (usize, Vec<String>) {
    let (names, ids, security) = waiting_updates(state).await;
    (names.len() + ids.len(), update_text(&names, ids.len(), security))
}

fn update_text(names: &[String], system: usize, security: usize) -> Vec<String> {
    let mut lines = Vec::new();
    if !names.is_empty() {
        let shown: Vec<&str> = names.iter().take(6).map(String::as_str).collect();
        let more = names.len().saturating_sub(6);
        lines.push(format!(
            "Apps: {}{}",
            shown.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        ));
    }
    if system > 0 {
        lines.push(format!("System: {system} package(s), {security} security"));
    }
    lines
}

async fn check_updates(state: &State, fake: Option<&Fake>) {
    let (mut names, ids, security) = match fake {
        Some(f) => {
            let mut n = f.update_apps.clone();
            n.sort();
            (n, (0..f.update_system).map(|i| format!("fake-{i}")).collect(), 0)
        }
        None => waiting_updates(state).await,
    };
    names.sort();
    if names.is_empty() && ids.is_empty() {
        state.notifier.resolve("updates_available", "updates", "", None);
        return;
    }
    let fingerprint = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(names.join("\n"));
        h.update("\u{0}");
        h.update(ids.join("\n"));
        hex::encode(&h.finalize()[..8])
    };
    let mut lines = update_text(&names, ids.len(), security);
    lines.push("Open Hearth → Updates to review them.".into());
    let m = msg(
        Level::Info,
        format!("{} update(s) waiting", names.len() + ids.len()),
        lines,
        link(state, "/"),
    );
    state
        .notifier
        .raise("updates_available", "updates", &fingerprint, 86400, m);
}

// ----- API -----

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

fn ok<T: Serialize>(data: T) -> ApiResult<T> {
    Ok(Json(Envelope::success(data)))
}

pub fn routes() -> Router<State> {
    Router::new()
        .route("/v1/notify/events", get(list))
        .route("/v1/notify/events/{id}", put(set))
        .route("/v1/notify/events/sample", post(sample))
}

#[derive(Serialize)]
struct EventInfo {
    id: &'static str,
    label: &'static str,
    description: &'static str,
    enabled: bool,
    default_on: bool,
}

fn infos(n: &Notifier) -> Vec<EventInfo> {
    EVENTS
        .iter()
        .map(|e| EventInfo {
            id: e.id,
            label: e.label,
            description: e.description,
            enabled: n.is_enabled(e.id),
            default_on: e.default_on,
        })
        .collect()
}

async fn list(AxState(st): AxState<State>, p: Principal) -> ApiResult<Vec<EventInfo>> {
    p.require(scopes::ADMIN)?;
    ok(infos(&st.notifier))
}

#[derive(Deserialize)]
struct SetBody {
    enabled: bool,
}

async fn set(
    AxState(st): AxState<State>,
    p: Principal,
    AxPath(id): AxPath<String>,
    Json(b): Json<SetBody>,
) -> ApiResult<Vec<EventInfo>> {
    p.require(scopes::ADMIN)?;
    if def(&id).is_none() {
        let known: Vec<&str> = EVENTS.iter().map(|e| e.id).collect();
        return Err(Error::Usage(format!("unknown event '{id}' (known: {})", known.join(", "))).into());
    }
    st.notifier.set_enabled(&id, b.enabled).map_err(Error::Other)?;
    tracing::info!(event = %id, enabled = b.enabled, by = %p.actor(), "notification event switched");
    ok(infos(&st.notifier))
}

#[derive(Deserialize)]
struct SampleBody {
    ids: Vec<String>,
}

fn sample_message(id: &str, host: &str) -> Message {
    let (level, title, line) = match id {
        "updates_available" => (
            Level::Info,
            "Sample: 2 update(s) waiting",
            "Apps: Jellyfin, Immich",
        ),
        "update_applied" => (
            Level::Ok,
            "Sample: Jellyfin was updated",
            "Open Hearth to check that it works.",
        ),
        "update_failed" => (
            Level::Failed,
            "Sample: Update of Jellyfin failed",
            "The new version didn't start.",
        ),
        "app_unhealthy" => (
            Level::Failed,
            "Sample: Jellyfin reports unhealthy",
            "Open Hearth to see its log.",
        ),
        "disk_full" => (Level::Warn, "Sample: Disk nearly full", "/ is 91% full."),
        "backup_failed" => (
            Level::Failed,
            "Sample: Backup of Jellyfin failed",
            "Open Hearth to try again.",
        ),
        "reboot_pending" => (
            Level::Warn,
            "Sample: A reboot is needed",
            "A new kernel is installed.",
        ),
        "clock_unsynced" => (
            Level::Warn,
            "Sample: The clock isn't kept right",
            "Network time is switched off.",
        ),
        "cleanup_done" => (
            Level::Ok,
            "Sample: Cleanup freed about 7.4 GB",
            "Removed 5 old Docker image(s).",
        ),
        _ => (
            Level::Warn,
            "Sample: Certificate expires in 5 days",
            "Renewal isn't working.",
        ),
    };
    msg(
        level,
        title,
        vec![line.to_string(), format!("(sample from {host})")],
        None,
    )
}

/// Queues sample messages through the real pipeline (batching included), ignoring the on/off switches.
async fn sample(AxState(st): AxState<State>, p: Principal, Json(b): Json<SampleBody>) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    if !notify::is_configured(&st.state_dir) {
        return Err(Error::Usage("set up the Telegram channel first".into()).into());
    }
    if b.ids.is_empty() || b.ids.len() > EVENTS.len() {
        return Err(Error::Usage(format!("give 1 to {} event ids", EVENTS.len())).into());
    }
    if let Some(bad) = b.ids.iter().find(|i| def(i).is_none()) {
        return Err(Error::Usage(format!("unknown event '{bad}'")).into());
    }
    let mut q = st.notifier.queue.lock().unwrap_or_else(|p| p.into_inner());
    for id in &b.ids {
        q.push(Item {
            msg: sample_message(id, &st.hostname),
            key: None,
            urgent: is_urgent_event(id),
            standalone: false,
        });
    }
    ok(json!({ "queued": b.ids.len(), "sent_within_secs": st.notifier.flush_secs }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hearth_core::model::{AppKind, ManagedBy};

    fn m(level: Level, title: &str, line: &str) -> Message {
        msg(level, title, vec![line.into()], None)
    }

    fn notifier(configured: bool) -> (tempfile::TempDir, Notifier) {
        let t = tempfile::tempdir().expect("tempdir");
        if configured {
            std::fs::create_dir_all(t.path().join("notify")).expect("dir");
            std::fs::write(t.path().join("notify/telegram.json"), "{}").expect("write");
        }
        let n = Notifier::new(t.path());
        (t, n)
    }

    #[test]
    fn a_problem_is_told_once_and_its_recovery_once() {
        let mut a = Active::new();
        assert!(raise_decision(&mut a, "app:x", "", 100, 0));
        assert!(!raise_decision(&mut a, "app:x", "", 160, 0));
        assert!(!raise_decision(&mut a, "app:x", "", 99_999, 0));
        assert!(resolve_decision(&mut a, "app:x"));
        assert!(!resolve_decision(&mut a, "app:x"), "no second recovery message");
        assert!(
            raise_decision(&mut a, "app:x", "", 200, 0),
            "a new problem is told again"
        );
    }

    #[test]
    fn a_digest_repeats_only_when_it_changed_and_a_day_has_passed() {
        let mut a = Active::new();
        assert!(raise_decision(&mut a, "updates", "a", 0, 86400));
        assert!(
            !raise_decision(&mut a, "updates", "a", 90_000, 86400),
            "same list"
        );
        assert!(
            !raise_decision(&mut a, "updates", "b", 3600, 86400),
            "changed but too soon"
        );
        assert!(
            raise_decision(&mut a, "updates", "b", 90_000, 86400),
            "changed and a day later"
        );
        assert!(!raise_decision(&mut a, "updates", "b", 91_000, 86400));
    }

    #[test]
    fn disks_have_a_gap_between_alarm_and_all_clear() {
        assert_eq!(disk_action(89, false), DiskAction::Nothing);
        assert_eq!(disk_action(90, false), DiskAction::Raise);
        assert_eq!(disk_action(95, true), DiskAction::Nothing);
        assert_eq!(disk_action(87, true), DiskAction::Nothing, "still in the gap");
        assert_eq!(disk_action(84, true), DiskAction::Resolve);
        assert_eq!(disk_action(50, false), DiskAction::Nothing);
    }

    #[test]
    fn a_burst_becomes_one_message_and_duplicates_vanish() {
        let one = combine(vec![m(Level::Info, "A", "x"), m(Level::Info, "A", "x")], "jarvis").expect("one");
        assert_eq!(
            one.title, "A",
            "identical messages merge, a lone one is sent as it is"
        );

        let many: Vec<Message> = (0..11)
            .map(|i| {
                m(
                    if i == 3 { Level::Failed } else { Level::Info },
                    &format!("T{i}"),
                    "line",
                )
            })
            .collect();
        let c = combine(many, "jarvis").expect("combined");
        assert_eq!(c.title, "11 notifications from jarvis");
        assert_eq!(c.level, Level::Failed, "the worst level wins");
        assert_eq!(c.lines.len(), COMBINED_LINES + 1);
        assert!(c.lines.last().is_some_and(|l| l.contains("and 3 more")));
        assert!(combine(vec![], "jarvis").is_none());
    }

    #[test]
    fn at_most_twenty_messages_an_hour() {
        let (_t, n) = notifier(true);
        for i in 0..HOURLY_CAP {
            assert!(n.allow(1000 + i as i64));
        }
        assert!(!n.allow(2000), "the 21st within the hour is dropped");
        assert!(n.allow(1000 + 3600), "an hour later there is room again");
    }

    #[test]
    fn nothing_is_queued_without_a_channel_or_when_the_event_is_off() {
        let (_t, n) = notifier(false);
        n.emit("update_failed", m(Level::Failed, "x", "y"));
        n.raise("app_unhealthy", "app:a", "", 0, m(Level::Failed, "x", "y"));
        assert!(n.drain().is_empty());
        assert!(
            !n.is_active("app:a"),
            "an unannounced problem isn't recorded as told"
        );

        let (_t, n) = notifier(true);
        n.set_enabled("update_failed", false).expect("set");
        n.emit("update_failed", m(Level::Failed, "x", "y"));
        assert!(n.drain().is_empty());
        n.emit("backup_failed", m(Level::Failed, "x", "y"));
        assert_eq!(n.drain().len(), 1, "defaults are on");
    }

    #[test]
    fn raise_and_resolve_queue_one_message_each_and_survive_a_restart() {
        let (t, n) = notifier(true);
        n.raise("app_unhealthy", "app:a", "", 0, m(Level::Failed, "A down", ""));
        n.raise("app_unhealthy", "app:a", "", 0, m(Level::Failed, "A down", ""));
        assert_eq!(n.drain().len(), 1, "told once");

        // A new Notifier (the daemon restarted) still knows it was told.
        let n2 = Notifier::new(t.path());
        n2.raise("app_unhealthy", "app:a", "", 0, m(Level::Failed, "A down", ""));
        assert!(n2.drain().is_empty());
        n2.resolve(
            "app_unhealthy",
            "app:a",
            "A",
            Some(m(Level::Ok, "A is healthy again", "")),
        );
        n2.resolve(
            "app_unhealthy",
            "app:a",
            "A",
            Some(m(Level::Ok, "A is healthy again", "")),
        );
        let out = n2.drain();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "A is healthy again");
    }

    #[test]
    fn quiet_resolve_sends_nothing() {
        let (_t, n) = notifier(true);
        n.raise("reboot_pending", "reboot", "", 0, m(Level::Warn, "reboot", ""));
        n.drain();
        n.resolve("reboot_pending", "reboot", "", None);
        assert!(n.drain().is_empty());
        assert!(!n.is_active("reboot"));
    }

    fn job(kind: &str, status: JobStatus, error: Option<&str>) -> Job {
        Job {
            id: "j".into(),
            kind: kind.into(),
            app: "jellyfin".into(),
            status,
            started_at: 0,
            finished_at: Some(1),
            events: vec![],
            events_from: 0,
            result: None,
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn finished_jobs_map_to_events() {
        let ev = |j: Job| job_message(&j).map(|(e, l, t, _)| (e, l, t));
        assert_eq!(
            ev(job("update", JobStatus::Succeeded, None)),
            Some(("update_applied", Level::Ok, "jellyfin was updated".into()))
        );
        assert_eq!(
            ev(job("update", JobStatus::RolledBack, Some("x"))).map(|e| (e.0, e.1)),
            Some(("update_failed", Level::Warn))
        );
        assert_eq!(
            ev(job("update", JobStatus::RollbackFailed, None)).map(|e| (e.0, e.1)),
            Some(("update_failed", Level::Failed))
        );
        assert_eq!(
            ev(job("system-upgrade", JobStatus::Failed, None)).map(|e| e.0),
            Some("update_failed")
        );
        assert_eq!(
            ev(job("backup", JobStatus::Failed, None)).map(|e| e.0),
            Some("backup_failed")
        );
        assert_eq!(ev(job("backup", JobStatus::Succeeded, None)), None);
        assert_eq!(ev(job("restart", JobStatus::Failed, None)), None);
    }

    #[test]
    fn job_errors_are_cut_to_one_short_line() {
        let long = format!(
            "first line {}\nsecret second line PASSWORD=hunter2",
            "x".repeat(400)
        );
        let (_, _, _, lines) = job_message(&job("backup", JobStatus::Failed, Some(&long))).expect("message");
        assert!(lines[0].chars().count() <= 160);
        assert!(!lines.join("\n").contains("hunter2"));
    }

    fn app(state: AppState, health: Option<&str>) -> AppSummary {
        AppSummary {
            id: "a".into(),
            title: "A".into(),
            kind: AppKind::default(),
            dashboard: true,
            managed_by: ManagedBy::Hearth,
            endpoint: None,
            unit: None,
            read_only: false,
            state,
            health: health.map(str::to_string),
            memory_bytes: None,
            web_url: None,
            https_port: None,
            https_subdomain: None,
            icon: None,
            containers: vec![],
            images: vec![],
        }
    }

    #[test]
    fn app_problems_are_found_but_stopped_apps_are_left_alone() {
        assert_eq!(
            app_problem(&app(AppState::Running, Some("unhealthy")), true, false),
            Some("reports unhealthy")
        );
        assert!(app_problem(&app(AppState::Unhealthy, None), false, false).is_some());
        assert!(
            app_problem(&app(AppState::Running, None), true, true).is_some(),
            "restart loop"
        );
        assert!(
            app_problem(&app(AppState::Stopped, None), true, false).is_some(),
            "should run but doesn't"
        );
        assert_eq!(
            app_problem(&app(AppState::Stopped, None), false, false),
            None,
            "stopped on purpose"
        );
        assert_eq!(
            app_problem(&app(AppState::Running, Some("healthy")), true, false),
            None
        );
    }

    // ----- quiet hours: what is held, what goes through -----

    fn item(level: Level, title: &str, urgent: bool) -> Item {
        Item {
            msg: m(level, title, "detail"),
            key: None,
            urgent,
            standalone: false,
        }
    }

    fn titles(v: &[Message]) -> Vec<String> {
        v.iter().map(|m| m.title.clone()).collect()
    }

    #[test]
    fn during_quiet_hours_only_urgent_messages_go_out_and_the_rest_is_held() {
        let queued = vec![
            item(Level::Info, "3 update(s) waiting", false),
            item(Level::Failed, "Backup of Jellyfin failed", true),
            item(Level::Ok, "Jellyfin is healthy again", false),
        ];
        let (send, held) = plan(true, false, queued, vec![], "jarvis");
        assert_eq!(titles(&send), ["Backup of Jellyfin failed"]);
        assert!(!send[0].silent, "loud unless asked");
        assert_eq!(held.len(), 2);
    }

    #[test]
    fn urgent_messages_can_be_made_silent_during_quiet_hours_only() {
        let urgent = || vec![item(Level::Failed, "Update failed", true)];
        let (quiet, _) = plan(true, true, urgent(), vec![], "jarvis");
        assert!(quiet[0].silent);
        let (day, _) = plan(false, true, urgent(), vec![], "jarvis");
        assert!(!day[0].silent, "outside quiet hours the setting does nothing");
    }

    #[test]
    fn when_quiet_hours_end_the_held_messages_arrive_as_one() {
        let (_, held) = plan(
            true,
            false,
            vec![
                item(Level::Info, "3 update(s) waiting", false),
                item(Level::Warn, "A reboot is needed", false),
            ],
            vec![],
            "jarvis",
        );
        let (send, left) = plan(
            false,
            false,
            vec![item(Level::Info, "Jellyfin was updated", false)],
            held,
            "jarvis",
        );
        assert!(left.is_empty());
        assert_eq!(send.len(), 1);
        assert_eq!(send[0].title, "While you were away: 3 notifications from jarvis");
        assert_eq!(send[0].lines.len(), 3);
    }

    #[test]
    fn one_held_message_keeps_its_own_title_after_the_prefix() {
        let (_, held) = plan(
            true,
            false,
            vec![item(Level::Warn, "A reboot is needed", false)],
            vec![],
            "jarvis",
        );
        let (send, _) = plan(false, false, vec![], held, "jarvis");
        assert_eq!(titles(&send), ["While you were away: A reboot is needed"]);
    }

    #[test]
    fn an_urgent_message_just_after_quiet_hours_is_not_mixed_into_the_morning_summary() {
        let (_, held) = plan(
            true,
            false,
            vec![item(Level::Info, "Updates", false)],
            vec![],
            "jarvis",
        );
        let (send, _) = plan(
            false,
            false,
            vec![item(Level::Failed, "Disk nearly full", true)],
            held,
            "jarvis",
        );
        assert_eq!(
            titles(&send),
            ["Disk nearly full", "While you were away: Updates"]
        );
    }

    #[test]
    fn without_quiet_hours_nothing_changes_and_nothing_is_held() {
        let (send, held) = plan(
            false,
            false,
            vec![item(Level::Info, "A", false), item(Level::Failed, "B", true)],
            vec![],
            "jarvis",
        );
        assert!(held.is_empty());
        assert_eq!(send.len(), 1);
        assert_eq!(send[0].title, "2 notifications from jarvis");
    }

    #[test]
    fn the_digest_is_never_combined_and_send_now_skips_quiet_hours() {
        let digest = |urgent| Item {
            standalone: true,
            ..item(Level::Info, "Weekly report for jarvis", urgent)
        };
        // Scheduled digest during quiet hours: held, then sent on its own after the summary.
        let (send, held) = plan(
            true,
            false,
            vec![digest(false), item(Level::Info, "Updates", false)],
            vec![],
            "jarvis",
        );
        assert!(send.is_empty());
        let (send, _) = plan(false, false, vec![], held, "jarvis");
        assert_eq!(
            titles(&send),
            ["While you were away: Updates", "Weekly report for jarvis"]
        );
        // "Send one now": goes out in quiet hours.
        let (send, held) = plan(true, false, vec![digest(true)], vec![], "jarvis");
        assert_eq!(titles(&send), ["Weekly report for jarvis"]);
        assert!(held.is_empty());
    }

    #[test]
    fn the_held_list_has_a_limit() {
        let many: Vec<Item> = (0..HELD_MAX + 20)
            .map(|i| item(Level::Info, &format!("m{i}"), false))
            .collect();
        let (_, held) = plan(true, false, many, vec![], "jarvis");
        assert_eq!(held.len(), HELD_MAX);
        assert_eq!(held[0].msg.title, "m20", "the oldest go first");
    }

    #[test]
    fn urgent_events_are_the_ones_agreed() {
        for id in ["update_failed", "app_unhealthy", "backup_failed", "disk_full"] {
            assert!(is_urgent_event(id), "{id}");
        }
        for id in [
            "updates_available",
            "update_applied",
            "reboot_pending",
            "cert_expiring",
        ] {
            assert!(!is_urgent_event(id), "{id}");
        }
        assert!(URGENT_EVENTS.iter().all(|e| def(e).is_some()));
    }

    #[test]
    fn a_urgent_event_is_marked_urgent_when_queued_and_recoveries_never_are() {
        let (_t, n) = notifier(true);
        n.emit("backup_failed", m(Level::Failed, "x", "y"));
        n.raise("app_unhealthy", "app:a", "", 0, m(Level::Failed, "x", "y"));
        n.raise("cert_expiring", "cert:a", "", 0, m(Level::Warn, "x", "y"));
        n.resolve(
            "app_unhealthy",
            "app:a",
            "A",
            Some(m(Level::Ok, "A is healthy again", "")),
        );
        let flags: Vec<bool> = n.drain_items().iter().map(|i| i.urgent).collect();
        assert_eq!(flags, [true, true, false, false]);
    }

    #[test]
    fn held_messages_survive_a_restart() {
        let (t, n) = notifier(true);
        n.raise(
            "cert_expiring",
            "cert:a",
            "",
            0,
            m(Level::Warn, "Certificate expires", "soon"),
        );
        assert!(n.plan_round(true, false, "jarvis").is_empty(), "held, not sent");
        assert_eq!(n.held_count(), 1);
        let again = Notifier::new(t.path());
        assert_eq!(again.held_count(), 1);
        let out = again.plan_round(false, false, "jarvis");
        assert_eq!(titles(&out), ["While you were away: Certificate expires"]);
        assert_eq!(again.held_count(), 0);
        assert!(
            !t.path().join("notify").join("held.json").exists(),
            "nothing left on disk"
        );
    }

    #[test]
    fn a_problem_that_came_and_went_during_quiet_hours_becomes_one_line() {
        let (_t, n) = notifier(true);
        n.raise(
            "cert_expiring",
            "cert:a",
            "",
            0,
            m(Level::Warn, "Certificate for a expires in 5 days", "x"),
        );
        assert!(n.plan_round(true, false, "jarvis").is_empty());
        n.resolve(
            "cert_expiring",
            "cert:a",
            "Certificate for a",
            Some(m(Level::Ok, "Certificate for a was renewed", "")),
        );
        assert_eq!(n.held_count(), 0, "the announcement is cancelled");
        assert!(
            n.plan_round(true, false, "jarvis").is_empty(),
            "the one line waits too"
        );
        assert_eq!(n.held_count(), 1);
        let out = n.plan_round(false, false, "jarvis");
        assert_eq!(
            titles(&out),
            ["While you were away: Certificate for a had a problem and recovered"]
        );
        assert_eq!(out[0].level, Level::Ok);
    }

    #[test]
    fn a_held_problem_that_resolves_without_a_recovery_message_is_dropped_silently() {
        let (_t, n) = notifier(true);
        n.raise(
            "reboot_pending",
            "reboot",
            "",
            0,
            m(Level::Warn, "A reboot is needed", "x"),
        );
        assert!(n.plan_round(true, false, "jarvis").is_empty());
        n.resolve("reboot_pending", "reboot", "", None);
        assert_eq!(n.held_count(), 0);
        assert!(
            n.plan_round(false, false, "jarvis").is_empty(),
            "nothing to say in the morning"
        );
    }

    #[test]
    fn a_problem_told_before_quiet_hours_still_gets_its_recovery_message() {
        let (_t, n) = notifier(true);
        n.raise(
            "app_unhealthy",
            "app:a",
            "",
            0,
            m(Level::Failed, "A is unhealthy", "x"),
        );
        assert_eq!(
            n.plan_round(false, false, "jarvis").len(),
            1,
            "told at once (not quiet yet)"
        );
        n.resolve(
            "app_unhealthy",
            "app:a",
            "A",
            Some(m(Level::Ok, "A is healthy again", "")),
        );
        // Quiet now: the recovery waits, and is not turned into "had a problem" (nothing was cancelled).
        assert!(n.plan_round(true, false, "jarvis").is_empty());
        let out = n.plan_round(false, false, "jarvis");
        assert_eq!(titles(&out), ["While you were away: A is healthy again"]);
    }

    #[test]
    fn the_fake_monitor_file_is_ignored_unless_switched_on() {
        let f: Fake = serde_json::from_str(r#"{"disks":{"/":95}}"#).expect("json");
        assert!(!f.on);
        let f: Fake =
            serde_json::from_str(r#"{"on":true,"apps":{"jellyfin":"reports unhealthy"},"reboot":true}"#)
                .expect("json");
        assert!(f.on && f.reboot && f.apps.contains_key("jellyfin"));
    }
}
