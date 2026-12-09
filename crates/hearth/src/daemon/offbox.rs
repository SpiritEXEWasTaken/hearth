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
use hearth_core::model::{AppKind, JobRef, scopes};
use hearth_core::output::Envelope;
use hearth_core::proto::{self, Request};
use hearth_core::Error;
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
    let apps: Vec<Value> = compose_apps(&st)
        .await
        .into_iter()
        .map(|(id, title)| json!({ "id": id, "title": title }))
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

async fn add_target(AxState(st): AxState<State>, p: Principal, Json(b): Json<TargetBody>) -> ApiResult<Value> {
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
            return Err(Error::Usage("a B2 target needs the account id and the application key".into()).into());
        }
        format!("b2:{path}")
    } else {
        path.clone()
    };
    if !proto::is_valid_offbox_repo(&repo) {
        return Err(Error::Usage(
            if kind == "b2" {
                "the B2 path must be 'bucket' or 'bucket:folder'".into()
            } else {
                "the local path must be an absolute folder (with no '..')".into()
            },
        )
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

async fn remove_target(AxState(st): AxState<State>, p: Principal, Path(id): Path<String>) -> ApiResult<Value> {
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
    let _ = st.helper.call(&Request::OffboxDropSecret { target: id.clone() }).await;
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
    let target = match b.target.as_deref() {
        Some(id) => find_target(&st, id)?,
        None => {
            let all = load_targets(&st).targets;
            match all.len() {
                0 => {
                    return Err(Error::Usage(
                        "no backup target yet: add one on the Backups page first".into(),
                    )
                    .into());
                }
                1 => all[0].clone(),
                _ => {
                    return Err(Error::Usage(
                        "more than one target: choose one (target)".into(),
                    )
                    .into());
                }
            }
        }
    };
    let available = compose_apps(&st).await;
    let selected: Vec<(String, String)> = if b.apps.is_empty() {
        available.clone()
    } else {
        let mut out = Vec::new();
        for app in &b.apps {
            let Some((id, title)) = available.iter().find(|(id, _)| id == app) else {
                return Err(Error::Usage(format!(
                    "'{app}' can't be backed up off-box (only Docker Compose apps for now)"
                ))
                .into());
            };
            out.push((id.clone(), title.clone()));
        }
        out
    };
    if selected.is_empty() {
        return Err(Error::Usage("there are no Docker Compose apps to back up".into()).into());
    }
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
    let st2 = st.clone();
    let target2 = target.clone();
    let apps2 = selected.clone();
    let id = st.jobs.start(
        &st,
        "offbox-backup",
        "offbox",
        &p.actor(),
        move |job| async move { run_job(&st2, &job, &target2, &apps2).await },
    );
    ok(json!(JobRef { job: id }))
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
        if target.kind == "b2" { "Backblaze B2" } else { "local folder" }
    ));
    let excludes = exclude_paths(st);
    if !excludes.is_empty() {
        job.log(format!("leaving out: {}", excludes.join(", ")));
    }
    let mut done = Vec::new();
    let mut bytes = 0u64;
    for (app, title) in apps {
        job.log(format!("{title} ({app}):"));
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
        job.log(format!(
            "  uploaded {file} ({})",
            render_bytes(size)
        ));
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
    tags.iter().find_map(|t| t.strip_prefix(prefix).map(str::to_string))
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
    let id = st.jobs.start(
        &st,
        "offbox-restore",
        &b.app,
        &p.actor(),
        move |job| async move { restore_job(&st2, &job, &target, &app2, &b.snapshot).await },
    );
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
        .map_err(|e| JobError::failed(e))?;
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
        .map_err(|e| JobError::failed(e))?;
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
    let id = st.jobs.start(&st, "offbox-forget", "offbox", &p.actor(), move |job| async move {
        job.log(format!("deleting snapshot {} from '{}'", b.snapshot, target.title));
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
            .map_err(|e| JobError::failed(e))?;
        Ok(json!({ "deleted": b.snapshot }))
    });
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
