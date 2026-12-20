//! Automatic app updates at the daily `auto_updates` time.
//!
//! For every Docker Compose app Hearth manages (not read-only), an update is one of:
//! - the same tag has a newer build (`engine::update`), and
//! - a newer tag exists on the same major line (`newer_in_track`, e.g. v3.4.1 → v3.4.2): the tag
//!   in the compose file is changed and applied with the normal apply path (health check and
//!   rollback on failure).
//!
//! A new major version is never applied. Each app update runs as its own normal `update` job
//! (actor `schedule`), so it uses the app's lock and shows up in the job list like any other.

use super::State;
use super::apps;
use super::engine;
use super::jobs::{JobError, JobHandle};
use hearth_core::model::{AppKind, JobStatus};
use hearth_registry::ImageRef;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

/// Updates every managed compose app that has an update available, one at a time.
pub async fn run(st: &State, job: &JobHandle) -> Result<Value, JobError> {
    let (list, warnings) = apps::list(st).await;
    for w in warnings {
        job.log(format!("warning: {w}"));
    }
    let mut updated: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut messages: Vec<String> = Vec::new();
    let mut up_to_date = 0usize;
    for a in list {
        if a.summary.kind != AppKind::Compose || a.summary.read_only {
            continue;
        }
        let id = a.summary.id.clone();
        let plan = match engine::plan_update(st, &id).await {
            Ok(p) => p,
            Err(e) => {
                job.log(format!("{id}: cannot check for updates: {e}"));
                continue;
            }
        };
        if plan.services.is_empty() {
            up_to_date += 1;
            continue;
        }
        job.log(format!("{id}: update available"));
        let (st2, app2) = (st.clone(), id.clone());
        let jid = st.jobs.start(st, "update", &id, "schedule", move |j| async move {
            auto_update_app(&st2, &j, &app2).await
        });
        let outcome = loop {
            if let Some(j) = st.jobs.get(&jid, usize::MAX)
                && j.status.is_done()
            {
                break j;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        if outcome.status == JobStatus::Succeeded {
            job.log(format!("{id}: updated"));
            updated.push(id);
        } else {
            let why = outcome.error.unwrap_or_default();
            job.log(format!("{id}: update failed: {why}"));
            messages.push(format!("{id}: {why}"));
            failed.push(id);
        }
    }
    job.log(format!(
        "{} app(s) updated, {} already up to date, {} failed",
        updated.len(),
        up_to_date,
        failed.len()
    ));
    if !failed.is_empty() {
        return Err(JobError::failed(format!(
            "{} app(s) updated, {} failed: {}",
            updated.len(),
            failed.len(),
            messages.join("; ")
        )));
    }
    Ok(json!({ "updated": updated, "up_to_date": up_to_date }))
}

/// Newer tags on the same major line, as (service, old reference, new reference).
/// Digest-pinned references are left alone: their pin only moves when a person changes it.
pub fn tag_changes(images: &[hearth_core::model::ImageVersion]) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for img in images {
        let Some(tag) = img.latest.as_ref().and_then(|l| l.newer_in_track.as_deref()) else {
            continue;
        };
        if img.reference.contains('@') {
            continue;
        }
        let Some(new_ref) = retag(&img.reference, tag) else {
            continue;
        };
        out.push((img.service.clone(), img.reference.clone(), new_ref));
    }
    out
}

/// Updates one app: first newer tags on the same major line, then newer builds of the same tag.
async fn auto_update_app(st: &State, job: &JobHandle, app: &str) -> Result<Value, JobError> {
    // The update plan only lists services whose same-tag digest changed, so newer tags in the same
    // major line come from the app's version check instead (a tag can be newer while its digest
    // is up to date).
    let (all, _) = apps::list(st).await;
    let Some(detail) = all.iter().find(|a| a.summary.id == app) else {
        return Err(JobError::failed(format!("app not found: {app}")));
    };
    let changes: Vec<(String, String, String)> = tag_changes(&detail.summary.images);
    for (service, old, new_ref) in &changes {
        job.log(format!(
            "{service}: newer version in the same major line: {old} → {new_ref}"
        ));
    }
    if !changes.is_empty() {
        let (cur_compose, cur_env) = engine::read_files(st, app).await.map_err(JobError::failed)?;
        let new_compose = retag_compose(&cur_compose, &changes).map_err(JobError::failed)?;
        let sets = BTreeMap::new();
        let (apply_plan, n) =
            engine::plan_apply(st, app, &new_compose, &sets, Some((&cur_compose, &cur_env))).await;
        if !apply_plan.errors.is_empty() {
            return Err(JobError::failed(format!(
                "the new tag would not apply: {}",
                apply_plan.errors.join("; ")
            )));
        }
        let env_text = crate::compose_norm::render_env(&n.env).map_err(JobError::failed)?;
        let names: Vec<String> = changes
            .iter()
            .map(|(svc, old, new)| format!("{svc}: {old} → {new}"))
            .collect();
        let message = format!("automatic update: {}", names.join(", "));
        engine::apply_files(st, job, app, &n.compose, &env_text, &message, "schedule").await?;
    }
    // Newer builds of the same tag (and any service left after a tag change).
    let plan = engine::plan_update(st, app)
        .await
        .map_err(|e| JobError::failed(e.to_string()))?;
    if plan.services.is_empty() {
        job.log("already up to date");
        return Ok(json!({ "app": app, "updated": [] }));
    }
    engine::update(st, job, app, "schedule").await
}

/// The same reference with another tag, kept in the form the compose file uses
/// (`linuxserver/jellyfin:10.9.0` stays short; no digest is kept).
pub fn retag(reference: &str, tag: &str) -> Option<String> {
    if tag.is_empty()
        || !tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return None;
    }
    ImageRef::parse(reference).ok()?;
    let no_digest = reference.split('@').next()?.trim();
    let last_slash = no_digest.rfind('/');
    match no_digest.rfind(':') {
        Some(i) if last_slash.is_none_or(|j| i > j) => Some(format!("{}:{tag}", &no_digest[..i])),
        _ => Some(format!("{no_digest}:{tag}")),
    }
}

/// Rewrites the image tag of the named services in a compose file.
/// `changes` holds (service, old reference, new reference).
pub fn retag_compose(compose: &str, changes: &[(String, String, String)]) -> Result<String, String> {
    let mut doc: Value = serde_yaml_ng::from_str(compose).map_err(|e| e.to_string())?;
    for (service, old, new) in changes {
        let svc = doc
            .get_mut("services")
            .and_then(|s| s.get_mut(service))
            .ok_or_else(|| format!("no service '{service}' in the compose file"))?;
        let current = svc.get("image").and_then(Value::as_str).unwrap_or_default();
        if current != old {
            return Err(format!("service '{service}' uses image '{current}', not '{old}'"));
        }
        svc["image"] = Value::String(new.clone());
    }
    serde_yaml_ng::to_string(&doc).map_err(|e| e.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn tag_changes_take_only_unpinned_newer_tags() {
        let images: Vec<hearth_core::model::ImageVersion> = serde_json::from_value(json!([
            {
                "service": "web",
                "reference": "ghcr.io/immich-app/immich-server:v3.4.1",
                "latest": { "checked_at": 1, "digest": null, "version": null, "update_available": false,
                            "pinned": false, "newer_in_track": "v3.4.2", "newer_major": "v4", "error": null }
            },
            {
                "service": "db",
                "reference": "postgres:16@sha256:abc",
                "latest": { "checked_at": 1, "digest": null, "version": null, "update_available": false,
                            "pinned": true, "newer_in_track": "16.1", "newer_major": null, "error": null }
            },
            {
                "service": "cache",
                "reference": "redis:7",
                "latest": { "checked_at": 1, "digest": null, "version": null, "update_available": false,
                            "pinned": false, "newer_in_track": null, "newer_major": null, "error": null }
            }
        ]))
        .unwrap();
        assert_eq!(
            tag_changes(&images),
            vec![(
                "web".to_string(),
                "ghcr.io/immich-app/immich-server:v3.4.1".to_string(),
                "ghcr.io/immich-app/immich-server:v3.4.2".to_string()
            )]
        );
    }

    #[test]
    fn tags_keep_the_written_form() {
        assert_eq!(
            retag("linuxserver/jellyfin:10.9.0", "10.10.0").as_deref(),
            Some("linuxserver/jellyfin:10.10.0")
        );
        assert_eq!(
            retag("ghcr.io/immich-app/immich-server:v3.4.1", "v3.4.2").as_deref(),
            Some("ghcr.io/immich-app/immich-server:v3.4.2")
        );
        assert_eq!(retag("nginx", "1.28").as_deref(), Some("nginx:1.28"));
        assert_eq!(
            retag("localhost:5000/foo/app:1.2", "1.3").as_deref(),
            Some("localhost:5000/foo/app:1.3")
        );
        assert_eq!(
            retag("ghcr.io/a/b:v1@sha256:abc", "v2").as_deref(),
            Some("ghcr.io/a/b:v2")
        );
        assert_eq!(retag("nginx:1", "bad tag"), None);
        assert_eq!(retag("", "1"), None);
    }

    #[test]
    fn compose_tags_are_rewritten_and_checked() {
        let compose =
            "services:\n  web:\n    image: linuxserver/jellyfin:10.9.0\n  db:\n    image: postgres:16\n";
        let out = retag_compose(
            compose,
            &[(
                "web".into(),
                "linuxserver/jellyfin:10.9.0".into(),
                "linuxserver/jellyfin:10.10.0".into(),
            )],
        )
        .unwrap();
        assert!(out.contains("linuxserver/jellyfin:10.10.0"));
        assert!(out.contains("postgres:16"));
        assert!(
            retag_compose(
                compose,
                &[(
                    "web".into(),
                    "linuxserver/jellyfin:9.0.0".into(),
                    "linuxserver/jellyfin:10.10.0".into(),
                )]
            )
            .is_err()
        );
        assert!(retag_compose(compose, &[("nope".into(), "x:1".into(), "x:2".into(),)]).is_err());
    }
}
