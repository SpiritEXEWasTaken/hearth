//! Restart recipes: saved multi-step restarts run as one job, e.g. restart Home Assistant, wait until
//! it's healthy, then restart Music Assistant. Each start/restart step waits for the app to come up
//! healthy (the same check as a normal restart) before the next step runs; a failed step stops the
//! recipe. A dry run lists the steps without doing anything.
//!
//! Stored in `<state>/recipes.json`.

use super::State;
use super::api::ApiError;
use super::api_changes::{actor, can_write};
use super::auth::Principal;
use super::engine::StateAction;
use super::jobs::{JobError, JobHandle};
use axum::extract::{Path, State as AxState};
use axum::routing::{get, post};
use axum::{Json, Router};
use hearth_core::Error;
use hearth_core::model::{JobRef, scopes};
use hearth_core::output::Envelope;
use hearth_core::proto;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

const MAX_STEPS: usize = 20;
const MAX_WAIT_SECS: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Start,
    Stop,
    Restart,
    /// Pause for `secs` seconds (no app).
    Wait,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub action: Action,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    pub id: String,
    pub name: String,
    pub steps: Vec<Step>,
}

fn file(st: &State) -> PathBuf {
    st.state_dir.join("recipes.json")
}

fn load(st: &State) -> Vec<Recipe> {
    std::fs::read_to_string(file(st))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save(st: &State, list: &[Recipe]) -> Result<(), Error> {
    let path = file(st);
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(list).map_err(|e| Error::Other(e.to_string()))?;
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| Error::Other(format!("can't save recipes: {e}")))
}

/// Checks a recipe's shape; `known` is the app ids that exist.
pub fn validate(r: &Recipe, known: &[String]) -> Result<(), String> {
    let id_ok = !r.id.is_empty()
        && r.id.len() <= 40
        && r.id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !id_ok {
        return Err("the id must be 1-40 lowercase letters, digits or dashes".into());
    }
    if r.name.trim().is_empty() {
        return Err("give the recipe a name".into());
    }
    if r.steps.is_empty() || r.steps.len() > MAX_STEPS {
        return Err(format!("a recipe needs 1-{MAX_STEPS} steps"));
    }
    for (i, s) in r.steps.iter().enumerate() {
        let n = i + 1;
        match s.action {
            Action::Wait => match s.secs {
                Some(x) if (1..=MAX_WAIT_SECS).contains(&x) => {}
                _ => return Err(format!("step {n}: wait 1-{MAX_WAIT_SECS} seconds")),
            },
            _ => match &s.app {
                Some(a) if known.contains(a) => {}
                Some(a) => return Err(format!("step {n}: there's no app '{a}'")),
                None => return Err(format!("step {n}: pick an app")),
            },
        }
    }
    Ok(())
}

/// One line per step, for the dry run and the job log.
pub fn describe(s: &Step) -> String {
    let app = s.app.as_deref().unwrap_or("?");
    match s.action {
        Action::Start => format!("start {app} and wait until it's healthy"),
        Action::Stop => format!("stop {app}"),
        Action::Restart => format!("restart {app} and wait until it's healthy"),
        Action::Wait => format!("wait {} s", s.secs.unwrap_or(0)),
    }
}

async fn app_ids(st: &State) -> Vec<String> {
    super::apps::list(st)
        .await
        .0
        .into_iter()
        .map(|a| a.summary.id)
        .collect()
}

async fn run_step(st: &State, job: &JobHandle, s: &Step) -> Result<(), JobError> {
    let (app, action) = match (s.action, &s.app) {
        (Action::Wait, _) => {
            tokio::time::sleep(std::time::Duration::from_secs(s.secs.unwrap_or(0))).await;
            return Ok(());
        }
        (_, None) => return Err(JobError::failed("step has no app")),
        (Action::Start, Some(a)) => (a, StateAction::Start),
        (Action::Stop, Some(a)) => (a, StateAction::Stop),
        (Action::Restart, Some(a)) => (a, StateAction::Restart),
    };
    if let Some(d) = super::kinds::find(st, app).await {
        let ua = match action {
            StateAction::Start => proto::UnitAction::Start,
            StateAction::Stop => proto::UnitAction::Stop,
            StateAction::Restart => proto::UnitAction::Restart,
        };
        super::kinds::set_running(st, job, app, &d, ua).await?;
    } else {
        super::engine::set_running(st, job, app, action).await?;
    }
    Ok(())
}

pub fn routes() -> Router<State> {
    Router::new()
        .route("/v1/recipes", get(list).post(upsert))
        .route("/v1/recipes/{id}", axum::routing::delete(remove))
        .route("/v1/recipes/{id}/run", post(run))
}

async fn list(AxState(st): AxState<State>, p: Principal) -> ApiResult<Vec<Recipe>> {
    p.require(scopes::READ)?;
    Ok(Json(Envelope::success(load(&st))))
}

async fn upsert(AxState(st): AxState<State>, p: Principal, Json(r): Json<Recipe>) -> ApiResult<Recipe> {
    p.require(scopes::READ)?;
    can_write(&p)?;
    validate(&r, &app_ids(&st).await).map_err(Error::Usage)?;
    let mut all = load(&st);
    match all.iter_mut().find(|x| x.id == r.id) {
        Some(x) => *x = r.clone(),
        None => all.push(r.clone()),
    }
    save(&st, &all)?;
    Ok(Json(Envelope::success(r)))
}

async fn remove(AxState(st): AxState<State>, p: Principal, Path(id): Path<String>) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    can_write(&p)?;
    let mut all = load(&st);
    let before = all.len();
    all.retain(|r| r.id != id);
    if all.len() == before {
        return Err(Error::NotFound {
            what: "recipe",
            name: id,
        }
        .into());
    }
    save(&st, &all)?;
    Ok(Json(Envelope::success(json!({ "removed": id }))))
}

#[derive(Deserialize, Default)]
struct RunBody {
    #[serde(default)]
    dry_run: bool,
}

async fn run(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
    body: Option<Json<RunBody>>,
) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    can_write(&p)?;
    let r = load(&st)
        .into_iter()
        .find(|r| r.id == id)
        .ok_or_else(|| Error::NotFound {
            what: "recipe",
            name: id.clone(),
        })?;
    let steps: Vec<String> = r.steps.iter().map(describe).collect();
    if body.is_some_and(|b| b.dry_run) {
        return Ok(Json(Envelope::success(
            json!({ "dry_run": true, "steps": steps }),
        )));
    }
    validate(&r, &app_ids(&st).await).map_err(Error::Usage)?;
    let st2 = st.clone();
    let job_id = st.jobs.start(
        &st,
        "recipe",
        &format!("recipe:{}", r.id),
        &actor(&p),
        move |job| async move {
            let n = r.steps.len();
            for (i, s) in r.steps.iter().enumerate() {
                job.log(format!("step {}/{n}: {}", i + 1, describe(s)));
                if let Err(e) = run_step(&st2, &job, s).await {
                    job.log(format!("step {} failed, so the recipe stopped here", i + 1));
                    return Err(e);
                }
            }
            Ok(json!({ "recipe": r.id, "steps": n }))
        },
    );
    Ok(Json(Envelope::success(json!(JobRef { job: job_id }))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(action: Action, app: Option<&str>, secs: Option<u64>) -> Step {
        Step {
            action,
            app: app.map(String::from),
            secs,
        }
    }

    #[test]
    fn validates() {
        let known = vec!["homeassistant".to_string(), "music-assistant".to_string()];
        let mut r = Recipe {
            id: "ha-then-ma".into(),
            name: "HA then Music Assistant".into(),
            steps: vec![
                step(Action::Restart, Some("homeassistant"), None),
                step(Action::Wait, None, Some(10)),
                step(Action::Restart, Some("music-assistant"), None),
            ],
        };
        assert_eq!(validate(&r, &known), Ok(()));
        r.steps.push(step(Action::Restart, Some("nope"), None));
        assert!(matches!(validate(&r, &known), Err(e) if e.contains("no app 'nope'")));
        r.steps.pop();
        r.steps.push(step(Action::Wait, None, Some(0)));
        assert!(validate(&r, &known).is_err());
        r.steps.pop();
        r.id = "Bad Id".into();
        assert!(validate(&r, &known).is_err());
    }

    #[test]
    fn describes() {
        assert_eq!(describe(&step(Action::Wait, None, Some(5))), "wait 5 s");
        assert!(describe(&step(Action::Restart, Some("x"), None)).contains("healthy"));
    }
}
