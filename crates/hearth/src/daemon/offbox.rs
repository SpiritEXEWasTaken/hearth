//! Off-box backups: restic repositories on another machine or in the cloud.
//!
//! Batch 1: one target at a time, manual runs, snapshot listing and restoring one app.
//! The local archive stays where `hearth backup` put it; restic only ever sees a stream
//! (`--stdin`), so repository paths don't depend on the server's folders.

use super::State;
use super::api::ApiError;
use super::auth::Principal;
use super::db::now;
use super::engine;
use super::jobs::JobError;
use axum::extract::{Path, Query, State as AxState};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use hearth_core::Error;
use hearth_core::model::{AppKind, JobRef, scopes};
use hearth_core::output::Envelope;
use hearth_core::proto::{self, Request};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

fn ok<T: serde::Serialize>(data: T) -> ApiResult<T> {
    Ok(Json(Envelope::success(data)))
}

pub fn routes() -> Router<State> {
    Router::new()
        .route("/v1/offbox", get(status))
        .route("/v1/offbox/targets", post(add_target))
        .route("/v1/offbox/targets/{id}", delete(remove_target))
        .route("/v1/offbox/targets/{id}/test", post(test_target))
        .route("/v1/offbox/run", post(run))
        .route("/v1/offbox/snapshots", get(snapshots))
        .route("/v1/offbox/restore", post(restore))
        .route("/v1/offbox/forget", post(forget))
        .route("/v1/offbox/schedule", get(schedule_show).put(schedule_set))
        .route("/v1/offbox/scan", post(scan))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Target {
    pub id: String,
    pub title: String,
    /// `local` or `b2`.
    pub kind: String,
    /// Local: the repository folder. B2: `bucket` or `bucket:prefix`.
    pub path: String,
    pub created_at: i64,
    #[serde(default = "yes")]
    pub has_secret: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Targets {
    #[serde(default)]
    targets: Vec<Target>,
}

fn targets_file(st: &State) -> PathBuf {
    st.state_dir.join("offbox-targets.json")
}

fn load_targets(st: &State) -> Targets {
    std::fs::read(targets_file(st))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_targets(st: &State, t: &Targets) -> Result<(), String> {
    let file = targets_file(st);
    let tmp = file.with_extension("json.tmp");
    let b = serde_json::to_vec_pretty(t).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, b).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &file).map_err(|e| format!("{}: {e}", file.display()))
}

fn repo_of(t: &Target) -> String {
    if t.kind == "b2" {
        format!("b2:{}", t.path)
    } else {
        t.path.clone()
    }
}

fn find_target(st: &State, id: &str) -> Result<Target, Error> {
    load_targets(st)
        .targets
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| Error::NotFound {
            what: "backup target",
            name: id.to_string(),
        })
}

/// The host paths off-box backups leave out by default (media and rebuildable caches).
fn exclude_paths(st: &State) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(&st.with_db(|db| db.setting("offbox_exclude"))).unwrap_or_default()
}

async fn compose_apps(st: &State) -> Vec<(String, String)> {
    let (apps, _) = super::apps::list(st).await;
    apps.into_iter()
        .filter(|a| a.summary.kind == AppKind::Compose && !a.summary.read_only)
        .map(|a| (a.summary.id, a.summary.title))
        .collect()
}

/// The store's notes on each app's own backup feature, by app id: from the app's store entry, or
/// the entry whose image it runs when it isn't linked to one.
async fn builtin_backups(st: &State) -> std::collections::HashMap<String, Value> {
    let (apps, _) = super::apps::list(st).await;
    let mut out = std::collections::HashMap::new();
    for a in apps {
        let entry = super::store::linked_entry(st, &a.summary.id, a.store_app_id.as_deref()).or_else(|| {
            let images: Vec<String> = a.summary.images.iter().map(|i| i.reference.clone()).collect();
            super::store::suggest_entry(st, &images)
        });
        let Some((_, bundle)) = entry.and_then(|e| st.store.bundle(&e)) else {
            continue;
        };
        if let Some(b) = bundle.entry.builtin_backup {
            out.insert(
                a.summary.id.clone(),
                json!({ "app_name": bundle.entry.name, "steps": b.steps, "docs": b.docs }),
            );
        }
    }
    out
}

// ----- status, targets -----

async fn status(AxState(st): AxState<State>, p: Principal) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    let restic = match st.helper.call(&Request::OffboxResticVersion).await {
        Ok(v) => json!({
            "installed": true,
            "path": v.get("path").cloned().unwrap_or(Value::Null),
            "version": v.get("version").cloned().unwrap_or(Value::Null),
        }),
        Err(e) => json!({ "installed": false, "error": e }),
    };
    let targets = load_targets(&st).targets;
    let builtin = builtin_backups(&st).await;
    let apps: Vec<Value> = compose_apps(&st)
        .await
        .into_iter()
        .map(|(id, title)| {
            let b = builtin.get(&id).cloned().unwrap_or(Value::Null);
            json!({ "id": id, "title": title, "builtin_backup": b })
        })
        .collect();
    ok(json!({
        "restic": restic,
        "targets": targets,
        "apps": apps,
        "exclude": exclude_paths(&st),
    }))
}

#[derive(Deserialize)]
struct TargetBody {
    #[serde(default)]
    title: String,
    kind: String,
    path: String,
    #[serde(default)]
    account_id: String,
    #[serde(default)]
    key: String,
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.chars().take(32).collect()
}

async fn add_target(
    AxState(st): AxState<State>,
    p: Principal,
    Json(b): Json<TargetBody>,
) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    let title = b.title.trim().to_string();
    if title.is_empty() || title.len() > 80 {
        return Err(Error::Usage("give the target a title (up to 80 characters)".into()).into());
    }
    let kind = b.kind.trim().to_lowercase();
    if kind != "local" && kind != "b2" {
        return Err(Error::Usage("kind must be 'local' or 'b2'".into()).into());
    }
    let path = b.path.trim().trim_end_matches('/').to_string();
    let repo = if kind == "b2" {
        if b.account_id.trim().is_empty() || b.key.trim().is_empty() {
            return Err(
                Error::Usage("a B2 target needs the account id and the application key".into()).into(),
            );
        }
        format!("b2:{path}")
    } else {
        path.clone()
    };
    if !proto::is_valid_offbox_repo(&repo) {
        return Err(Error::Usage(if kind == "b2" {
            "the B2 path must be 'bucket' or 'bucket:folder'".into()
        } else {
            "the local path must be an absolute folder (with no '..')".into()
        })
        .into());
    }
    let mut all = load_targets(&st);
    let base = {
        let s = slug(&title);
        if s.is_empty() { "target".to_string() } else { s }
    };
    let mut id = base.clone();
    let mut n = 2;
    while all.targets.iter().any(|t| t.id == id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    let password = super::api::random_hex(24)?;
    let mut values = vec![("RESTIC_PASSWORD".to_string(), password.clone())];
    if kind == "b2" {
        values.push(("B2_ACCOUNT_ID".to_string(), b.account_id.trim().to_string()));
        values.push(("B2_ACCOUNT_KEY".to_string(), b.key.trim().to_string()));
    }
    st.helper
        .call(&Request::OffboxWriteSecret {
            target: id.clone(),
            values,
        })
        .await
        .map_err(Error::Other)?;
    let target = Target {
        id: id.clone(),
        title,
        kind,
        path,
        created_at: now(),
        has_secret: true,
    };
    all.targets.push(target.clone());
    if let Err(e) = save_targets(&st, &all) {
        let _ = st.helper.call(&Request::OffboxDropSecret { target: id }).await;
        return Err(Error::Other(e).into());
    }
    // The password is shown exactly once; Hearth cannot show it again.
    ok(json!({ "target": target, "password": password }))
}

async fn remove_target(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    let mut all = load_targets(&st);
    if !all.targets.iter().any(|t| t.id == id) {
        return Err(Error::NotFound {
            what: "backup target",
            name: id,
        }
        .into());
    }
    all.targets.retain(|t| t.id != id);
    save_targets(&st, &all).map_err(Error::Other)?;
    let _ = st
        .helper
        .call(&Request::OffboxDropSecret { target: id.clone() })
        .await;
    ok(json!({ "removed": id, "repository_kept": true }))
}

async fn test_target(AxState(st): AxState<State>, p: Principal, Path(id): Path<String>) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    let t = find_target(&st, &id)?;
    let repo = repo_of(&t);
    let created = st
        .helper
        .call_long(
            &Request::OffboxInit {
                target: t.id.clone(),
                repo: repo.clone(),
            },
            std::time::Duration::from_secs(180),
        )
        .await
        .map_err(Error::Other)?;
    let snaps = st
        .helper
        .call_long(
            &Request::OffboxSnapshots {
                target: t.id.clone(),
                repo,
            },
            std::time::Duration::from_secs(180),
        )
        .await
        .map_err(Error::Other)?;
    let count = snaps.as_array().map(|a| a.len()).unwrap_or(0);
    ok(json!({ "account": "ok", "created": created.get("created"), "snapshots": count }))
}

// ----- runs -----

#[derive(Deserialize)]
struct RunBody {
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    apps: Vec<String>,
    #[serde(default)]
    dry_run: bool,
}

async fn run(AxState(st): AxState<State>, p: Principal, Json(b): Json<RunBody>) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    let (target, selected) = resolve_run(&st, b.target.as_deref(), &b.apps).await?;
    if b.dry_run {
        return ok(json!({
            "target": target,
            "apps": selected.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "would_stop_each_app": true,
            "excluded": exclude_paths(&st),
            "note": "each app is stopped briefly, backed up, uploaded, and started again",
        }));
    }
    p.require(scopes::APPS_WRITE).map_err(|_| {
        ApiError(Error::Unauthorized(
            "backing up needs the 'apps:write' scope: create a token with `sudo hearth token create --name NAME --scope read --scope apps:write`".into(),
        ))
    })?;
    let id = start_run(&st, target, selected, &p.actor(), false);
    ok(json!(JobRef { job: id }))
}

/// Which target and which apps a run uses: the named target (or the only one), the named apps
/// (or every Docker Compose app).
async fn resolve_run(
    st: &State,
    target: Option<&str>,
    wanted: &[String],
) -> Result<(Target, Vec<(String, String)>), Error> {
    let target = match target {
        Some(id) => find_target(st, id)?,
        None => {
            let all = load_targets(st).targets;
            match all.len() {
                0 => {
                    return Err(Error::Usage(
                        "no backup target yet: add one on the Backups page first".into(),
                    ));
                }
                1 => all[0].clone(),
                _ => {
                    return Err(Error::Usage("more than one target: choose one (target)".into()));
                }
            }
        }
    };
    let available = compose_apps(st).await;
    let selected: Vec<(String, String)> = if wanted.is_empty() {
        available.clone()
    } else {
        let mut out = Vec::new();
        for app in wanted {
            let Some((id, title)) = available.iter().find(|(id, _)| id == app) else {
                return Err(Error::Usage(format!(
                    "'{app}' can't be backed up off-box (only Docker Compose apps for now)"
                )));
            };
            out.push((id.clone(), title.clone()));
        }
        out
    };
    if selected.is_empty() {
        return Err(Error::Usage("there are no Docker Compose apps to back up".into()));
    }
    Ok((target, selected))
}

/// Starts the backup job. A scheduled run records how it ended in the schedule.
fn start_run(
    st: &State,
    target: Target,
    apps: Vec<(String, String)>,
    actor: &str,
    scheduled: bool,
) -> String {
    let st2 = st.clone();
    st.jobs
        .start(st, "offbox-backup", "offbox", actor, move |job| async move {
            let r = run_job(&st2, &job, &target, &apps).await;
            if scheduled {
                record_scheduled(&st2, r.as_ref().err().map(|e| e.message.clone()));
            }
            r
        })
}

async fn run_job(
    st: &State,
    job: &super::jobs::JobHandle,
    target: &Target,
    apps: &[(String, String)],
) -> Result<Value, JobError> {
    let repo = repo_of(target);
    job.log(format!(
        "off-box backup to '{}' ({})",
        target.title,
        if target.kind == "b2" {
            "Backblaze B2"
        } else {
            "local folder"
        }
    ));
    let excludes = exclude_paths(st);
    if !excludes.is_empty() {
        job.log(format!("leaving out: {}", excludes.join(", ")));
    }
    let mut done = Vec::new();
    let mut bytes = 0u64;
    let total = apps.len();
    for (i, (app, title)) in apps.iter().enumerate() {
        // "[2/5] Home Assistant (homeassistant)": the web page reads these for its progress bar.
        job.log(format!("[{}/{total}] {title} ({app})", i + 1));
        // The proven local backup does the stopping, the consistent DB copy and the restart.
        let local = engine::backup(st, job, app, &[], &excludes, true).await?;
        let file = local
            .get("file")
            .and_then(Value::as_str)
            .ok_or_else(|| JobError::failed("the local backup returned no file"))?
            .to_string();
        let size = local.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
        bytes += size;
        let j = job.clone();
        let uploaded = st
            .helper
            .call_stream(
                &Request::OffboxBackup {
                    target: target.id.clone(),
                    repo: repo.clone(),
                    app: app.clone(),
                    file: file.clone(),
                },
                move |l| j.log(format!("  {l}")),
            )
            .await
            .map_err(|e| JobError::failed(format!("{app}: {e}")))?;
        let snapshot = uploaded.get("snapshot").cloned().unwrap_or(Value::Null);
        job.log(format!("  uploaded {file} ({})", render_bytes(size)));
        done.push(json!({ "app": app, "file": file, "size_bytes": size, "snapshot": snapshot }));
    }
    job.log(format!(
        "done: {} app(s), {} in all",
        done.len(),
        render_bytes(bytes)
    ));
    Ok(json!({ "target": target, "apps": done }))
}

fn render_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

// ----- snapshots and restore -----

#[derive(Deserialize)]
struct SnapQuery {
    #[serde(default)]
    target: Option<String>,
}

fn tag_value(tags: &[String], prefix: &str) -> Option<String> {
    tags.iter()
        .find_map(|t| t.strip_prefix(prefix).map(str::to_string))
}

fn snapshot_view(s: &Value) -> Value {
    let tags: Vec<String> = s
        .get("tags")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    json!({
        "id": s.get("id").cloned().unwrap_or(Value::Null),
        "short_id": s.get("short_id").cloned().unwrap_or(Value::Null),
        "time": s.get("time").cloned().unwrap_or(Value::Null),
        "hostname": s.get("hostname").cloned().unwrap_or(Value::Null),
        "app": tag_value(&tags, "hearth-app:"),
        "file": tag_value(&tags, "hearth-file:"),
        "tags": tags,
    })
}

async fn snapshots(
    AxState(st): AxState<State>,
    p: Principal,
    Query(q): Query<SnapQuery>,
) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    let target = match q.target.as_deref() {
        Some(id) => find_target(&st, id)?,
        None => load_targets(&st)
            .targets
            .into_iter()
            .next()
            .ok_or_else(|| Error::Usage("no backup target yet".into()))?,
    };
    let v = st
        .helper
        .call_long(
            &Request::OffboxSnapshots {
                target: target.id.clone(),
                repo: repo_of(&target),
            },
            std::time::Duration::from_secs(180),
        )
        .await
        .map_err(Error::Other)?;
    let list: Vec<Value> = v
        .as_array()
        .map(|a| a.iter().map(snapshot_view).collect())
        .unwrap_or_default();
    ok(json!({ "target": target, "snapshots": list }))
}

#[derive(Deserialize)]
struct RestoreBody {
    target: String,
    snapshot: String,
    app: String,
    #[serde(default)]
    dry_run: bool,
}

async fn restore(AxState(st): AxState<State>, p: Principal, Json(b): Json<RestoreBody>) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    engine::require_hearth_app(&st, &b.app).await?;
    if !proto::is_valid_restic_snapshot(&b.snapshot) {
        return Err(Error::Usage("invalid snapshot id".into()).into());
    }
    let target = find_target(&st, &b.target)?;
    if b.dry_run {
        return ok(json!({
            "would_restore": b.app,
            "snapshot": b.snapshot,
            "target": target,
            "note": "the app stops, its current data is moved aside, then it starts again",
        }));
    }
    p.require(scopes::ADMIN)?;
    let st2 = st.clone();
    let app2 = b.app.clone();
    let id = st
        .jobs
        .start(&st, "offbox-restore", &b.app, &p.actor(), move |job| async move {
            restore_job(&st2, &job, &target, &app2, &b.snapshot).await
        });
    ok(json!(JobRef { job: id }))
}

async fn restore_job(
    st: &State,
    job: &super::jobs::JobHandle,
    target: &Target,
    app: &str,
    snapshot: &str,
) -> Result<Value, JobError> {
    let repo = repo_of(target);
    job.log(format!("looking up snapshot {} on '{}'", snapshot, target.title));
    let list = st
        .helper
        .call_long(
            &Request::OffboxSnapshots {
                target: target.id.clone(),
                repo: repo.clone(),
            },
            std::time::Duration::from_secs(180),
        )
        .await
        .map_err(JobError::failed)?;
    let snaps = list
        .as_array()
        .ok_or_else(|| JobError::failed("the repository returned no snapshot list"))?;
    let snap = snaps
        .iter()
        .find(|s| {
            s.get("id").and_then(Value::as_str) == Some(snapshot)
                || s.get("short_id").and_then(Value::as_str) == Some(snapshot)
                || snapshot == "latest"
        })
        .ok_or_else(|| JobError::failed(format!("snapshot '{}' isn't in this repository", snapshot)))?;
    let tags: Vec<String> = snap
        .get("tags")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let snap_app = tag_value(&tags, "hearth-app:");
    if snap_app.as_deref() != Some(app) {
        return Err(JobError::failed(format!(
            "this snapshot belongs to '{}', not '{app}'",
            snap_app.unwrap_or_else(|| "an unknown app".into())
        )));
    }
    let file = tag_value(&tags, "hearth-file:")
        .ok_or_else(|| JobError::failed("the snapshot doesn't say which backup file it holds"))?;
    let full_id = snap
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| JobError::failed("the snapshot has no id"))?
        .to_string();
    let j = job.clone();
    let got = st
        .helper
        .call_stream(
            &Request::OffboxRestore {
                target: target.id.clone(),
                repo,
                app: app.to_string(),
                snapshot: full_id.clone(),
                file,
            },
            move |l| j.log(format!("  {l}")),
        )
        .await
        .map_err(JobError::failed)?;
    let local = got
        .get("file")
        .and_then(Value::as_str)
        .ok_or_else(|| JobError::failed("the restore produced no file"))?
        .to_string();
    job.log(format!("restoring {app} from the downloaded archive"));
    let result = engine::restore(st, job, app, &local).await?;
    Ok(json!({ "app": app, "snapshot": full_id, "restored": result }))
}

// ----- delete a snapshot -----

#[derive(Deserialize)]
struct ForgetBody {
    target: String,
    snapshot: String,
}

async fn forget(AxState(st): AxState<State>, p: Principal, Json(b): Json<ForgetBody>) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    if b.snapshot == "latest" || !proto::is_valid_restic_snapshot(&b.snapshot) {
        return Err(Error::Usage("invalid snapshot id".into()).into());
    }
    let target = find_target(&st, &b.target)?;
    let st2 = st.clone();
    let id = st.jobs.start(
        &st,
        "offbox-forget",
        "offbox",
        &p.actor(),
        move |job| async move {
            job.log(format!(
                "deleting snapshot {} from '{}'",
                b.snapshot, target.title
            ));
            let j = job.clone();
            st2.helper
                .call_stream(
                    &Request::OffboxForget {
                        target: target.id.clone(),
                        repo: repo_of(&target),
                        snapshot: b.snapshot.clone(),
                    },
                    move |l| j.log(format!("  {l}")),
                )
                .await
                .map_err(JobError::failed)?;
            Ok(json!({ "deleted": b.snapshot }))
        },
    );
    ok(json!(JobRef { job: id }))
}

// ----- sizes -----

#[derive(Deserialize)]
struct ScanBody {
    #[serde(default)]
    apps: Vec<String>,
}

async fn scan(AxState(st): AxState<State>, p: Principal, Json(b): Json<ScanBody>) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    let available = compose_apps(&st).await;
    let selected: Vec<String> = if b.apps.is_empty() {
        available.into_iter().map(|(id, _)| id).collect()
    } else {
        b.apps
    };
    let excludes = exclude_paths(&st);
    let mut out = Vec::new();
    for app in selected {
        match st
            .helper
            .call_long(
                &Request::OffboxScan {
                    app: app.clone(),
                    exclude_host_prefixes: excludes.clone(),
                },
                std::time::Duration::from_secs(300),
            )
            .await
        {
            Ok(v) => out.push(json!({
                "app": app,
                "bytes": v.get("bytes").cloned().unwrap_or(Value::Null),
                "excluded": v.get("excluded").cloned().unwrap_or(Value::Null),
            })),
            Err(e) => out.push(json!({ "app": app, "error": e })),
        }
    }
    ok(json!({ "apps": out, "excluded": excludes }))
}

// ----- schedule -----

/// Scheduled off-box backups, in `offbox-schedule.json`. Off until switched on.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Schedule {
    pub enabled: bool,
    /// `daily`, or a weekday (`sun`).
    pub day: String,
    /// Local time, `HH:MM`.
    pub time: String,
    /// The target; none means the only one.
    #[serde(default)]
    pub target: Option<String>,
    /// The apps; empty means every Docker Compose app at the time of the run.
    #[serde(default)]
    pub apps: Vec<String>,
    /// A moment before this doesn't count as missed.
    #[serde(default)]
    pub enabled_at: i64,
    #[serde(default)]
    pub last_run: Option<ScheduledRun>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct ScheduledRun {
    pub at: i64,
    /// None while it runs.
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule {
            enabled: false,
            day: "daily".into(),
            time: "03:00".into(),
            target: None,
            apps: Vec::new(),
            enabled_at: 0,
            last_run: None,
        }
    }
}

fn schedule_file(st: &State) -> PathBuf {
    st.state_dir.join("offbox-schedule.json")
}

fn load_schedule(st: &State) -> Schedule {
    std::fs::read_to_string(schedule_file(st))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_schedule(st: &State, s: &Schedule) -> Result<(), String> {
    let path = schedule_file(st);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(s).map_err(|e| e.to_string())?)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
}

fn valid_day(d: &str) -> Result<String, String> {
    if d.trim().eq_ignore_ascii_case("daily") {
        return Ok("daily".into());
    }
    super::notify_quiet::parse_day(d)
        .map(|_| d.trim().chars().take(3).collect::<String>().to_ascii_lowercase())
        .map_err(|e| format!("{e}, or daily"))
}

fn days_of(day: &str) -> Vec<jiff::civil::Weekday> {
    use jiff::civil::Weekday::*;
    if day == "daily" {
        vec![Monday, Tuesday, Wednesday, Thursday, Friday, Saturday, Sunday]
    } else {
        super::notify_quiet::parse_day(day).into_iter().collect()
    }
}

/// The latest scheduled moment at or before `now`.
fn last_moment(s: &Schedule, now: i64, tz: &jiff::tz::TimeZone) -> Option<i64> {
    let hm = super::notify_quiet::parse_hm(&s.time).ok()?;
    days_of(&s.day)
        .into_iter()
        .filter_map(|d| super::notify_quiet::last_due(now, tz, d, hm))
        .max()
}

/// The first scheduled moment after `now`.
fn next_moment(s: &Schedule, now: i64, tz: &jiff::tz::TimeZone) -> Option<i64> {
    let hm = super::notify_quiet::parse_hm(&s.time).ok()?;
    days_of(&s.day)
        .into_iter()
        .filter_map(|d| super::notify_quiet::next_due(now, tz, d, hm))
        .min()
}

/// A scheduled backup is wanted now: once per scheduled moment, never for one before it was
/// switched on, and not when the daemon was down for more than a day past it.
pub fn backup_due(s: &Schedule, now: i64, tz: &jiff::tz::TimeZone) -> bool {
    if !s.enabled {
        return false;
    }
    let last = s.last_run.as_ref().map(|l| l.at).unwrap_or(0);
    last_moment(s, now, tz).is_some_and(|due| due > last && due > s.enabled_at && now - due <= 24 * 3600)
}

fn record_scheduled(st: &State, error: Option<String>) {
    let mut s = load_schedule(st);
    let at = s.last_run.as_ref().map(|l| l.at).unwrap_or_else(now);
    s.last_run = Some(ScheduledRun {
        at,
        ok: Some(error.is_none()),
        error,
    });
    if let Err(e) = save_schedule(st, &s) {
        tracing::warn!("off-box schedule result not saved: {e}");
    }
}

/// Checked every half minute: starts the scheduled backup when it is due and no other change runs.
pub async fn scheduler(st: State) {
    tokio::time::sleep(std::time::Duration::from_secs(150)).await;
    loop {
        let s = load_schedule(&st);
        let busy = st
            .jobs
            .list()
            .iter()
            .any(|j| j.status == hearth_core::model::JobStatus::Running);
        if !busy && backup_due(&s, now(), &super::notify_quiet::host_tz()) {
            let mut s2 = s.clone();
            s2.last_run = Some(ScheduledRun {
                at: now(),
                ok: None,
                error: None,
            });
            let _ = save_schedule(&st, &s2);
            // Apps removed since the schedule was saved are skipped, not an error.
            let available: Vec<String> = compose_apps(&st).await.into_iter().map(|(id, _)| id).collect();
            let apps: Vec<String> = s.apps.iter().filter(|a| available.contains(a)).cloned().collect();
            let started = if !s.apps.is_empty() && apps.is_empty() {
                Err("none of the scheduled apps are installed any more".to_string())
            } else {
                resolve_run(&st, s.target.as_deref(), &apps)
                    .await
                    .map_err(|e| e.to_string())
            };
            match started {
                Ok((target, selected)) => {
                    tracing::info!(target = %target.id, apps = selected.len(), "scheduled off-box backup");
                    start_run(&st, target, selected, "schedule", true);
                }
                Err(e) => {
                    tracing::warn!("scheduled off-box backup not started: {e}");
                    record_scheduled(&st, Some(e.clone()));
                    st.notifier.emit(
                        "backup_failed",
                        super::notify_events::msg(
                            super::notify::Level::Failed,
                            "Scheduled off-box backup didn't start".to_string(),
                            vec![e],
                            super::notify_events::link(&st, "/backups"),
                        ),
                    );
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}

#[derive(Serialize)]
struct ScheduleView {
    #[serde(flatten)]
    schedule: Schedule,
    next_local: Option<String>,
}

fn schedule_view(st: &State) -> ScheduleView {
    let s = load_schedule(st);
    let tz = super::notify_quiet::host_tz();
    let next_local = s
        .enabled
        .then(|| next_moment(&s, now(), &tz))
        .flatten()
        .and_then(|t| jiff::Timestamp::from_second(t).ok())
        .map(|t| t.to_zoned(tz.clone()).strftime("%a %Y-%m-%d %H:%M").to_string());
    ScheduleView {
        schedule: s,
        next_local,
    }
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
    /// An empty string means "the only target".
    target: Option<String>,
    apps: Option<Vec<String>>,
}

async fn schedule_set(
    AxState(st): AxState<State>,
    p: Principal,
    Json(b): Json<ScheduleBody>,
) -> ApiResult<ScheduleView> {
    p.require(scopes::ADMIN)?;
    let mut s = load_schedule(&st);
    if let Some(d) = &b.day {
        s.day = valid_day(d).map_err(Error::Usage)?;
    }
    if let Some(t) = &b.time {
        s.time = super::notify_quiet::fmt_hm(super::notify_quiet::parse_hm(t).map_err(Error::Usage)?);
    }
    if let Some(t) = &b.target {
        s.target = if t.is_empty() {
            None
        } else {
            Some(find_target(&st, t)?.id)
        };
    }
    if let Some(apps) = b.apps {
        let available: Vec<String> = compose_apps(&st).await.into_iter().map(|(id, _)| id).collect();
        if let Some(bad) = apps.iter().find(|a| !available.contains(a)) {
            return Err(Error::Usage(format!("'{bad}' can't be backed up off-box")).into());
        }
        s.apps = apps;
    }
    if let Some(e) = b.enabled {
        if e && !s.enabled {
            s.enabled_at = now();
        }
        s.enabled = e;
    }
    save_schedule(&st, &s).map_err(Error::Other)?;
    tracing::info!(enabled = s.enabled, day = %s.day, time = %s.time, apps = s.apps.len(), by = %p.actor(), "off-box schedule changed");
    ok(schedule_view(&st))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod schedule_tests {
    use super::*;

    fn at(s: &str) -> i64 {
        s.parse::<jiff::Timestamp>().unwrap().as_second()
    }

    #[test]
    fn daily_runs_once_per_day_and_never_by_default() {
        let tz = jiff::tz::TimeZone::UTC;
        let mut s = Schedule::default();
        assert!(!backup_due(&s, at("2026-12-09T03:05:00Z"), &tz));
        s.enabled = true;
        s.enabled_at = at("2026-12-08T12:00:00Z");
        assert!(!backup_due(&s, at("2026-12-09T02:59:00Z"), &tz));
        assert!(backup_due(&s, at("2026-12-09T03:05:00Z"), &tz));
        s.last_run = Some(ScheduledRun {
            at: at("2026-12-09T03:05:00Z"),
            ..Default::default()
        });
        assert!(!backup_due(&s, at("2026-12-09T20:00:00Z"), &tz));
        assert!(backup_due(&s, at("2026-12-10T03:00:30Z"), &tz));
    }

    #[test]
    fn weekly_waits_for_its_day_and_skips_moments_before_switching_on() {
        let tz = jiff::tz::TimeZone::UTC;
        let s = Schedule {
            enabled: true,
            day: "sun".into(),
            time: "04:00".into(),
            enabled_at: at("2026-12-13T05:00:00Z"), // a Sunday, after 04:00
            ..Default::default()
        };
        assert!(!backup_due(&s, at("2026-12-13T06:00:00Z"), &tz));
        assert!(!backup_due(&s, at("2026-12-16T04:30:00Z"), &tz));
        assert!(backup_due(&s, at("2026-12-20T04:30:00Z"), &tz));
    }

    #[test]
    fn days_are_checked() {
        assert_eq!(valid_day("Daily").unwrap(), "daily");
        assert_eq!(valid_day("sunday").unwrap(), "sun");
        assert!(valid_day("someday").is_err());
    }
}
