//! The Doctor: common checks with a plain answer, and a safe Docker cleanup (with a preview, and an
//! optional weekly schedule).
//!
//! The checks only read: disk space (and how much Docker could give back), a pending reboot, jobs that
//! failed in the last 7 days, and whether the clock is kept right by NTP. The one fix is the cleanup:
//! old rollback images (beyond the retention setting), untagged unused images and, if asked, tagged images
//! no container uses. Images any container uses are never touched (Docker refuses it, and Hearth
//! doesn't try). Build cache is not touched: that needs more rights than Hearth gives its daemon.
//!
//! The schedule (`<state>/doctor/schedule.json`) is off by default.

use super::State;
use super::api::ApiError;
use super::api_changes::{image_entries, prune_targets};
use super::auth::Principal;
use super::jobs::JobError;
use super::notify::Level;
use super::notify_quiet::{day_name, fmt_hm, host_tz, last_due, parse_day, parse_hm};
use axum::routing::{get, post};
use axum::{Json, Router, extract::State as AxState};
use hearth_core::Error;
use hearth_core::model::{DiskStats, ImageEntry, JobRef, JobStatus, scopes};
use hearth_core::output::Envelope;
use hearth_core::proto::Request;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

// ----- the report -----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Problem,
    /// Hearth couldn't find out.
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub summary: String,
    /// What to do about it, in a sentence.
    pub hint: Option<String>,
    /// Things inside the check that can be dealt with one by one (the failed jobs).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<CheckItem>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CheckItem {
    pub id: String,
    pub text: String,
}

fn check(id: &str, title: &str, status: Status, summary: impl Into<String>, hint: Option<&str>) -> Check {
    Check {
        id: id.into(),
        title: title.into(),
        status,
        summary: summary.into(),
        hint: hint.map(str::to_string),
        items: Vec::new(),
    }
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

/// 85% is the notification's "back to normal" line and 90% its alarm: the Doctor agrees with them.
pub fn disk_status(percent_used: u64) -> Status {
    match percent_used {
        90.. => Status::Problem,
        85..=89 => Status::Warn,
        _ => Status::Ok,
    }
}

pub fn disk_checks(disks: &[DiskStats], reclaimable: u64) -> Vec<Check> {
    disks
        .iter()
        .filter(|d| d.total_bytes > 0)
        .map(|d| {
            let used = d.total_bytes.saturating_sub(d.available_bytes);
            let pct = used * 100 / d.total_bytes;
            let status = disk_status(pct);
            let hint = (status != Status::Ok).then(|| {
                if reclaimable > 0 {
                    format!("Cleaning up Docker images could free about {}.", gb(reclaimable))
                } else {
                    "Free some space: old backups, downloads or unused apps.".to_string()
                }
            });
            check(
                &format!("disk:{}", d.mount),
                &format!("Disk {}", d.mount),
                status,
                format!(
                    "{pct}% used, {} free of {}.",
                    gb(d.available_bytes),
                    gb(d.total_bytes)
                ),
                hint.as_deref(),
            )
        })
        .collect()
}

pub fn reboot_check(needed: bool, reason: Option<&str>) -> Check {
    if needed {
        check(
            "reboot",
            "Reboot",
            Status::Warn,
            reason.unwrap_or("System updates need a reboot.").to_string(),
            Some("Hearth never reboots by itself: pick a quiet moment."),
        )
    } else {
        check("reboot", "Reboot", Status::Ok, "No reboot is needed.", None)
    }
}

/// What the Doctor needs from a finished job.
pub struct JobFact {
    pub id: String,
    pub kind: String,
    pub app: String,
    pub status: String,
    pub started_at: i64,
}

impl JobFact {
    pub fn from_row(r: &super::db::JobRow) -> JobFact {
        JobFact {
            id: r.id.clone(),
            kind: r.kind.clone(),
            app: r.app.clone(),
            status: r.status.clone(),
            started_at: r.started_at,
        }
    }
}

/// Backups heal only by a later backup; everything that changes an app (install, apply, update, restart…)
/// heals by a later success of any of those, because the app has been managed fine since.
fn kind_class(kind: &str) -> &str {
    if kind == "backup" { "backup" } else { "change" }
}

/// Failed jobs since `since` that nothing has fixed: no later successful job of the same app and kind
/// class, and not marked as fixed by hand (`dismissed` holds job ids).
pub fn unresolved_failures<'a>(
    jobs: &'a [JobFact],
    since: i64,
    dismissed: &HashSet<String>,
) -> Vec<&'a JobFact> {
    jobs.iter()
        .filter(|j| !dismissed.contains(&j.id))
        .filter(|j| {
            j.started_at >= since && matches!(j.status.as_str(), "failed" | "rolled_back" | "rollback_failed")
        })
        .filter(|j| {
            !jobs.iter().any(|later| {
                later.status == "succeeded"
                    && later.app == j.app
                    && later.started_at > j.started_at
                    && kind_class(&later.kind) == kind_class(&j.kind)
            })
        })
        .collect()
}

/// Failed updates, backups and the like in the last 7 days.
pub fn failure_check(jobs: &[JobFact], now: i64, dismissed: &HashSet<String>) -> Check {
    let bad = unresolved_failures(jobs, now - 7 * 86_400, dismissed);
    if bad.is_empty() {
        return check(
            "failures",
            "Recent failures",
            Status::Ok,
            "No failed updates or backups this week that are still unfixed.",
            None,
        );
    }
    let worst = bad
        .iter()
        .any(|j| j.status == "rollback_failed" || j.kind == "backup");
    let list: Vec<String> = bad.iter().take(4).map(|j| failure_text(j)).collect();
    let more = bad.len().saturating_sub(4);
    let items: Vec<CheckItem> = bad
        .iter()
        .take(10)
        .map(|j| CheckItem {
            id: j.id.clone(),
            text: failure_text(j),
        })
        .collect();
    let mut c = check(
        "failures",
        "Recent failures",
        if worst { Status::Problem } else { Status::Warn },
        format!(
            "{} in the last 7 days: {}{}.",
            bad.len(),
            list.join("; "),
            if more > 0 {
                format!("; and {more} more")
            } else {
                String::new()
            }
        ),
        Some("Open the app and look at its log, then try again. Fixed it another way? Mark it as fixed."),
    );
    c.items = items;
    c
}

fn failure_text(j: &JobFact) -> String {
    let what = match j.status.as_str() {
        "rolled_back" => "rolled back",
        "rollback_failed" => "failed, and so did the rollback",
        _ => "failed",
    };
    format!("{} of {} {what}", j.kind, j.app)
}

/// What the clock service says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockState {
    /// NTP has set the clock.
    pub synced: bool,
    /// Time sync is switched on at all.
    pub ntp_on: bool,
}

pub fn clock_check(c: Option<ClockState>) -> Check {
    match c {
        None => check(
            "clock",
            "Clock",
            Status::Unknown,
            "Hearth couldn't ask the clock service.",
            Some("Check with `timedatectl` on the server."),
        ),
        Some(ClockState { synced: true, .. }) => check(
            "clock",
            "Clock",
            Status::Ok,
            "The clock is set by network time.",
            None,
        ),
        Some(ClockState { ntp_on: false, .. }) => check(
            "clock",
            "Clock",
            Status::Problem,
            "Network time is switched off, so the clock can drift.",
            Some(
                "Turn it on: `timedatectl set-ntp true`. A wrong clock breaks HTTPS certificates and backup dates.",
            ),
        ),
        Some(_) => check(
            "clock",
            "Clock",
            Status::Warn,
            "Network time is on but the clock isn't synchronised yet.",
            Some(
                "Normal for a few minutes after boot. If it stays, check the network or `timedatectl timesync-status`.",
            ),
        ),
    }
}

/// Reads the clock service over D-Bus (`org.freedesktop.timedate1`). `None` when it doesn't answer.
pub async fn clock_state() -> Option<ClockState> {
    let conn = zbus::Connection::system().await.ok()?;
    let p = zbus::Proxy::new(
        &conn,
        "org.freedesktop.timedate1",
        "/org/freedesktop/timedate1",
        "org.freedesktop.timedate1",
    )
    .await
    .ok()?;
    let synced: bool = p.get_property("NTPSynchronized").await.ok()?;
    let ntp_on: bool = p.get_property("NTP").await.unwrap_or(true);
    Some(ClockState { synced, ntp_on })
}

// ----- what a cleanup would remove -----

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Reclaim {
    pub name: String,
    pub description: String,
    pub bytes: u64,
}

/// The images a cleanup removes, with sizes. An image with several tags is counted once.
pub fn reclaim_plan(entries: &[ImageEntry], keep: usize, unused: bool) -> Vec<Reclaim> {
    let mut counted: HashSet<String> = HashSet::new();
    prune_targets(entries, keep, unused)
        .into_iter()
        .map(|(name, description)| {
            let entry = entries.iter().find(|e| e.id == name || e.tags.contains(&name));
            let bytes = entry
                .filter(|e| {
                    // The last tag to go frees the image: count its size once.
                    counted.insert(e.id.clone())
                })
                .map(|e| e.size_bytes)
                .unwrap_or(0);
            Reclaim {
                name,
                description,
                bytes,
            }
        })
        .collect()
}

pub fn reclaim_total(plan: &[Reclaim]) -> u64 {
    plan.iter().map(|r| r.bytes).sum()
}

// ----- failures marked as fixed -----

/// Most job ids remembered as "fixed by hand".
const DISMISSED_MAX: usize = 500;

pub fn load_dismissed(dir: &Path) -> HashSet<String> {
    std::fs::read_to_string(dir.join("fixed.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn save_dismissed(dir: &Path, ids: &HashSet<String>) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut list: Vec<&String> = ids.iter().collect();
    list.sort();
    let skip = list.len().saturating_sub(DISMISSED_MAX);
    let list: Vec<&String> = list.into_iter().skip(skip).collect();
    let path = dir.join("fixed.json");
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_string(&list).map_err(|e| e.to_string())?)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
}

/// The failed jobs marked as fixed by hand.
pub fn dismissed(st: &State) -> HashSet<String> {
    load_dismissed(&dir(st))
}

// ----- the schedule -----

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LastRun {
    pub at: i64,
    pub removed: u64,
    pub freed_bytes: u64,
    /// `schedule`, or who started it.
    pub by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CleanupSchedule {
    pub enabled: bool,
    pub day: String,
    pub time: String,
    /// Also remove tagged images no container uses.
    pub unused: bool,
    /// A moment before this doesn't count as missed.
    pub enabled_at: i64,
    pub last_run: Option<LastRun>,
}

impl Default for CleanupSchedule {
    fn default() -> Self {
        CleanupSchedule {
            enabled: false,
            day: "sun".into(),
            time: "03:30".into(),
            unused: false,
            enabled_at: 0,
            last_run: None,
        }
    }
}

fn dir(st: &State) -> std::path::PathBuf {
    st.state_dir.join("doctor")
}

pub fn load_schedule(dir: &Path) -> CleanupSchedule {
    std::fs::read_to_string(dir.join("schedule.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_schedule(dir: &Path, s: &CleanupSchedule) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join("schedule.json");
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(s).map_err(|e| e.to_string())?)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
}

/// A scheduled cleanup is wanted now: once per scheduled moment, never for one before it was switched on,
/// and not when the daemon was down for more than a day past it.
pub fn cleanup_due(s: &CleanupSchedule, now: i64, tz: &jiff::tz::TimeZone) -> bool {
    if !s.enabled {
        return false;
    }
    let (Ok(day), Ok(hm)) = (parse_day(&s.day), parse_hm(&s.time)) else {
        return false;
    };
    let last = s.last_run.as_ref().map(|l| l.at).unwrap_or(0);
    last_due(now, tz, day, hm).is_some_and(|due| due > last && due > s.enabled_at && now - due <= 24 * 3600)
}

/// Checked every half minute: starts the scheduled cleanup when it is due and nothing is being changed.
pub async fn scheduler(st: State) {
    tokio::time::sleep(Duration::from_secs(120)).await;
    loop {
        let s = load_schedule(&dir(&st));
        if cleanup_due(&s, super::db::now(), &host_tz()) && !changes_running(&st) {
            start_cleanup(&st, s.unused, "schedule");
            // Don't start it twice while the job runs: it records its own finish.
            let mut s2 = s.clone();
            s2.last_run = Some(LastRun {
                at: super::db::now(),
                by: "schedule".into(),
                ..s.last_run.clone().unwrap_or_default()
            });
            let _ = save_schedule(&dir(&st), &s2);
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

/// Is an install, update, backup or other change running? Then a cleanup waits.
fn changes_running(st: &State) -> bool {
    st.jobs.list().iter().any(|j| j.status == JobStatus::Running)
}

// ----- running a cleanup -----

fn start_cleanup(st: &State, unused: bool, by: &str) -> String {
    let st2 = st.clone();
    let by2 = by.to_string();
    st.jobs.start(st, "cleanup", "docker", by, move |job| async move {
        let keep = st2.with_db(|db| db.setting_u64("image_retention")) as usize;
        let entries = image_entries(&st2)
            .await
            .map_err(|e| JobError::failed(e.to_string()))?;
        let plan = reclaim_plan(&entries, keep, unused);
        let mut removed = 0u64;
        let mut freed = 0u64;
        for r in plan {
            match st2
                .helper
                .call(&Request::RemoveImage { name: r.name.clone() })
                .await
            {
                Ok(_) => {
                    removed += 1;
                    freed += r.bytes;
                    job.log(format!("removed {}", r.description));
                }
                Err(e) => job.log(format!("kept {}: {e}", r.description)),
            }
        }
        job.log(format!("freed about {}", gb(freed)));
        record_run(&st2, removed, freed, &by2);
        Ok::<Value, JobError>(json!({ "removed": removed, "freed_bytes": freed }))
    })
}

fn record_run(st: &State, removed: u64, freed: u64, by: &str) {
    let d = dir(st);
    let mut s = load_schedule(&d);
    s.last_run = Some(LastRun {
        at: super::db::now(),
        removed,
        freed_bytes: freed,
        by: by.to_string(),
    });
    if let Err(e) = save_schedule(&d, &s) {
        tracing::warn!("cleanup result not saved: {e}");
    }
    if removed > 0 {
        st.notifier.emit(
            "cleanup_done",
            super::notify_events::msg(
                Level::Ok,
                format!("Cleanup freed about {}", gb(freed)),
                vec![format!(
                    "Removed {removed} old Docker image(s) on {}.",
                    st.hostname
                )],
                super::notify_events::link(st, "/system?tab=doctor"),
            ),
        );
    }
    tracing::info!(removed, freed_bytes = freed, by, "docker cleanup finished");
}

/// "Cleanup: last run 3 days ago freed 2.1 GB", for the weekly digest. Nothing before the first run.
pub fn digest_line(st: &State, now: i64) -> Option<String> {
    let l = load_schedule(&dir(st)).last_run?;
    if l.at == 0 {
        return None;
    }
    let days = ((now - l.at).max(0)) / 86_400;
    Some(format!(
        "Cleanup: {} {}, removed {} image(s), freed about {}",
        if days == 0 {
            "today".to_string()
        } else {
            format!("{days} day(s) ago")
        },
        if l.by == "schedule" {
            "(scheduled)"
        } else {
            "(manual)"
        },
        l.removed,
        gb(l.freed_bytes)
    ))
}

// ----- API -----

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

fn ok<T: Serialize>(data: T) -> ApiResult<T> {
    Ok(Json(Envelope::success(data)))
}

pub fn routes() -> Router<State> {
    Router::new()
        .route("/v1/doctor", get(report))
        .route("/v1/doctor/cleanup", post(cleanup))
        .route("/v1/doctor/fixed", post(mark_fixed))
        .route("/v1/doctor/schedule", get(schedule_show).put(schedule_set))
}

#[derive(Serialize)]
struct ScheduleView {
    enabled: bool,
    day: String,
    time: String,
    unused: bool,
    next_local: Option<String>,
    last_run: Option<LastRun>,
}

fn schedule_view(st: &State) -> ScheduleView {
    let s = load_schedule(&dir(st));
    let tz = host_tz();
    let next = s
        .enabled
        .then(|| {
            let (day, hm) = (parse_day(&s.day).ok()?, parse_hm(&s.time).ok()?);
            super::notify_quiet::next_due(super::db::now(), &tz, day, hm)
        })
        .flatten()
        .and_then(|t| jiff::Timestamp::from_second(t).ok())
        .map(|t| t.to_zoned(tz.clone()).strftime("%a %Y-%m-%d %H:%M").to_string());
    ScheduleView {
        enabled: s.enabled,
        day: s.day,
        time: s.time,
        unused: s.unused,
        next_local: next,
        last_run: s.last_run,
    }
}

#[derive(Serialize)]
struct Report {
    checks: Vec<Check>,
    /// What a cleanup would remove right now.
    cleanup: CleanupView,
    schedule: ScheduleView,
}

#[derive(Serialize)]
struct CleanupView {
    items: Vec<Reclaim>,
    total_bytes: u64,
    /// Rollback images kept per app (setting `image_retention`).
    keep: u64,
}

async fn report(AxState(st): AxState<State>, p: Principal) -> ApiResult<Report> {
    p.require(scopes::READ)?;
    let keep = st.with_db(|db| db.setting_u64("image_retention"));
    let plan = match image_entries(&st).await {
        Ok(e) => reclaim_plan(&e, keep as usize, load_schedule(&dir(&st)).unused),
        Err(_) => Vec::new(),
    };
    let total = reclaim_total(&plan);
    let stats = super::stats::collect().await;
    let now = super::db::now();
    let mut checks = disk_checks(&stats.disks, total);
    let reboot = st.system.get().reboot;
    checks.push(reboot_check(
        reboot.needed,
        reboot.reasons.first().map(String::as_str),
    ));
    let facts: Vec<JobFact> = st
        .with_db(|db| db.job_rows())
        .unwrap_or_default()
        .iter()
        .map(JobFact::from_row)
        .collect();
    checks.push(failure_check(&facts, now, &dismissed(&st)));
    checks.push(clock_check(clock_state().await));
    ok(Report {
        checks,
        cleanup: CleanupView {
            items: plan,
            total_bytes: total,
            keep,
        },
        schedule: schedule_view(&st),
    })
}

#[derive(Deserialize, Default)]
struct CleanupBody {
    /// Also remove tagged images no container uses.
    #[serde(default)]
    unused: bool,
    #[serde(default)]
    dry_run: bool,
}

async fn cleanup(AxState(st): AxState<State>, p: Principal, Json(b): Json<CleanupBody>) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    if b.dry_run {
        let keep = st.with_db(|db| db.setting_u64("image_retention")) as usize;
        let entries = image_entries(&st).await?;
        let plan = reclaim_plan(&entries, keep, b.unused);
        return ok(json!({ "would_remove": plan, "total_bytes": reclaim_total(&plan) }));
    }
    p.require(scopes::APPS_WRITE).map_err(|_| {
        ApiError(Error::Unauthorized(
            "cleaning up needs the 'apps:write' scope".into(),
        ))
    })?;
    if changes_running(&st) {
        return Err(Error::Usage(
            "something is being changed right now: try again when it has finished".into(),
        )
        .into());
    }
    let id = start_cleanup(&st, b.unused, &p.actor());
    ok(json!(JobRef { job: id }))
}

#[derive(Deserialize, Default)]
struct FixedBody {
    /// Job ids from the check's items.
    #[serde(default)]
    ids: Vec<String>,
    /// Every failure that is showing now.
    #[serde(default)]
    all: bool,
}

/// "I fixed that another way": the failures stop showing (and stop counting in the weekly digest).
async fn mark_fixed(AxState(st): AxState<State>, p: Principal, Json(b): Json<FixedBody>) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    let facts: Vec<JobFact> = st
        .with_db(|db| db.job_rows())
        .unwrap_or_default()
        .iter()
        .map(JobFact::from_row)
        .collect();
    let mut done = dismissed(&st);
    let showing: Vec<String> = unresolved_failures(&facts, super::db::now() - 7 * 86_400, &done)
        .iter()
        .map(|j| j.id.clone())
        .collect();
    let wanted: Vec<String> = if b.all {
        showing
    } else {
        // Only failures that are showing can be marked; anything else is ignored.
        b.ids.into_iter().filter(|i| showing.contains(i)).collect()
    };
    if wanted.is_empty() && !b.all {
        return Err(Error::Usage("no such failure is showing (it may already be fixed)".into()).into());
    }
    let marked = wanted.len();
    done.extend(wanted);
    save_dismissed(&dir(&st), &done).map_err(Error::Other)?;
    tracing::info!(marked, by = %p.actor(), "failed jobs marked as fixed");
    ok(json!({ "marked": marked }))
}

async fn schedule_show(AxState(st): AxState<State>, p: Principal) -> ApiResult<ScheduleView> {
    p.require(scopes::READ)?;
    ok(schedule_view(&st))
}

#[derive(Deserialize)]
struct ScheduleBody {
    enabled: Option<bool>,
    day: Option<String>,
    time: Option<String>,
    unused: Option<bool>,
}

async fn schedule_set(
    AxState(st): AxState<State>,
    p: Principal,
    Json(b): Json<ScheduleBody>,
) -> ApiResult<ScheduleView> {
    p.require(scopes::ADMIN)?;
    let mut s = load_schedule(&dir(&st));
    if let Some(d) = &b.day {
        s.day = day_name(parse_day(d).map_err(Error::Usage)?).to_string();
    }
    if let Some(t) = &b.time {
        s.time = fmt_hm(parse_hm(t).map_err(Error::Usage)?);
    }
    if let Some(u) = b.unused {
        s.unused = u;
    }
    if let Some(e) = b.enabled {
        if e && !s.enabled {
            s.enabled_at = super::notify_quiet::now();
        }
        s.enabled = e;
    }
    save_schedule(&dir(&st), &s).map_err(Error::Other)?;
    tracing::info!(enabled = s.enabled, day = %s.day, time = %s.time, unused = s.unused, by = %p.actor(), "docker cleanup schedule changed");
    ok(schedule_view(&st))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(mount: &str, total: u64, avail: u64) -> DiskStats {
        DiskStats {
            mount: mount.into(),
            device: "dev".into(),
            fs_type: "ext4".into(),
            total_bytes: total,
            used_bytes: total - avail,
            available_bytes: avail,
        }
    }

    fn img(id: &str, tags: &[&str], size: u64, in_use: bool) -> ImageEntry {
        ImageEntry {
            id: id.into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            size_bytes: size,
            created: 0,
            in_use,
            rollback: tags.iter().any(|t| t.starts_with("hearth-rollback/")),
        }
    }

    #[test]
    fn disks_agree_with_the_notification_thresholds() {
        assert_eq!(disk_status(84), Status::Ok);
        assert_eq!(disk_status(85), Status::Warn);
        assert_eq!(disk_status(89), Status::Warn);
        assert_eq!(disk_status(90), Status::Problem);
        assert_eq!(disk_status(100), Status::Problem);
    }

    #[test]
    fn a_full_disk_points_at_the_cleanup_only_when_it_would_help() {
        let full = [disk("/", 100_000_000_000, 5_000_000_000)];
        let c = &disk_checks(&full, 7_400_000_000)[0];
        assert_eq!(c.status, Status::Problem);
        assert!(c.summary.contains("95% used"));
        assert!(c.hint.as_deref().is_some_and(|h| h.contains("7.4 GB")));
        let c = &disk_checks(&full, 0)[0];
        assert!(c.hint.as_deref().is_some_and(|h| h.contains("old backups")));
        let fine = [disk("/", 100_000_000_000, 60_000_000_000)];
        let c = &disk_checks(&fine, 9_000_000_000)[0];
        assert_eq!((c.status, c.hint.is_none()), (Status::Ok, true));
        assert!(
            disk_checks(&[disk("/proc", 0, 0)], 0).is_empty(),
            "empty file systems are skipped"
        );
    }

    #[test]
    fn a_pending_reboot_is_a_warning() {
        assert_eq!(reboot_check(false, None).status, Status::Ok);
        let c = reboot_check(true, Some("kernel 6.12.118 is installed"));
        assert_eq!(c.status, Status::Warn);
        assert!(c.summary.contains("kernel"));
    }

    fn none() -> HashSet<String> {
        HashSet::new()
    }

    fn job(kind: &str, status: &str, age_days: i64, now: i64) -> JobFact {
        JobFact {
            id: format!("{kind}-{status}-{age_days}"),
            kind: kind.into(),
            app: "jellyfin".into(),
            status: status.into(),
            started_at: now - age_days * 86_400,
        }
    }

    #[test]
    fn only_failures_of_the_last_week_count_and_failed_backups_are_a_problem() {
        let now = 10_000_000;
        assert_eq!(failure_check(&[], now, &none()).status, Status::Ok);
        let old = [
            job("backup", "failed", 8, now),
            job("update", "succeeded", 1, now),
        ];
        assert_eq!(failure_check(&old, now, &none()).status, Status::Ok);
        let rolled = [job("update", "rolled_back", 2, now)];
        let c = failure_check(&rolled, now, &none());
        assert_eq!(c.status, Status::Warn);
        assert!(c.summary.contains("update of jellyfin rolled back"));
        let backup = [job("backup", "failed", 1, now)];
        assert_eq!(failure_check(&backup, now, &none()).status, Status::Problem);
        let both = [job("update", "rollback_failed", 1, now)];
        assert_eq!(failure_check(&both, now, &none()).status, Status::Problem);
        let many: Vec<JobFact> = (0..6).map(|_| job("update", "failed", 1, now)).collect();
        assert!(failure_check(&many, now, &none()).summary.contains("and 2 more"));
    }

    #[test]
    fn a_failure_is_fixed_by_a_later_success_of_the_same_app_and_kind_class() {
        let now = 10_000_000;
        let mk = |kind: &str, app: &str, status: &str, age: i64| JobFact {
            id: format!("{kind}-{app}-{status}-{age}"),
            kind: kind.into(),
            app: app.into(),
            status: status.into(),
            started_at: now - age * 3_600,
        };
        // A failed install, then a successful update of the same app: fixed.
        let jobs = [
            mk("install", "ring", "failed", 50),
            mk("update", "ring", "succeeded", 10),
        ];
        assert!(unresolved_failures(&jobs, now - 7 * 86_400, &none()).is_empty());
        assert_eq!(failure_check(&jobs, now, &none()).status, Status::Ok);
        // Another app's success doesn't help.
        let other = [
            mk("install", "ring", "failed", 50),
            mk("update", "web", "succeeded", 10),
        ];
        assert_eq!(unresolved_failures(&other, now - 7 * 86_400, &none()).len(), 1);
        // A success BEFORE the failure doesn't help.
        let before = [
            mk("update", "ring", "succeeded", 60),
            mk("update", "ring", "failed", 50),
        ];
        assert_eq!(unresolved_failures(&before, now - 7 * 86_400, &none()).len(), 1);
        // A failed backup is not fixed by a later update, only by a later backup.
        let backup = [
            mk("backup", "ring", "failed", 50),
            mk("update", "ring", "succeeded", 10),
        ];
        assert_eq!(failure_check(&backup, now, &none()).status, Status::Problem);
        let healed = [
            mk("backup", "ring", "failed", 50),
            mk("backup", "ring", "succeeded", 10),
        ];
        assert_eq!(failure_check(&healed, now, &none()).status, Status::Ok);
        // A failure after the success stays.
        let again = [
            mk("update", "ring", "succeeded", 50),
            mk("update", "ring", "failed", 10),
        ];
        assert_eq!(failure_check(&again, now, &none()).status, Status::Warn);
    }

    #[test]
    fn a_failure_marked_as_fixed_stops_showing_and_only_that_one() {
        let now = 10_000_000;
        let jobs = [job("update", "failed", 1, now), job("backup", "failed", 2, now)];
        let c = failure_check(&jobs, now, &none());
        assert_eq!(c.items.len(), 2);
        assert!(
            c.items
                .iter()
                .all(|i| !i.id.is_empty() && i.text.contains(" of "))
        );
        let one: HashSet<String> = [jobs[1].id.clone()].into_iter().collect();
        let c = failure_check(&jobs, now, &one);
        assert_eq!(c.items.len(), 1);
        assert_eq!(c.items[0].id, jobs[0].id);
        assert_eq!(c.status, Status::Warn, "only the update failure is left");
        let both: HashSet<String> = jobs.iter().map(|j| j.id.clone()).collect();
        let c = failure_check(&jobs, now, &both);
        assert_eq!(c.status, Status::Ok);
        assert!(c.items.is_empty());
    }

    #[test]
    fn the_fixed_list_survives_a_restart_and_stays_bounded() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(load_dismissed(dir.path()).is_empty());
        let ids: HashSet<String> = (0..DISMISSED_MAX + 20).map(|i| format!("job-{i:04}")).collect();
        save_dismissed(dir.path(), &ids).expect("save");
        let back = load_dismissed(dir.path());
        assert_eq!(back.len(), DISMISSED_MAX);
        assert!(
            back.contains("job-0519") && !back.contains("job-0000"),
            "the oldest ids go first"
        );
        std::fs::write(dir.path().join("fixed.json"), "not json").expect("write");
        assert!(
            load_dismissed(dir.path()).is_empty(),
            "a broken file means nothing is marked"
        );
    }

    #[test]
    fn the_clock_check_tells_unsynced_from_switched_off_from_unknown() {
        assert_eq!(
            clock_check(Some(ClockState {
                synced: true,
                ntp_on: true
            }))
            .status,
            Status::Ok
        );
        assert_eq!(
            clock_check(Some(ClockState {
                synced: false,
                ntp_on: true
            }))
            .status,
            Status::Warn
        );
        let off = clock_check(Some(ClockState {
            synced: false,
            ntp_on: false,
        }));
        assert_eq!(off.status, Status::Problem);
        assert!(
            off.hint
                .as_deref()
                .is_some_and(|h| h.contains("timedatectl set-ntp true"))
        );
        assert_eq!(clock_check(None).status, Status::Unknown);
    }

    #[test]
    fn the_cleanup_plan_has_sizes_counts_shared_images_once_and_never_lists_used_ones() {
        let entries = vec![
            img(
                "sha256:aaa",
                &["hearth-rollback/web:1", "hearth-rollback/web:2"],
                1_000,
                false,
            ),
            img("sha256:bbb", &["hearth-rollback/web:3"], 500, false),
            img("sha256:ccc", &[], 300, false),
            img("sha256:ddd", &["jellyfin:10"], 4_000, true),
            img("sha256:eee", &["old:1"], 2_000, false),
        ];
        // Keep one rollback image: the two oldest tags go (same image, counted once).
        let plan = reclaim_plan(&entries, 1, false);
        let names: Vec<&str> = plan.iter().map(|r| r.name.as_str()).collect();
        assert!(names.contains(&"hearth-rollback/web:1") && names.contains(&"hearth-rollback/web:2"));
        assert!(names.contains(&"sha256:ccc"));
        assert!(!names.contains(&"jellyfin:10"), "used images stay");
        assert!(
            !names.contains(&"old:1"),
            "tagged unused images stay unless asked"
        );
        assert_eq!(reclaim_total(&plan), 1_000 + 300, "the shared image counts once");
        let with_unused = reclaim_plan(&entries, 1, true);
        assert!(with_unused.iter().any(|r| r.name == "old:1"));
        assert_eq!(reclaim_total(&with_unused), 1_000 + 300 + 2_000);
    }

    fn tz() -> jiff::tz::TimeZone {
        jiff::tz::TimeZone::get("America/New_York").expect("tz database")
    }

    fn at(s: &str) -> i64 {
        s.parse::<jiff::Timestamp>().expect("timestamp").as_second()
    }

    #[test]
    fn the_cleanup_runs_once_per_scheduled_moment_and_never_by_default() {
        let tz = tz();
        // Sunday 2026-12-06 03:30 in New York is 08:30 UTC.
        let due = at("2026-12-06T08:30:00Z");
        let mut s = CleanupSchedule::default();
        assert!(!cleanup_due(&s, due + 60, &tz), "off by default");
        s.enabled = true;
        s.enabled_at = at("2026-12-05T12:00:00Z");
        assert!(!cleanup_due(&s, due - 60, &tz));
        assert!(cleanup_due(&s, due + 60, &tz));
        s.last_run = Some(LastRun {
            at: due + 90,
            ..LastRun::default()
        });
        assert!(!cleanup_due(&s, due + 120, &tz), "not twice");
        assert!(cleanup_due(&s, due + 7 * 86_400 + 60, &tz), "next week again");
        s.last_run = None;
        assert!(!cleanup_due(&s, due + 30 * 3600, &tz), "a day late is skipped");
        s.enabled_at = due + 10;
        assert!(
            !cleanup_due(&s, due + 60, &tz),
            "a moment before it was switched on doesn't count"
        );
    }

    #[test]
    fn the_schedule_round_trips_and_defaults_to_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(load_schedule(dir.path()), CleanupSchedule::default());
        assert!(!CleanupSchedule::default().enabled && !CleanupSchedule::default().unused);
        let s = CleanupSchedule {
            enabled: true,
            last_run: Some(LastRun {
                at: 5,
                removed: 2,
                freed_bytes: 9,
                by: "schedule".into(),
            }),
            ..CleanupSchedule::default()
        };
        save_schedule(dir.path(), &s).expect("save");
        assert_eq!(load_schedule(dir.path()), s);
        std::fs::write(dir.path().join("schedule.json"), r#"{"enabled":true}"#).expect("write");
        assert_eq!(load_schedule(dir.path()).time, "03:30");
    }
}
