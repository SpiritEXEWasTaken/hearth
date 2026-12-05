//! Notifications, batch 3: quiet hours and the weekly digest.
//!
//! - **Quiet hours** (off by default): between a start and an end time in the *server's* time zone, messages
//!   that are not urgent are held (`notify/held.json`) and sent together as "While you were away" when the
//!   window ends. A window may cross midnight (22:00 to 07:00). The check compares the wall clock, so a
//!   daylight-saving change just makes that night an hour shorter or longer. Urgent events
//!   ([`super::notify_events::URGENT_EVENTS`]) always go through, silently if "make urgent messages silent" is on.
//! - **Weekly digest** (off by default): one message a week with updates, disks, backups, reboot and the
//!   week's failures, at a chosen day and time. It is its own message, held for quiet hours like any
//!   non-urgent one. "Send one now" skips quiet hours.
//!
//! The settings live in `notify/schedule.json`. `HEARTH_NOTIFY_FAKE_NOW` (unix seconds) replaces the clock
//! used here; it exists for the end-to-end tests.

use super::State;
use super::api::ApiError;
use super::auth::Principal;
use super::notify::{Level, Message};
use super::notify_events::{URGENT_EVENTS, link, msg, short, update_lines};
use axum::extract::State as AxState;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use hearth_core::Error;
use hearth_core::model::scopes;
use hearth_core::output::Envelope;
use jiff::Timestamp;
use jiff::civil::{self, Weekday};
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;

// ----- settings -----

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Quiet {
    pub enabled: bool,
    pub from: String,
    pub to: String,
    /// Urgent messages during quiet hours arrive without a sound.
    pub silent_urgent: bool,
}

impl Default for Quiet {
    fn default() -> Self {
        Quiet {
            enabled: false,
            from: "22:00".into(),
            to: "07:00".into(),
            silent_urgent: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Digest {
    pub enabled: bool,
    /// `mon` … `sun`.
    pub day: String,
    pub time: String,
    /// When it was switched on: an occurrence before that doesn't count as missed.
    pub enabled_at: i64,
    pub last_sent: i64,
}

impl Default for Digest {
    fn default() -> Self {
        Digest {
            enabled: false,
            day: "sun".into(),
            time: "09:00".into(),
            enabled_at: 0,
            last_sent: 0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Schedule {
    pub quiet: Quiet,
    pub digest: Digest,
}

pub fn load(dir: &Path) -> Schedule {
    std::fs::read_to_string(dir.join("schedule.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save(dir: &Path, s: &Schedule) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join("schedule.json");
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(s).map_err(|e| e.to_string())?)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
}

// ----- the clock and the time zone -----

/// Now, in unix seconds (the tests can fix it with `HEARTH_NOTIFY_FAKE_NOW`).
pub fn now() -> i64 {
    std::env::var("HEARTH_NOTIFY_FAKE_NOW")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(super::db::now)
}

pub(super) fn host_tz() -> TimeZone {
    TimeZone::get(&super::host_timezone()).unwrap_or(TimeZone::UTC)
}

// ----- pure time helpers (tested) -----

/// "07:30" -> minutes since midnight.
pub fn parse_hm(s: &str) -> Result<u16, String> {
    let bad = || format!("'{s}' is not a time: use HH:MM, like 22:00");
    let (h, m) = s.trim().split_once(':').ok_or_else(bad)?;
    if h.len() != 2 || m.len() != 2 {
        return Err(bad());
    }
    let (h, m): (u16, u16) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
    if h > 23 || m > 59 {
        return Err(bad());
    }
    Ok(h * 60 + m)
}

pub fn fmt_hm(minutes: u16) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Is `now` inside the window `from` (included) to `to` (excluded), all in minutes since midnight?
/// `from > to` means the window crosses midnight; `from == to` is an empty window.
pub fn in_window(from: u16, to: u16, now: u16) -> bool {
    match from.cmp(&to) {
        std::cmp::Ordering::Equal => false,
        std::cmp::Ordering::Less => from <= now && now < to,
        std::cmp::Ordering::Greater => now >= from || now < to,
    }
}

/// Minutes since local midnight at unix time `ts`.
pub fn local_minute(ts: i64, tz: &TimeZone) -> u16 {
    Timestamp::from_second(ts)
        .map(|t| {
            let z = t.to_zoned(tz.clone());
            (z.hour() as u16) * 60 + z.minute() as u16
        })
        .unwrap_or(0)
}

pub fn parse_day(s: &str) -> Result<Weekday, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "mon" | "monday" => Ok(Weekday::Monday),
        "tue" | "tuesday" => Ok(Weekday::Tuesday),
        "wed" | "wednesday" => Ok(Weekday::Wednesday),
        "thu" | "thursday" => Ok(Weekday::Thursday),
        "fri" | "friday" => Ok(Weekday::Friday),
        "sat" | "saturday" => Ok(Weekday::Saturday),
        "sun" | "sunday" => Ok(Weekday::Sunday),
        _ => Err(format!(
            "'{s}' is not a day: use mon, tue, wed, thu, fri, sat or sun"
        )),
    }
}

/// The moment `hm` on `date` in `tz` (a time that doesn't exist because of a clock change moves later).
fn occurrence(date: civil::Date, hm: u16, tz: &TimeZone) -> Option<i64> {
    let dt = date.at((hm / 60) as i8, (hm % 60) as i8, 0, 0);
    dt.to_zoned(tz.clone()).ok().map(|z| z.timestamp().as_second())
}

fn local_date(ts: i64, tz: &TimeZone) -> Option<civil::Date> {
    Timestamp::from_second(ts)
        .ok()
        .map(|t| t.to_zoned(tz.clone()).date())
}

/// The latest digest moment at or before `now`.
pub fn last_due(now: i64, tz: &TimeZone, day: Weekday, hm: u16) -> Option<i64> {
    let today = local_date(now, tz)?;
    (0..=7).find_map(|back| {
        let d = today.checked_sub(jiff::Span::new().days(back)).ok()?;
        if d.weekday() != day {
            return None;
        }
        occurrence(d, hm, tz).filter(|t| *t <= now)
    })
}

/// The first digest moment after `now`.
pub fn next_due(now: i64, tz: &TimeZone, day: Weekday, hm: u16) -> Option<i64> {
    let today = local_date(now, tz)?;
    (0..=8).find_map(|fwd| {
        let d = today.checked_add(jiff::Span::new().days(fwd)).ok()?;
        if d.weekday() != day {
            return None;
        }
        occurrence(d, hm, tz).filter(|t| *t > now)
    })
}

/// A digest that is more than this late (the daemon was down) is skipped, not sent as news.
const DIGEST_GRACE_SECS: i64 = 24 * 3600;

/// Is the weekly digest due? Once per scheduled moment, never for a moment before it was switched on.
pub fn digest_due(d: &Digest, now: i64, tz: &TimeZone) -> bool {
    if !d.enabled {
        return false;
    }
    let (Ok(day), Ok(hm)) = (parse_day(&d.day), parse_hm(&d.time)) else {
        return false;
    };
    last_due(now, tz, day, hm)
        .is_some_and(|due| due > d.last_sent && due > d.enabled_at && now - due <= DIGEST_GRACE_SECS)
}

/// Are quiet hours on, and is it inside the window?
pub fn quiet_active_in(s: &Schedule, ts: i64, tz: &TimeZone) -> bool {
    if !s.quiet.enabled {
        return false;
    }
    match (parse_hm(&s.quiet.from), parse_hm(&s.quiet.to)) {
        (Ok(from), Ok(to)) => in_window(from, to, local_minute(ts, tz)),
        _ => false,
    }
}

pub fn quiet_active(s: &Schedule, ts: i64) -> bool {
    s.quiet.enabled && quiet_active_in(s, ts, &host_tz())
}

/// For the notifier: are quiet hours active right now?
pub fn is_quiet_now(dir: &Path) -> bool {
    quiet_active(&load(dir), now())
}

// ----- the digest -----

fn ago(secs: i64) -> String {
    let secs = secs.max(0);
    match secs {
        0..=5399 => format!("{} min ago", (secs / 60).max(1)),
        5400..=129_599 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    }
}

/// Builds the weekly digest from what Hearth already knows: the job log, apps, disks and system state.
pub async fn build_digest(state: &State) -> Message {
    let now = super::db::now();
    let week_ago = now - 7 * 86_400;
    let (waiting, update_text) = update_lines(state).await;
    let stats = super::stats::collect().await;
    let rows = state.with_db(|db| db.job_rows()).unwrap_or_default();
    let reboot = state.system.get().reboot;

    let mut lines: Vec<String> = Vec::new();
    if waiting == 0 {
        lines.push("Updates: none waiting".into());
    } else {
        lines.push(format!("Updates: {waiting} waiting. {}", update_text.join(". ")));
    }
    let mut worst = 0;
    for d in stats.disks.iter().filter(|d| d.total_bytes > 0).take(5) {
        let used = d.total_bytes.saturating_sub(d.available_bytes);
        let pct = used * 100 / d.total_bytes;
        worst = worst.max(pct);
        lines.push(format!(
            "Disk {}: {pct}% used, {:.1} GB free",
            d.mount,
            d.available_bytes as f64 / 1e9
        ));
    }
    // The latest backup of each app (rows are newest first).
    let mut seen: Vec<&str> = Vec::new();
    let mut backups: Vec<String> = Vec::new();
    for r in rows.iter().filter(|r| r.kind == "backup") {
        if seen.contains(&r.app.as_str()) {
            continue;
        }
        seen.push(&r.app);
        let what = match r.status.as_str() {
            "succeeded" => "ok",
            "running" => "running",
            _ => "FAILED",
        };
        backups.push(format!(
            "{} {what} {}",
            r.app,
            ago(now - r.finished_at.unwrap_or(r.started_at))
        ));
    }
    if backups.is_empty() {
        lines.push("Backups: none recorded".into());
    } else {
        let more = backups.len().saturating_sub(6);
        let mut text = format!(
            "Backups: {}",
            backups.iter().take(6).cloned().collect::<Vec<_>>().join("; ")
        );
        if more > 0 {
            text.push_str(&format!("; and {more} more"));
        }
        lines.push(text);
    }
    if let Some(l) = super::doctor::digest_line(state, now) {
        lines.push(l);
    }
    lines.push(if reboot.needed {
        format!(
            "Reboot: needed. {}",
            reboot.reasons.first().map(|s| short(s, 100)).unwrap_or_default()
        )
    } else {
        "Reboot: not needed".into()
    });
    let failed: Vec<&super::db::JobRow> = rows
        .iter()
        .filter(|r| {
            r.started_at >= week_ago
                && matches!(r.status.as_str(), "failed" | "rolled_back" | "rollback_failed")
        })
        .collect();
    if failed.is_empty() {
        lines.push("Failures this week: none".into());
    } else {
        let shown: Vec<String> = failed
            .iter()
            .take(4)
            .map(|r| {
                format!(
                    "{} of {} {}",
                    r.kind,
                    r.app,
                    if r.status == "failed" {
                        "failed"
                    } else {
                        "rolled back"
                    }
                )
            })
            .collect();
        let more = failed.len().saturating_sub(4);
        lines.push(format!(
            "Failures this week: {}. {}{}",
            failed.len(),
            shown.join("; "),
            if more > 0 {
                format!("; and {more} more")
            } else {
                String::new()
            }
        ));
    }
    let level = if !failed.is_empty() || worst >= 90 {
        Level::Warn
    } else {
        Level::Info
    };
    msg(
        level,
        format!("Weekly report for {}", state.hostname),
        lines,
        link(state, "/"),
    )
}

/// Called every few seconds by the dispatcher: queues the digest once when it is due.
pub async fn digest_tick(state: &State) {
    let dir = state.notifier.dir().to_path_buf();
    let mut s = load(&dir);
    let ts = now();
    if !digest_due(&s.digest, ts, &host_tz()) {
        return;
    }
    // Remember first, so a slow build or a crash can't send it twice.
    s.digest.last_sent = ts;
    if let Err(e) = save(&dir, &s) {
        tracing::warn!("weekly digest not scheduled: {e}");
        return;
    }
    let m = build_digest(state).await;
    state.notifier.digest(m, false);
}

// ----- API -----

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

fn ok<T: Serialize>(data: T) -> ApiResult<T> {
    Ok(Json(Envelope::success(data)))
}

pub fn routes() -> Router<State> {
    Router::new()
        .route("/v1/notify/schedule", get(show))
        .route("/v1/notify/quiet-hours", put(set_quiet))
        .route("/v1/notify/digest", put(set_digest))
        .route("/v1/notify/digest/send", post(send_digest))
}

#[derive(Serialize)]
struct QuietView {
    enabled: bool,
    from: String,
    to: String,
    silent_urgent: bool,
    /// Inside the window right now.
    active: bool,
    /// Messages waiting for it to end.
    held: usize,
    urgent_events: Vec<&'static str>,
}

#[derive(Serialize)]
struct DigestView {
    enabled: bool,
    day: String,
    time: String,
    next_at: Option<i64>,
    /// "Sun 2026-12-13 09:00", in the server's time zone.
    next_local: Option<String>,
    last_sent_at: Option<i64>,
}

#[derive(Serialize)]
struct ScheduleView {
    timezone: String,
    /// The server's clock, "13:05", and its weekday ("sun").
    now_local: String,
    weekday: String,
    quiet: QuietView,
    digest: DigestView,
}

pub(super) fn day_name(w: Weekday) -> &'static str {
    match w {
        Weekday::Monday => "mon",
        Weekday::Tuesday => "tue",
        Weekday::Wednesday => "wed",
        Weekday::Thursday => "thu",
        Weekday::Friday => "fri",
        Weekday::Saturday => "sat",
        Weekday::Sunday => "sun",
    }
}

fn view(state: &State) -> ScheduleView {
    let s = load(state.notifier.dir());
    let tz = host_tz();
    let ts = now();
    let zoned = Timestamp::from_second(ts).map(|t| t.to_zoned(tz.clone())).ok();
    let next = (s.digest.enabled)
        .then(|| {
            let (day, hm) = (parse_day(&s.digest.day).ok()?, parse_hm(&s.digest.time).ok()?);
            next_due(ts, &tz, day, hm)
        })
        .flatten();
    ScheduleView {
        timezone: super::host_timezone(),
        now_local: zoned
            .as_ref()
            .map(|z| z.strftime("%H:%M").to_string())
            .unwrap_or_default(),
        weekday: zoned
            .as_ref()
            .map(|z| day_name(z.weekday()).to_string())
            .unwrap_or_default(),
        quiet: QuietView {
            active: quiet_active_in(&s, ts, &tz),
            enabled: s.quiet.enabled,
            from: s.quiet.from.clone(),
            to: s.quiet.to.clone(),
            silent_urgent: s.quiet.silent_urgent,
            held: state.notifier.held_count(),
            urgent_events: URGENT_EVENTS.to_vec(),
        },
        digest: DigestView {
            enabled: s.digest.enabled,
            day: s.digest.day.clone(),
            time: s.digest.time.clone(),
            next_at: next,
            next_local: next
                .and_then(|n| Timestamp::from_second(n).ok())
                .map(|t| t.to_zoned(tz.clone()).strftime("%a %Y-%m-%d %H:%M").to_string()),
            last_sent_at: (s.digest.last_sent > 0).then_some(s.digest.last_sent),
        },
    }
}

async fn show(AxState(st): AxState<State>, p: Principal) -> ApiResult<ScheduleView> {
    p.require(scopes::ADMIN)?;
    ok(view(&st))
}

#[derive(Deserialize)]
struct QuietBody {
    enabled: Option<bool>,
    from: Option<String>,
    to: Option<String>,
    silent_urgent: Option<bool>,
}

async fn set_quiet(
    AxState(st): AxState<State>,
    p: Principal,
    Json(b): Json<QuietBody>,
) -> ApiResult<ScheduleView> {
    p.require(scopes::ADMIN)?;
    let mut s = load(st.notifier.dir());
    if let Some(f) = &b.from {
        s.quiet.from = fmt_hm(parse_hm(f).map_err(Error::Usage)?);
    }
    if let Some(t) = &b.to {
        s.quiet.to = fmt_hm(parse_hm(t).map_err(Error::Usage)?);
    }
    if s.quiet.from == s.quiet.to {
        return Err(Error::Usage("quiet hours need different start and end times".into()).into());
    }
    if let Some(e) = b.enabled {
        s.quiet.enabled = e;
    }
    if let Some(v) = b.silent_urgent {
        s.quiet.silent_urgent = v;
    }
    save(st.notifier.dir(), &s).map_err(Error::Other)?;
    tracing::info!(enabled = s.quiet.enabled, from = %s.quiet.from, to = %s.quiet.to, by = %p.actor(), "quiet hours changed");
    ok(view(&st))
}

#[derive(Deserialize)]
struct DigestBody {
    enabled: Option<bool>,
    day: Option<String>,
    time: Option<String>,
}

async fn set_digest(
    AxState(st): AxState<State>,
    p: Principal,
    Json(b): Json<DigestBody>,
) -> ApiResult<ScheduleView> {
    p.require(scopes::ADMIN)?;
    let mut s = load(st.notifier.dir());
    if let Some(d) = &b.day {
        s.digest.day = day_name(parse_day(d).map_err(Error::Usage)?).to_string();
    }
    if let Some(t) = &b.time {
        s.digest.time = fmt_hm(parse_hm(t).map_err(Error::Usage)?);
    }
    if let Some(e) = b.enabled {
        if e && !s.digest.enabled {
            s.digest.enabled_at = now();
        }
        s.digest.enabled = e;
    }
    save(st.notifier.dir(), &s).map_err(Error::Other)?;
    tracing::info!(enabled = s.digest.enabled, day = %s.digest.day, time = %s.digest.time, by = %p.actor(), "weekly digest changed");
    ok(view(&st))
}

async fn send_digest(AxState(st): AxState<State>, p: Principal) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    if !super::notify::is_configured(&st.state_dir) {
        return Err(Error::Usage("set up the Telegram channel first".into()).into());
    }
    let m = build_digest(&st).await;
    st.notifier.digest(m, true);
    ok(json!({ "queued": 1, "sent_within_secs": st.notifier.flush_secs() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ny() -> TimeZone {
        TimeZone::get("America/New_York").expect("tz database")
    }

    fn at(date: civil::Date, h: i8, m: i8, tz: &TimeZone) -> i64 {
        date.at(h, m, 0, 0)
            .to_zoned(tz.clone())
            .expect("zoned")
            .timestamp()
            .as_second()
    }

    fn utc(s: &str) -> i64 {
        s.parse::<Timestamp>().expect("timestamp").as_second()
    }

    #[test]
    fn times_are_parsed_strictly() {
        assert_eq!(parse_hm("22:00"), Ok(1320));
        assert_eq!(parse_hm("07:05"), Ok(425));
        assert_eq!(fmt_hm(425), "07:05");
        for bad in ["", "7:00", "24:00", "12:60", "12", "ab:cd", "12:5", "12:00:00"] {
            assert!(parse_hm(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_window_inside_a_day() {
        let (f, t) = (
            parse_hm("09:00").expect("valid"),
            parse_hm("17:00").expect("valid"),
        );
        assert!(in_window(f, t, parse_hm("09:00").expect("valid")));
        assert!(in_window(f, t, parse_hm("16:59").expect("valid")));
        assert!(
            !in_window(f, t, parse_hm("17:00").expect("valid")),
            "the end is excluded"
        );
        assert!(!in_window(f, t, parse_hm("08:59").expect("valid")));
    }

    #[test]
    fn a_window_across_midnight() {
        let (f, t) = (
            parse_hm("22:00").expect("valid"),
            parse_hm("07:00").expect("valid"),
        );
        for quiet in ["22:00", "23:59", "00:00", "03:30", "06:59"] {
            assert!(in_window(f, t, parse_hm(quiet).expect("valid")), "{quiet}");
        }
        for loud in ["07:00", "12:00", "21:59"] {
            assert!(!in_window(f, t, parse_hm(loud).expect("valid")), "{loud}");
        }
        assert!(!in_window(300, 300, 300), "an empty window is never quiet");
    }

    fn quiet_schedule() -> Schedule {
        let mut s = Schedule::default();
        s.quiet.enabled = true;
        s
    }

    #[test]
    fn quiet_hours_are_off_by_default_and_follow_the_servers_wall_clock() {
        let tz = ny();
        assert!(!quiet_active_in(
            &Schedule::default(),
            utc("2026-12-05T04:00:00Z"),
            &tz
        ));
        let s = quiet_schedule();
        // 04:00 UTC is 23:00 in New York in December: quiet. 12:00 UTC is 07:00: over.
        assert!(quiet_active_in(&s, utc("2026-12-05T04:00:00Z"), &tz));
        assert!(!quiet_active_in(&s, utc("2026-12-05T12:00:00Z"), &tz));
        assert!(quiet_active_in(&s, utc("2026-12-05T11:59:00Z"), &tz));
    }

    #[test]
    fn quiet_hours_survive_the_spring_clock_change() {
        // 2026-03-08: at 02:00 New York jumps to 03:00. The window is still 22:00 to 07:00 on the wall clock.
        let (tz, s) = (ny(), quiet_schedule());
        assert!(quiet_active_in(&s, utc("2026-03-08T06:30:00Z"), &tz), "01:30 EST");
        assert!(quiet_active_in(&s, utc("2026-03-08T07:30:00Z"), &tz), "03:30 EDT");
        assert!(quiet_active_in(&s, utc("2026-03-08T10:59:00Z"), &tz), "06:59 EDT");
        assert!(
            !quiet_active_in(&s, utc("2026-03-08T11:00:00Z"), &tz),
            "07:00 EDT"
        );
    }

    #[test]
    fn quiet_hours_survive_the_autumn_clock_change() {
        // 2026-11-01: 01:30 happens twice (EDT, then EST).
        let (tz, s) = (ny(), quiet_schedule());
        assert!(quiet_active_in(&s, utc("2026-11-01T05:30:00Z"), &tz), "01:30 EDT");
        assert!(quiet_active_in(&s, utc("2026-11-01T06:30:00Z"), &tz), "01:30 EST");
        assert!(quiet_active_in(&s, utc("2026-11-01T11:59:00Z"), &tz), "06:59 EST");
        assert!(
            !quiet_active_in(&s, utc("2026-11-01T12:00:00Z"), &tz),
            "07:00 EST"
        );
    }

    #[test]
    fn the_next_and_last_digest_moments() {
        let tz = ny();
        let (sun, nine) = (Weekday::Sunday, parse_hm("09:00").expect("valid"));
        let this = at(civil::date(2026, 12, 6), 9, 0, &tz);
        let prev = at(civil::date(2026, 11, 29), 9, 0, &tz);
        let next = at(civil::date(2026, 12, 13), 9, 0, &tz);
        // Saturday evening, Sunday 08:59, Sunday 09:00, Monday.
        let sat = at(civil::date(2026, 12, 5), 20, 0, &tz);
        assert_eq!(next_due(sat, &tz, sun, nine), Some(this));
        assert_eq!(last_due(sat, &tz, sun, nine), Some(prev));
        assert_eq!(last_due(this - 60, &tz, sun, nine), Some(prev));
        assert_eq!(last_due(this, &tz, sun, nine), Some(this));
        assert_eq!(next_due(this, &tz, sun, nine), Some(next));
        assert_eq!(
            last_due(at(civil::date(2026, 12, 7), 10, 0, &tz), &tz, sun, nine),
            Some(this)
        );
    }

    #[test]
    fn the_digest_keeps_its_wall_clock_time_across_a_clock_change() {
        let tz = ny();
        let (sun, nine) = (Weekday::Sunday, parse_hm("09:00").expect("valid"));
        // Sunday 2026-03-08 is the spring change: 09:00 is 13:00 UTC (EDT), a week earlier 14:00 UTC (EST).
        assert_eq!(
            next_due(utc("2026-03-07T12:00:00Z"), &tz, sun, nine),
            Some(utc("2026-03-08T13:00:00Z"))
        );
        assert_eq!(
            last_due(utc("2026-03-08T12:59:00Z"), &tz, sun, nine),
            Some(utc("2026-03-01T14:00:00Z"))
        );
        // 02:30 doesn't exist that day: the moment moves to 03:30.
        let two_thirty = parse_hm("02:30").expect("valid");
        assert_eq!(
            next_due(utc("2026-03-07T12:00:00Z"), &tz, sun, two_thirty),
            Some(utc("2026-03-08T07:30:00Z"))
        );
    }

    fn digest(enabled_at: i64, last_sent: i64) -> Digest {
        Digest {
            enabled: true,
            enabled_at,
            last_sent,
            ..Digest::default()
        }
    }

    #[test]
    fn the_digest_is_due_once_per_week_and_never_for_a_moment_before_it_was_switched_on() {
        let tz = ny();
        let due = at(civil::date(2026, 12, 6), 9, 0, &tz);
        let sat = at(civil::date(2026, 12, 5), 20, 0, &tz);
        // Switched on Saturday evening: Sunday 09:00 is the first one.
        let d = digest(sat, 0);
        assert!(!digest_due(&d, sat, &tz), "last Sunday's moment doesn't count");
        assert!(!digest_due(&d, due - 1, &tz));
        assert!(digest_due(&d, due, &tz));
        assert!(digest_due(&d, due + 3600, &tz));
        // Once sent, not again for the same moment.
        assert!(!digest_due(&digest(sat, due), due + 60, &tz));
        // Next week it is due again.
        let next = at(civil::date(2026, 12, 13), 9, 0, &tz);
        assert!(digest_due(&digest(sat, due), next, &tz));
        // Off: never.
        let mut off = digest(sat, 0);
        off.enabled = false;
        assert!(!digest_due(&off, due, &tz));
    }

    #[test]
    fn a_digest_missed_by_more_than_a_day_is_skipped() {
        let tz = ny();
        let due = at(civil::date(2026, 12, 6), 9, 0, &tz);
        let d = digest(due - 86_400 * 3, 0);
        assert!(digest_due(&d, due + 23 * 3600, &tz));
        assert!(
            !digest_due(&d, due + 25 * 3600, &tz),
            "Monday night is too late for Sunday's news"
        );
    }

    #[test]
    fn days_are_parsed_by_short_and_long_name() {
        assert_eq!(parse_day("Sun"), Ok(Weekday::Sunday));
        assert_eq!(parse_day("friday"), Ok(Weekday::Friday));
        assert!(parse_day("someday").is_err());
        assert_eq!(day_name(Weekday::Wednesday), "wed");
    }

    #[test]
    fn settings_round_trip_and_default_to_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(load(dir.path()), Schedule::default());
        assert!(!Schedule::default().quiet.enabled && !Schedule::default().digest.enabled);
        let mut s = Schedule::default();
        s.quiet.enabled = true;
        s.quiet.silent_urgent = true;
        s.digest.day = "wed".into();
        save(dir.path(), &s).expect("save");
        assert_eq!(load(dir.path()), s);
        // An older or partial file keeps the defaults for what it doesn't say.
        std::fs::write(dir.path().join("schedule.json"), r#"{"quiet":{"enabled":true}}"#).expect("write");
        let p = load(dir.path());
        assert!(p.quiet.enabled);
        assert_eq!(p.quiet.from, "22:00");
        assert_eq!(p.digest.day, "sun");
    }
}
