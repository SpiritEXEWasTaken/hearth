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

struct Pending {
    msg: Message,
}

pub struct Notifier {
    dir: PathBuf,
    queue: Mutex<Vec<Pending>>,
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
        let flush_secs = std::env::var("HEARTH_NOTIFY_FLUSH_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| (1..=600).contains(n))
            .unwrap_or(15);
        Notifier {
            dir,
            queue: Mutex::default(),
            active: Mutex::new(active),
            sent: Mutex::default(),
            flush_secs,
        }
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

    /// Queues a one-off message (something happened).
    pub fn emit(&self, event: &str, msg: Message) {
        if !self.wanted(event) {
            return;
        }
        self.queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(Pending { msg });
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
            self.queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(Pending { msg });
        }
    }

    /// The problem is gone. Sends `recovery` if it had been told (and the event is still on).
    pub fn resolve(&self, event: &str, key: &str, recovery: Option<Message>) {
        let was = {
            let mut a = self.active.lock().unwrap_or_else(|p| p.into_inner());
            let was = resolve_decision(&mut a, key);
            if was {
                self.save_active(&a);
            }
            was
        };
        if let (true, Some(msg)) = (was, recovery)
            && self.wanted(event)
        {
            self.queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(Pending { msg });
        }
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

    fn drain(&self) -> Vec<Message> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(|p| p.into_inner()))
            .into_iter()
            .map(|p| p.msg)
            .collect()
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
    let mut unique: Vec<Message> = Vec::new();
    for m in msgs {
        if !unique.iter().any(|u| u.title == m.title && u.lines == m.lines) {
            unique.push(m);
        }
    }
    if unique.len() <= 1 {
        return unique.pop();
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
        title: format!("{} notifications from {host}", unique.len()),
        lines,
        silent: unique.iter().all(|m| m.silent),
        link: unique.iter().find_map(|m| m.link.clone()),
    })
}

/// The first line of `text`, at most `max` characters.
fn short(text: &str, max: usize) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max {
        first.to_string()
    } else {
        first.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// Sends what has been queued, every few seconds. Failures are logged and shown in Settings.
pub async fn dispatcher(state: State) {
    let every = Duration::from_secs(state.notifier.flush_secs);
    loop {
        tokio::time::sleep(every).await;
        let queued = state.notifier.drain();
        if queued.is_empty() {
            continue;
        }
        let Some(msg) = combine(queued, &state.hostname) else {
            continue;
        };
        if !state.notifier.allow(super::db::now()) {
            tracing::warn!("notification dropped: more than {HOURLY_CAP} an hour");
            continue;
        }
        if let Err(e) = notify::send(&state, &msg).await {
            tracing::warn!("notification not delivered: {e}");
        }
    }
}

// ----- messages -----

/// A link to a Hearth page, when the server has a public address.
fn link(state: &State, path: &str) -> Option<String> {
    state.domain_base().map(|b| format!("https://{b}{path}"))
}

fn msg(level: Level, title: impl Into<String>, lines: Vec<String>, link: Option<String>) -> Message {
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

/// Looks at the server every minute and raises or resolves problems.
pub async fn monitor(state: State) {
    tokio::time::sleep(Duration::from_secs(90)).await;
    let mut watch = AppWatch::default();
    loop {
        if state.notifier.configured() {
            check_apps(&state, &mut watch).await;
            check_disks(&state).await;
            check_reboot(&state);
            check_certs(&state);
            check_updates(&state).await;
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

#[derive(Default)]
struct AppWatch {
    bad_polls: HashMap<String, u32>,
    restarts: HashMap<String, u64>,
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

async fn check_apps(state: &State, watch: &mut AppWatch) {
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
        let key = format!("app:{}", a.id);
        match app_problem(&a, desired == Some(super::db::Desired::Running), jump) {
            Some(why) => {
                let n = watch.bad_polls.entry(a.id.clone()).or_insert(0);
                *n += 1;
                if *n >= BAD_POLLS {
                    let m = msg(
                        Level::Failed,
                        format!("{} {why}", a.title),
                        vec!["Open Hearth to see its log and restart it.".into()],
                        link(state, &format!("/apps/{}", a.id)),
                    );
                    state.notifier.raise("app_unhealthy", &key, "", 0, m);
                }
            }
            None => {
                watch.bad_polls.remove(&a.id);
                let m = msg(
                    Level::Ok,
                    format!("{} is healthy again", a.title),
                    vec![],
                    link(state, &format!("/apps/{}", a.id)),
                );
                state.notifier.resolve("app_unhealthy", &key, Some(m));
            }
        }
    }
    // Apps that were removed can't recover: forget them quietly.
    for key in state.notifier.active_keys("app:") {
        if !seen.iter().any(|id| format!("app:{id}") == key) {
            state.notifier.resolve("app_unhealthy", &key, None);
        }
    }
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

async fn check_disks(state: &State) {
    let stats = super::stats::collect().await;
    for d in stats.disks {
        if d.total_bytes == 0 {
            continue;
        }
        let used = d.total_bytes.saturating_sub(d.available_bytes);
        let pct = used * 100 / d.total_bytes;
        let key = format!("disk:{}", d.mount);
        match disk_action(pct, state.notifier.is_active(&key)) {
            DiskAction::Raise => {
                let m = msg(
                    Level::Warn,
                    "Disk nearly full",
                    vec![
                        format!("{} is {pct}% full, {} free.", d.mount, gb(d.available_bytes)),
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
                    vec![format!("{} is {pct}% full.", d.mount)],
                    None,
                );
                state.notifier.resolve("disk_full", &key, Some(m));
            }
            DiskAction::Nothing => {}
        }
    }
}

fn check_reboot(state: &State) {
    let r = state.system.get().reboot;
    if r.needed {
        let m = msg(
            Level::Warn,
            "A reboot is needed",
            vec![
                r.reasons.first().map(|s| short(s, 140)).unwrap_or_default(),
                "Hearth never reboots by itself: pick a good time.".into(),
            ],
            link(state, "/system"),
        );
        // Once per pending reboot; a reminder after a week if it is still pending.
        state.notifier.raise("reboot_pending", "reboot", "", 7 * 86400, m);
    } else {
        state.notifier.resolve("reboot_pending", "reboot", None);
    }
}

fn check_certs(state: &State) {
    let now = super::db::now();
    for c in super::domain::status(state).certificates {
        let key = format!("cert:{}", c.name);
        let days = (c.expires_at - now) / 86400;
        if days < 14 {
            let m = msg(
                Level::Warn,
                format!("Certificate for {} expires in {} days", c.name, days.max(0)),
                vec!["Automatic renewal isn't working. Open Settings → HTTPS and press Renew now.".into()],
                link(state, "/settings#https"),
            );
            state.notifier.raise("cert_expiring", &key, "", 0, m);
        } else {
            let m = msg(
                Level::Ok,
                format!("Certificate for {} was renewed", c.name),
                vec![],
                None,
            );
            state.notifier.resolve("cert_expiring", &key, Some(m));
        }
    }
}

async fn check_updates(state: &State) {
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
    if names.is_empty() && sys.is_empty() {
        state.notifier.resolve("updates_available", "updates", None);
        return;
    }
    let mut ids: Vec<&str> = sys.iter().map(|u| u.id.as_str()).collect();
    ids.sort();
    let fingerprint = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(names.join("\n"));
        h.update("\u{0}");
        h.update(ids.join("\n"));
        hex::encode(&h.finalize()[..8])
    };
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
    if !sys.is_empty() {
        lines.push(format!("System: {} package(s), {security} security", sys.len()));
    }
    lines.push("Open Hearth → Updates to review them.".into());
    let m = msg(
        Level::Info,
        format!("{} update(s) waiting", names.len() + sys.len()),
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
        return Err(Error::Usage("give 1 to 8 event ids".into()).into());
    }
    if let Some(bad) = b.ids.iter().find(|i| def(i).is_none()) {
        return Err(Error::Usage(format!("unknown event '{bad}'")).into());
    }
    let mut q = st.notifier.queue.lock().unwrap_or_else(|p| p.into_inner());
    for id in &b.ids {
        q.push(Pending {
            msg: sample_message(id, &st.hostname),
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
            Some(m(Level::Ok, "A is healthy again", "")),
        );
        n2.resolve(
            "app_unhealthy",
            "app:a",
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
        n.resolve("reboot_pending", "reboot", None);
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
}
