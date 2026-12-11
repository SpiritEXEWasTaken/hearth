//! Store API (M6a): the catalog, entry pages with host checks, installs, and links between
//! installed apps and store entries.

use super::State;
use super::api::ApiError;
use super::auth::Principal;
use super::store::{self, Answers, HostFacts, InstallPlan};
use axum::extract::{Path, State as AxState};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hearth_core::Error;
use hearth_core::model::{JobRef, scopes};
use hearth_core::output::Envelope;
use hearth_store::catalog::{Category, ImageInfo, IndexApp};
use hearth_store::model::Entry;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

fn ok<T: Serialize>(data: T) -> ApiResult<T> {
    Ok(Json(Envelope::success(data)))
}

fn can_write(p: &Principal) -> Result<(), ApiError> {
    p.require(scopes::APPS_WRITE).map_err(|_| {
        ApiError(Error::Unauthorized(
            "installing apps needs the 'apps:write' scope (or an admin account)".into(),
        ))
    })
}

pub fn routes() -> Router<State> {
    Router::new()
        .route("/v1/store", get(list))
        .route("/v1/store/refresh", post(refresh))
        .route("/v1/store/apps/{id}", get(entry))
        .route("/v1/store/apps/{id}/plan", post(plan))
        .route("/v1/store/apps/{id}/install", post(install))
        .route("/v1/store/icons/{id}", get(icon))
        .route("/v1/store/files/{id}/{*path}", get(file))
        .route("/v1/apps/{id}/store", get(app_store).post(app_link))
        .route("/v1/apps/{id}/credentials", get(credentials))
        .route("/v1/apps/{id}/setup", post(run_setup))
        .route("/v1/apps/{id}/addons", get(app_addons).post(link_addon))
        .route("/v1/apps/{id}/native-update", post(native_update))
        .route("/v1/apps/{id}/native-version", get(native_version))
}

#[derive(Serialize)]
struct StoreApp {
    #[serde(flatten)]
    app: IndexApp,
    /// Names of installed apps from this entry.
    installed: Vec<String>,
}

#[derive(Serialize)]
struct StoreList {
    source: Option<String>,
    generated: Option<u64>,
    refreshed_at: Option<i64>,
    error: Option<String>,
    categories: Vec<Category>,
    apps: Vec<StoreApp>,
    host: HostFacts,
}

#[derive(Deserialize, Default)]
struct NativeUpdateBody {
    #[serde(default)]
    pub dry_run: bool,
}

/// A program app's Update button: runs the store entry's `update` steps for its user (native) or
/// the package manager's (package).
async fn native_update(
    AxState(st): AxState<State>,
    p: Principal,
    Path(app): Path<String>,
    Json(b): Json<NativeUpdateBody>,
) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    if b.dry_run {
        return ok(json!({ "would_update": app }));
    }
    can_write(&p)?;
    let st2 = st.clone();
    let app2 = app.clone();
    let act = p.actor();
    let act2 = act.clone();
    let id = st.jobs.start(&st, "update", &app, &act, move |job| async move {
        store::update_program(&st2, &job, &app2, &act2).await
    });
    ok(json!(JobRef { job: id }))
}

/// The version a program app prints now (read-only).
async fn native_version(
    AxState(st): AxState<State>,
    p: Principal,
    Path(app): Path<String>,
) -> ApiResult<Value> {
    p.require(scopes::READ)?;
    let def = super::kinds::find(&st, &app).await.ok_or_else(|| {
        ApiError(Error::NotFound {
            what: "program app",
            name: app.clone(),
        })
    })?;
    // A package app has no user's program to ask: apt knows the version.
    if def.kind == hearth_core::model::AppKind::Package {
        let package = def.package.clone().unwrap_or_else(|| app.clone());
        let v = st
            .helper
            .call(&hearth_core::proto::Request::PackageEntryVersion { package })
            .await
            .map_err(Error::Other)?;
        return ok(v);
    }
    let (Some(user), Some(argv)) = (def.user.clone(), def.version_cmd.clone()) else {
        return ok(json!({ "version": null }));
    };
    let v = st
        .helper
        .call(&hearth_core::proto::Request::NativeVersion { user, argv })
        .await
        .map_err(Error::Other)?;
    ok(v)
}

/// installed app name → store entry
async fn installed_map(st: &State) -> BTreeMap<String, String> {
    let (apps, _) = super::apps::list(st).await;
    apps.iter()
        .filter_map(|a| {
            store::linked_entry(st, &a.summary.id, a.store_app_id.as_deref())
                .map(|e| (a.summary.id.clone(), e))
        })
        .collect()
}

async fn list(AxState(st): AxState<State>, p: Principal) -> ApiResult<StoreList> {
    p.require(scopes::READ)?;
    // The two halves do not need each other: listing the apps (Docker) and asking the host what
    // it has (the helper) run at the same time, so the page waits for the slower one only.
    let (installed, host) = tokio::join!(installed_map(&st), store::host_facts(&st, Vec::new()));
    let (refreshed_at, error) = st.store.status();
    let index = st.store.index();
    let Some(index) = index else {
        return ok(StoreList {
            source: None,
            generated: None,
            refreshed_at,
            error: error.or_else(|| Some("the store catalog hasn't been downloaded yet".into())),
            categories: Vec::new(),
            apps: Vec::new(),
            host,
        });
    };
    let apps = index
        .apps
        .iter()
        .map(|a| StoreApp {
            app: a.clone(),
            installed: installed
                .iter()
                .filter(|(_, e)| *e == &a.id)
                .map(|(n, _)| n.clone())
                .collect(),
        })
        .collect();
    ok(StoreList {
        source: Some(index.source.clone()),
        generated: Some(index.generated),
        refreshed_at,
        error,
        categories: index.categories.clone(),
        apps,
        host,
    })
}

async fn refresh(AxState(st): AxState<State>, p: Principal) -> ApiResult<Value> {
    can_write(&p)?;
    let (apps, downloaded) = st.store.refresh().await.map_err(Error::Other)?;
    ok(json!({ "apps": apps, "downloaded": downloaded }))
}

#[derive(Serialize)]
struct EntryView {
    app: IndexApp,
    entry: Entry,
    images: Vec<ImageInfo>,
    installed: Vec<String>,
    /// The install plan with default answers (host checks included).
    plan: InstallPlan,
}

async fn entry(AxState(st): AxState<State>, p: Principal, Path(id): Path<String>) -> ApiResult<EntryView> {
    p.require(scopes::READ)?;
    let (app, bundle) = st.store.bundle(&id).ok_or_else(|| Error::NotFound {
        what: "store app",
        name: id.clone(),
    })?;
    // The plan and the "is it installed" list are independent, so ask for both at once. The plan
    // lists the apps itself (for add-ons), and that list is the cached one, so this is one
    // listing for the whole request instead of three.
    let answers = Answers::default();
    let (plan, installed) = tokio::join!(
        store::plan(&st, &id, &answers),
        async {
            installed_map(&st)
                .await
                .into_iter()
                .filter(|(_, e)| e == &id)
                .map(|(n, _)| n)
                .collect::<Vec<String>>()
        }
    );
    let plan = plan.map_err(Error::Other)?;
    ok(EntryView {
        app,
        entry: bundle.entry,
        images: bundle.images,
        installed,
        plan,
    })
}

async fn plan(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
    Json(a): Json<Answers>,
) -> ApiResult<InstallPlan> {
    p.require(scopes::READ)?;
    ok(store::plan(&st, &id, &a).await.map_err(Error::Usage)?)
}

#[derive(Deserialize)]
struct InstallBody {
    #[serde(flatten)]
    answers: Answers,
    #[serde(default)]
    dry_run: bool,
}

async fn install(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<InstallBody>,
) -> Result<Response, ApiError> {
    p.require(scopes::READ)?;
    if b.dry_run {
        let plan = store::plan(&st, &id, &b.answers).await.map_err(Error::Usage)?;
        return Ok(Json(Envelope::success(plan)).into_response());
    }
    can_write(&p)?;
    let plan = store::plan(&st, &id, &b.answers).await.map_err(Error::Usage)?;
    // apt changes /usr and /etc as root: like a native app that runs as root, this needs the
    // system:write scope too, not just apps:write.
    if plan.kind == "package" {
        p.require(scopes::SYSTEM_WRITE).map_err(|_| {
            ApiError(Error::Unauthorized(
                "installing a system package needs the 'system:write' scope (or an admin account)".into(),
            ))
        })?;
    }
    if !plan.ok {
        let errs: Vec<String> = plan
            .checks
            .iter()
            .filter(|c| c.level == "error")
            .map(|c| c.message.clone())
            .collect();
        return Err(Error::Usage(errs.join("; ")).into());
    }
    let st2 = st.clone();
    let actor = p.actor();
    let mut answers = b.answers;
    answers.name = Some(plan.name.clone());
    let actor2 = actor.clone();
    let job = st
        .jobs
        .start(&st, "install", &plan.name, &actor, move |job| async move {
            store::install(&st2, &job, &id, answers, &actor2).await
        });
    Ok(Json(Envelope::success(JobRef { job })).into_response())
}

fn image_response(ctype: String, bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, ctype),
            (header::CACHE_CONTROL, "private, max-age=86400".to_string()),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; sandbox".to_string(),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        bytes,
    )
        .into_response()
}

async fn icon(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    p.require(scopes::READ)?;
    let (ctype, bytes) = st.store.icon(&id).ok_or_else(|| Error::NotFound {
        what: "store icon",
        name: id.clone(),
    })?;
    Ok(image_response(ctype, bytes))
}

async fn file(
    AxState(st): AxState<State>,
    p: Principal,
    Path((id, path)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    p.require(scopes::READ)?;
    let (ctype, bytes) = st.store.file(&id, &path).await.map_err(Error::Other)?;
    Ok(image_response(ctype, bytes))
}

#[derive(Serialize)]
struct AppStoreView {
    /// The store entry this app belongs to.
    entry: Option<String>,
    /// `installed` (from the store) or `linked` (linked by you).
    how: Option<String>,
    /// `compose` or `native` (a program installed into a person's home folder).
    kind: Option<String>,
    name: Option<String>,
    notice: Option<String>,
    after_install: Vec<String>,
    /// A store entry that looks like this app, when it isn't linked yet.
    suggestion: Option<Suggestion>,
    /// Sign-in details Hearth generated (labels only; values need apps:write).
    credentials: Vec<String>,
    /// The guided setup, for apps installed from an entry that has one.
    setup: Option<AppSetup>,
}

#[derive(Serialize)]
struct AppSetup {
    /// `done`, `existing`, `failed`, or nothing when it never ran.
    state: Option<String>,
    message: Option<String>,
    /// Whether there are steps Hearth can run (again).
    can_run: bool,
    checklist: Vec<String>,
}

async fn app_setup(st: &State, app: &str) -> Option<AppSetup> {
    let (spec, port) = store::setup_of(st, app).await?;
    let status = st.with_db(|db| db.setup_status(app)).ok().flatten();
    Some(AppSetup {
        can_run: !spec.steps.is_empty(),
        checklist: super::setup::checklist(&spec, port),
        state: status.as_ref().map(|s| s.state.clone()),
        message: status.map(|s| s.message),
    })
}

async fn run_setup(AxState(st): AxState<State>, p: Principal, Path(id): Path<String>) -> ApiResult<JobRef> {
    can_write(&p)?;
    if !store::setup_of(&st, &id)
        .await
        .is_some_and(|(s, _)| !s.steps.is_empty())
    {
        return Err(Error::Usage(format!("{id} has no setup steps Hearth can run")).into());
    }
    let st2 = st.clone();
    let app = id.clone();
    let job = st
        .jobs
        .start(&st, "setup", &id, &p.actor(), move |job| async move {
            store::rerun_setup(&st2, &job, &app).await
        });
    ok(JobRef { job })
}

#[derive(Serialize)]
struct Suggestion {
    id: String,
    name: String,
}

async fn app_store(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<AppStoreView> {
    p.require(scopes::READ)?;
    let (apps, _) = super::apps::list(&st).await;
    let app = apps
        .into_iter()
        .find(|a| a.summary.id == id)
        .ok_or_else(|| Error::NotFound {
            what: "app",
            name: id.clone(),
        })?;
    let from_compose = app.store_app_id.clone().filter(|s| s.contains('.'));
    let entry = store::linked_entry(&st, &id, from_compose.as_deref());
    let how = entry.as_ref().map(|_| {
        if from_compose.is_some() {
            "installed"
        } else {
            "linked"
        }
        .to_string()
    });
    let bundle = entry.as_ref().and_then(|e| st.store.bundle(e)).map(|(_, b)| b);
    let suggestion = if entry.is_none() {
        let images: Vec<String> = app.summary.images.iter().map(|i| i.reference.clone()).collect();
        let found = if images.is_empty() {
            store::suggest_entry_by_name(&st, &id, &app.summary.title)
        } else {
            store::suggest_entry(&st, &images)
        };
        found.and_then(|sid| {
            st.store.bundle(&sid).map(|(_, b)| Suggestion {
                id: sid,
                name: b.entry.name,
            })
        })
    } else {
        None
    };
    let credentials = if from_compose.is_some() {
        shown_fields(&st, &id)
            .await
            .into_iter()
            .map(|(label, _)| label)
            .collect()
    } else {
        Vec::new()
    };
    ok(AppStoreView {
        entry,
        how,
        kind: bundle.as_ref().map(|b| match b.entry.kind {
            hearth_store::model::EntryKind::Compose => "compose".to_string(),
            hearth_store::model::EntryKind::Native => "native".to_string(),
            hearth_store::model::EntryKind::Package => "package".to_string(),
        }),
        name: bundle.as_ref().map(|b| b.entry.name.clone()),
        notice: bundle.as_ref().and_then(|b| b.entry.notice.clone()),
        after_install: bundle.map(|b| b.entry.after_install).unwrap_or_default(),
        suggestion,
        credentials,
        setup: if from_compose.is_some() {
            app_setup(&st, &id).await
        } else {
            None
        },
    })
}

/// `x-hearth.store.show`: (label, env variable) pairs.
async fn shown_fields(st: &State, app: &str) -> Vec<(String, String)> {
    let Ok(v) = st
        .helper
        .call(&hearth_core::proto::Request::ReadAppFiles {
            app: app.to_string(),
            include_env: false,
        })
        .await
    else {
        return Vec::new();
    };
    let text = v.get("compose").and_then(Value::as_str).unwrap_or_default();
    let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).unwrap_or_default();
    let mut fields: Vec<(String, String)> = doc
        .get("x-hearth")
        .and_then(|x| x.get("store"))
        .and_then(|s| s.get("show"))
        .and_then(|s| s.as_sequence())
        .map(|seq| {
            seq.iter()
                .filter_map(|m| {
                    Some((
                        m.get("label")?.as_str()?.to_string(),
                        m.get("env")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    // An app that was already set up keeps its own account, so the one saved at install is wrong.
    if st
        .with_db(|db| db.setup_status(app))
        .ok()
        .flatten()
        .is_some_and(|s| s.state == "existing")
        && let Some((spec, _)) = store::setup_of(st, app).await
        && let Some(a) = spec.account
    {
        fields.retain(|(_, var)| var != a.user_var() && var != a.password_var());
    }
    fields
}

#[derive(Deserialize)]
struct LinkBody {
    /// A store entry id, or null to unlink.
    entry: Option<String>,
}

async fn app_link(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<LinkBody>,
) -> ApiResult<Value> {
    can_write(&p)?;
    let (apps, _) = super::apps::list(&st).await;
    let app = apps
        .iter()
        .find(|a| a.summary.id == id)
        .ok_or_else(|| Error::NotFound {
            what: "app",
            name: id.clone(),
        })?;
    if app.store_app_id.as_deref().is_some_and(|s| s.contains('.')) {
        return Err(
            Error::Usage("this app was installed from the store; its link can't change".into()).into(),
        );
    }
    if let Some(e) = &b.entry
        && st.store.bundle(e).is_none()
    {
        return Err(Error::Usage(format!("the store has no app '{e}'")).into());
    }
    st.with_db(|db| db.set_store_link(&id, b.entry.as_deref()))
        .map_err(|e| Error::Other(e.to_string()))?;
    tracing::info!(app = %id, entry = ?b.entry, by = %p.actor(), "store link changed");
    ok(json!({ "app": id, "entry": b.entry }))
}

/// Adds the store entry's plain-language labels to an app's Easy Config fields.
pub async fn label_fields(st: &State, app: &str, fields: &mut Value) {
    let (apps, _) = super::apps::list(st).await;
    let Some(a) = apps.iter().find(|a| a.summary.id == app) else {
        return;
    };
    let Some((_, bundle)) =
        store::linked_entry(st, app, a.store_app_id.as_deref()).and_then(|e| st.store.bundle(&e))
    else {
        return;
    };
    for f in fields.as_array_mut().into_iter().flatten() {
        let Some(spec) = f
            .get("location")
            .and_then(Value::as_str)
            .and_then(|l| l.strip_prefix("env:"))
            .and_then(|name| bundle.entry.fields.get(name))
        else {
            continue;
        };
        f["label"] = json!(spec.label);
        if let Some(h) = &spec.help {
            f["help"] = json!(h);
        }
    }
}

#[derive(Serialize)]
struct AppAddons {
    /// The app this one is an add-on of.
    parent: Option<String>,
    /// Installed add-ons of this app.
    installed: Vec<String>,
    /// Everything this app's store entry offers.
    addons: Vec<store::AddonView>,
}

async fn app_addons(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<AppAddons> {
    p.require(scopes::READ)?;
    let links = st
        .with_db(|db| db.addons())
        .map_err(|e| Error::Other(e.to_string()))?;
    ok(AppAddons {
        parent: links.iter().find(|(a, _)| a == &id).map(|(_, p)| p.clone()),
        installed: links
            .iter()
            .filter(|(_, p)| p == &id)
            .map(|(a, _)| a.clone())
            .collect(),
        addons: store::addons_of(&st, &id).await,
    })
}

#[derive(Deserialize)]
struct AddonLinkBody {
    /// An already installed app that is one of this app's add-ons.
    app: String,
}

/// Link an app that's already running as an add-on (instead of installing a second copy).
async fn link_addon(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<AddonLinkBody>,
) -> ApiResult<Value> {
    can_write(&p)?;
    let offered = store::addons_of(&st, &id).await;
    let Some(addon) = offered
        .iter()
        .find(|a| a.existing.as_deref() == Some(b.app.as_str()))
    else {
        return Err(Error::Usage(format!("'{}' isn't an add-on {id} can use", b.app)).into());
    };
    store::link_as_addon(&st, &b.app, &addon.entry, &id).map_err(Error::Other)?;
    tracing::info!(app = %b.app, parent = %id, by = %p.actor(), "add-on linked");
    ok(json!({ "app": b.app, "parent": id }))
}

#[derive(Serialize)]
struct Credential {
    label: String,
    value: String,
}

async fn credentials(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Vec<Credential>> {
    can_write(&p)?;
    let fields = shown_fields(&st, &id).await;
    if fields.is_empty() {
        return ok(Vec::new());
    }
    let (_, env_text) = super::engine::read_files(&st, &id).await.map_err(Error::Other)?;
    let env = crate::compose_norm::parse_env(&env_text);
    tracing::info!(app = %id, by = %p.actor(), "sign-in details shown");
    ok(fields
        .into_iter()
        .filter_map(|(label, var)| {
            env.get(&var).map(|v| Credential {
                label,
                value: v.clone(),
            })
        })
        .collect())
}
