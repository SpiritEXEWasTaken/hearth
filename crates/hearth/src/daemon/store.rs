//! The app store (M6a): the signed catalog, host checks, and installing apps from it.
//!
//! - The catalog comes from GitHub Pages (`HEARTH_STORE_URL` overrides it for tests). Its
//!   `index.json` must carry a minisign signature from one of the trusted keys; bundles, icons
//!   and screenshots are checked against the hashes in it. An older catalog than the one already
//!   here is refused, so an old (signed) catalog can't be replayed.
//! - Everything is cached in `<state>/store/`, so the store page works offline and the UI never
//!   loads anything from other sites.
//! - Installing resolves the install options into variants and `.env` values, runs the host
//!   checks, creates the data folders, and hands the result to the normal install engine (health
//!   gate, automatic undo). Generated passwords stay in the app's `.env`; admins can see the
//!   ones the entry marks with `show_as` on the app's page.

use super::State;
use super::db::SetupStatus;
use super::engine::{self, InstallRequest};
use super::jobs::{JobError, JobHandle};
use hearth_core::model::{AppDefinition, AppKind};
use hearth_core::proto::{self, DataDirRequest, NativeStep, PackageStepDef, Request, UnitAction};
use hearth_store::catalog::{self, Bundle, ImageInfo, Index, IndexApp};
use hearth_store::lint::{find_vars, images_of};
use hearth_store::model::{
    Entry, EntryKind, HttpsNeed, IntegrityMethod, OptionKind, PackageSpec, PackageStep, Step,
};
use hearth_store::resolve::{self, Hardware};
use hearth_store::setup::{Library, Setup};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const MAX_DOWNLOAD: usize = 8 * 1024 * 1024;
/// Refresh the catalog this often in the background.
pub const REFRESH_EVERY: Duration = Duration::from_secs(12 * 3600);

pub struct Store {
    url: String,
    keys: Vec<String>,
    dir: PathBuf,
    http: reqwest::Client,
    inner: Mutex<Inner>,
    refresh_lock: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Inner {
    index: Option<Index>,
    bundles: HashMap<String, Bundle>,
    refreshed_at: Option<i64>,
    error: Option<String>,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

impl Store {
    pub fn new(state_dir: &Path) -> Store {
        let mut url =
            std::env::var("HEARTH_STORE_URL").unwrap_or_else(|_| hearth_store::DEFAULT_URL.to_string());
        if !url.ends_with('/') {
            url.push('/');
        }
        let mut keys: Vec<String> = hearth_store::TRUSTED_KEYS
            .iter()
            .filter(|k| !k.contains("PLACEHOLDER"))
            .map(|k| k.to_string())
            .collect();
        if let Ok(k) = std::env::var("HEARTH_STORE_PUBKEY") {
            keys.push(k);
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("hearth/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default();
        let s = Store {
            url,
            keys,
            dir: state_dir.join("store"),
            http,
            inner: Mutex::new(Inner::default()),
            refresh_lock: tokio::sync::Mutex::new(()),
        };
        s.load_cached();
        s
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn key_refs(&self) -> Vec<&str> {
        self.keys.iter().map(String::as_str).collect()
    }

    /// Loads the catalog saved by the last refresh (checked again: the files could have been
    /// changed on disk).
    fn load_cached(&self) {
        let (Ok(idx), Ok(sig)) = (
            std::fs::read(self.dir.join("index.json")),
            std::fs::read_to_string(self.dir.join("index.json.minisig")),
        ) else {
            return;
        };
        let index = match catalog::verify_index(&idx, &sig, &self.key_refs()) {
            Ok(i) => i,
            Err(e) => {
                tracing::warn!("saved store catalog ignored: {e}");
                return;
            }
        };
        let mut bundles = HashMap::new();
        for a in &index.apps {
            if let Ok(bytes) = std::fs::read(self.dir.join(&a.bundle))
                && let Ok(b) = catalog::verify_bundle(&bytes, a)
            {
                bundles.insert(a.id.clone(), b);
            }
        }
        let mut inner = self.lock();
        inner.index = Some(index);
        inner.bundles = bundles;
    }

    async fn get(&self, rel: &str) -> Result<Vec<u8>, String> {
        let url = format!("{}{rel}", self.url);
        let mut resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("can't reach the store ({url}): {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("the store answered HTTP {} for {rel}", resp.status()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("{rel}: {e}"))? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_DOWNLOAD {
                return Err(format!("{rel} is too big"));
            }
        }
        Ok(bytes)
    }

    /// Downloads the catalog if it changed. Returns (apps, bundles downloaded).
    pub async fn refresh(&self) -> Result<(usize, usize), String> {
        let _guard = self.refresh_lock.lock().await;
        let result = self.refresh_inner().await;
        let mut inner = self.lock();
        inner.refreshed_at = Some(now());
        inner.error = result.as_ref().err().cloned();
        result
    }

    async fn refresh_inner(&self) -> Result<(usize, usize), String> {
        if self.keys.is_empty() {
            return Err("this Hearth build has no store key, so it can't check the catalog".into());
        }
        let idx_bytes = self.get("index.json").await?;
        let sig = String::from_utf8(self.get("index.json.minisig").await?)
            .map_err(|_| "the catalog signature isn't text".to_string())?;
        let index = catalog::verify_index(&idx_bytes, &sig, &self.key_refs())?;
        let (old_generated, old_bundles) = {
            let inner = self.lock();
            (inner.index.as_ref().map(|i| i.generated), inner.bundles.clone())
        };
        if let Some(old) = old_generated
            && index.generated < old
        {
            return Err(
                "the store sent an older catalog than the one Hearth already has; keeping the newer one"
                    .into(),
            );
        }
        let mut bundles = HashMap::new();
        let mut fetched = 0;
        for a in &index.apps {
            let cached_ok = old_bundles.contains_key(&a.id)
                && std::fs::read(self.dir.join(&a.bundle))
                    .map(|b| catalog::sha256_hex(&b) == a.sha256)
                    .unwrap_or(false);
            if cached_ok {
                if let Some(b) = old_bundles.get(&a.id) {
                    bundles.insert(a.id.clone(), b.clone());
                }
            } else {
                let bytes = self.get(&a.bundle).await?;
                let b = catalog::verify_bundle(&bytes, a)?;
                write_atomic(&self.dir.join(&a.bundle), &bytes).map_err(|e| e.to_string())?;
                bundles.insert(a.id.clone(), b);
                fetched += 1;
            }
            let icon_ok = std::fs::read(self.dir.join(&a.icon))
                .map(|b| catalog::sha256_hex(&b) == a.icon_sha256)
                .unwrap_or(false);
            if !icon_ok {
                let bytes = self.get(&a.icon).await?;
                if catalog::sha256_hex(&bytes) != a.icon_sha256 {
                    return Err(format!("{}: the icon doesn't match the signed catalog", a.id));
                }
                write_atomic(&self.dir.join(&a.icon), &bytes).map_err(|e| e.to_string())?;
            }
        }
        write_atomic(&self.dir.join("index.json"), &idx_bytes).map_err(|e| e.to_string())?;
        write_atomic(&self.dir.join("index.json.minisig"), sig.as_bytes()).map_err(|e| e.to_string())?;
        let n = index.apps.len();
        let mut inner = self.lock();
        inner.index = Some(index);
        inner.bundles = bundles;
        Ok((n, fetched))
    }

    pub fn index(&self) -> Option<Index> {
        self.lock().index.clone()
    }

    pub fn bundle(&self, id: &str) -> Option<(IndexApp, Bundle)> {
        let inner = self.lock();
        let app = inner.index.as_ref()?.apps.iter().find(|a| a.id == id)?.clone();
        let b = inner.bundles.get(id)?.clone();
        Some((app, b))
    }

    pub fn bundles(&self) -> Vec<Bundle> {
        self.lock().bundles.values().cloned().collect()
    }

    pub fn status(&self) -> (Option<i64>, Option<String>) {
        let inner = self.lock();
        (inner.refreshed_at, inner.error.clone())
    }

    pub fn icon_url(&self, app: &IndexApp) -> String {
        format!("{}{}", self.url, app.icon)
    }

    /// The icon from the cache (already checked).
    pub fn icon(&self, id: &str) -> Option<(String, Vec<u8>)> {
        let (a, _) = self.bundle(id)?;
        let bytes = std::fs::read(self.dir.join(&a.icon)).ok()?;
        (catalog::sha256_hex(&bytes) == a.icon_sha256).then(|| (content_type(&a.icon), bytes))
    }

    /// A screenshot, fetched on first use and checked against the bundle's hash.
    pub async fn file(&self, id: &str, path: &str) -> Result<(String, Vec<u8>), String> {
        let (_, b) = self.bundle(id).ok_or_else(|| format!("no store app {id}"))?;
        let hash = b
            .files
            .get(path)
            .ok_or_else(|| format!("{id} has no file {path}"))?;
        let rel = format!("files/{id}/{path}");
        let local = self.dir.join(&rel);
        if let Ok(bytes) = std::fs::read(&local)
            && &catalog::sha256_hex(&bytes) == hash
        {
            return Ok((content_type(path), bytes));
        }
        let bytes = self.get(&rel).await?;
        if &catalog::sha256_hex(&bytes) != hash {
            return Err(format!("{rel} doesn't match the signed catalog"));
        }
        let _ = write_atomic(&local, &bytes);
        Ok((content_type(path), bytes))
    }
}

fn content_type(path: &str) -> String {
    match path.rsplit('.').next().unwrap_or("") {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Refreshes the catalog shortly after start and then twice a day.
pub fn spawn_refresher(st: State) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            match st.store.refresh().await {
                Ok((n, f)) => tracing::info!(apps = n, downloaded = f, "store catalog refreshed"),
                Err(e) => tracing::warn!("store catalog refresh failed: {e}"),
            }
            tokio::time::sleep(REFRESH_EVERY).await;
        }
    });
}

// ----- host facts -----

#[derive(Debug, Clone, Default, Serialize)]
pub struct HostFacts {
    pub arch: String,
    pub mem_total_mb: u64,
    pub mem_available_mb: u64,
    pub disk_free_mb: Option<u64>,
    pub hardware: Hardware,
    /// Graphics found, in words ("Intel graphics (/dev/dri)").
    pub gpus: Vec<String>,
    #[serde(skip)]
    pub paths: HashMap<String, String>,
}

fn read_trim(p: &str) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// What this server has. `paths` are folders to check (the daemon can't see /home itself).
pub async fn host_facts(st: &State, paths: Vec<String>) -> HostFacts {
    let mem = super::stats::parse_meminfo(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default());
    let mut hw = Hardware::default();
    let render = std::fs::read_dir("/dev/dri")
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("renderD"))
        .min();
    let mut gpus = Vec::new();
    if let Some(node) = render {
        hw.dri = true;
        let vendor = read_trim(&format!("/sys/class/drm/{node}/device/vendor"));
        let v = match vendor.as_deref() {
            Some("0x8086") => "intel",
            Some("0x1002") => "amd",
            Some("0x10de") => "nvidia",
            _ => "other",
        };
        hw.dri_vendor = Some(v.to_string());
        gpus.push(match v {
            "intel" => "Intel graphics (/dev/dri)".to_string(),
            "amd" => "AMD graphics (/dev/dri)".to_string(),
            "nvidia" => "Nvidia graphics (/dev/dri)".to_string(),
            _ => "A graphics chip (/dev/dri)".to_string(),
        });
    }
    hw.kfd = Path::new("/dev/kfd").exists();
    hw.nvidia = Path::new("/dev/nvidiactl").exists();
    let facts = st
        .helper
        .call(&Request::HostFacts { paths })
        .await
        .unwrap_or(Value::Null);
    hw.nvidia_runtime = facts
        .get("nvidia_runtime")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if hw.nvidia {
        gpus.push(if hw.nvidia_runtime {
            "Nvidia card, ready for containers".to_string()
        } else {
            "Nvidia card, but Docker's Nvidia runtime (nvidia-container-toolkit) isn't installed".to_string()
        });
    }
    let path_kinds = facts
        .get("paths")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("missing").to_string()))
                .collect()
        })
        .unwrap_or_default();
    HostFacts {
        arch: hearth_registry::Platform::host().architecture,
        mem_total_mb: mem.total_bytes / (1024 * 1024),
        mem_available_mb: mem.available_bytes / (1024 * 1024),
        disk_free_mb: facts.get("docker_free_mb").and_then(Value::as_u64),
        hardware: hw,
        gpus,
        paths: path_kinds,
    }
}

// ----- planning -----

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Answers {
    /// App name on this server (default: the entry's `app_name`).
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    /// Host ports by their variable (`WEB_PORT`).
    #[serde(default)]
    pub ports: BTreeMap<String, u16>,
    /// Turn on HTTPS for the app after installing (default: when the app needs it).
    #[serde(default)]
    pub https: Option<bool>,
    /// Add-ons to set up with the app, by store id (default: the ones the entry ticks).
    #[serde(default)]
    pub addons: Option<Vec<String>>,
    /// Install as an add-on of this installed app.
    #[serde(default)]
    pub parent: Option<String>,
    /// Answers to the entry's guided setup.
    #[serde(default)]
    pub setup: SetupAnswers,
    /// Native: the Linux user the program is installed for (default: the first real user).
    #[serde(default)]
    pub user: Option<String>,
    /// Native: also keep the entry's optional program running as the user's service.
    #[serde(default)]
    pub service: Option<bool>,
}

#[derive(Clone, Default, Deserialize)]
pub struct SetupAnswers {
    #[serde(default)]
    pub username: Option<String>,
    /// Empty or missing: Hearth makes one up.
    #[serde(default)]
    pub password: Option<String>,
    /// Libraries to create (default: the recognised subfolders). Empty: none.
    #[serde(default)]
    pub libraries: Option<Vec<Library>>,
    /// Models to download. Nothing is chosen for you: at least one is needed.
    #[serde(default)]
    pub models: Option<Vec<String>>,
}

/// Keeps the password out of logs.
impl std::fmt::Debug for SetupAnswers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupAnswers")
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "…"))
            .field("libraries", &self.libraries)
            .field("models", &self.models)
            .finish()
    }
}

/// The guided setup as the install form shows it.
#[derive(Debug, Clone, Serialize)]
pub struct SetupView {
    pub account: Option<AccountView>,
    /// Library types to pick from (empty: the entry has no libraries).
    pub library_types: Vec<String>,
    /// Subfolders of the chosen media folder.
    pub folders: Vec<String>,
    /// The libraries that will be created.
    pub libraries: Vec<Library>,
    /// Models to pick from, with what each is good at and whether it fits this server.
    pub models: Vec<ModelView>,
    /// The models that will be downloaded, and their total size.
    pub selected_models: Vec<String>,
    pub models_mb: u64,
    /// What Hearth will do after the app starts.
    pub steps: Vec<String>,
    pub checklist: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelView {
    pub id: String,
    pub title: String,
    pub good_at: Vec<String>,
    pub download_mb: u64,
    pub ram_mb: u64,
    pub note: Option<String>,
    pub recommended: bool,
    /// `fits`, `tight` or `too_big` (see `hearth_store::setup::fit_ram`).
    pub fit: &'static str,
    pub selected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountView {
    pub username: String,
    pub min_password: usize,
}

/// One add-on as offered for an entry or an installed app.
#[derive(Debug, Clone, Serialize)]
pub struct AddonView {
    pub entry: String,
    pub name: String,
    pub summary: String,
    pub reason: String,
    pub selected: bool,
    /// An installed app that already is this add-on and isn't another app's: link it instead.
    pub existing: Option<String>,
    /// An app that has this built in (e.g. a bridge with its own broker). It isn't linked, since
    /// removing the add-on would remove that whole app.
    pub provided_by: Option<String>,
    /// Installed as this app's add-on.
    pub app: Option<String>,
    /// Why it can't be installed here (host checks of a selected add-on).
    pub problems: Vec<String>,
}

/// The optional user service of a native entry, as the install form shows it.
#[derive(Debug, Clone, Serialize)]
pub struct ServiceView {
    pub title: String,
    pub description: String,
    pub default: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    /// `ok`, `info`, `warn` or `error` (errors block the install).
    pub level: &'static str,
    /// `cpu`, `ram`, `disk`, `ports`, `gpu`, `https`, `folders`, `name`, `options`.
    pub topic: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedPort {
    pub env: Option<String>,
    pub label: String,
    pub port: u16,
    pub protocol: String,
    pub default: u16,
    pub movable: bool,
}

/// How each install option looks on this server (for the install form).
#[derive(Debug, Clone, Serialize)]
pub struct OptionView {
    pub id: String,
    pub value: String,
    /// Choice ids that can't be picked here, with the reason.
    pub unavailable: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallPlan {
    pub entry: String,
    /// `compose` (a Docker app) or `native` (a program in a person's home folder).
    pub kind: String,
    pub name: String,
    /// Native: the Linux user the program is installed for.
    pub user: Option<String>,
    /// Native: the real users the install form can pick from.
    pub users: Vec<String>,
    /// Native: what each step does, in plain words (shown before installing).
    pub steps: Vec<String>,
    /// Native: how the download is checked, in plain words.
    pub integrity: Option<String>,
    /// Native: the files and folders uninstall removes.
    pub remove: Vec<String>,
    /// Native: the optional service the install form offers.
    pub service: Option<ServiceView>,
    /// Shown before installing and on the app's page (the entry's `notice`).
    pub notice: Option<String>,
    pub answers: BTreeMap<String, String>,
    pub options: Vec<OptionView>,
    pub variants: Vec<String>,
    pub ports: Vec<PlannedPort>,
    pub checks: Vec<Check>,
    pub ok: bool,
    pub download_mb: u64,
    pub disk_needed_mb: u64,
    pub https: bool,
    pub data_dir: String,
    /// The compose file that will be written (secrets stay in `.env`).
    pub compose: String,
    pub addons: Vec<AddonView>,
    pub setup: Option<SetupView>,
    /// The port of the app's web page.
    #[serde(skip)]
    pub web_port: Option<u16>,
    #[serde(skip)]
    pub env: BTreeMap<String, String>,
    #[serde(skip)]
    pub generate: BTreeMap<String, String>,
}

fn check(level: &'static str, topic: &'static str, message: impl Into<String>) -> Check {
    Check {
        level,
        topic,
        message: message.into(),
    }
}

pub fn size_text(mb: u64) -> String {
    hearth_store::site::size_text(mb)
}

/// Group IDs of `render` and `video` from /etc/group (for GPU access in containers).
fn group_gid(name: &str) -> Option<u32> {
    let text = std::fs::read_to_string("/etc/group").ok()?;
    text.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next()? == name).then_some(())?;
        f.nth(1)?.parse().ok()
    })
}

/// Who already uses a port: an app's name if Hearth knows it.
async fn port_owners(st: &State) -> HashMap<(String, u16), String> {
    let mut owners = HashMap::new();
    let (apps, _) = super::apps::list(st).await;
    for a in apps {
        if let Some(url) = &a.summary.web_url
            && let Ok(p) = super::app_https::http_port(url)
        {
            owners.insert(("tcp".to_string(), p), a.summary.title.clone());
        }
    }
    for h in st.with_db(|db| db.list_app_https()).unwrap_or_default() {
        owners.insert(("tcp".to_string(), h.port), format!("HTTPS for {}", h.app));
    }
    owners
}

/// Plans an install, including the host checks of the chosen add-ons.
pub async fn plan(st: &State, id: &str, a: &Answers) -> Result<InstallPlan, String> {
    // A program entry (native or package) has no Docker parts; its own planner says what happens.
    match entry_kind(st, id) {
        Some(EntryKind::Native) => return plan_native(st, id, a).await,
        Some(EntryKind::Package) => return plan_package(st, id, a).await,
        _ => {}
    }
    let mut p = plan_one(st, id, a).await?;
    let (_, bundle) = st
        .store
        .bundle(id)
        .ok_or_else(|| "the store entry vanished".to_string())?;
    let specs = &bundle.entry.addons;
    for bad in a.addons.iter().flatten() {
        if !specs.iter().any(|s| &s.entry == bad) {
            p.checks.push(check(
                "error",
                "addons",
                format!("{} has no add-on '{bad}'", bundle.entry.name),
            ));
        }
    }
    if let Some(parent) = &a.parent
        && !addons_of(st, parent).await.iter().any(|x| x.entry == id)
    {
        p.checks.push(check(
            "error",
            "addons",
            format!("'{parent}' doesn't offer {} as an add-on", bundle.entry.name),
        ));
    }
    let apps = installed_apps(st).await;
    for s in specs {
        let Some((_, b)) = st.store.bundle(&s.entry) else {
            continue;
        };
        let existing = find_existing(st, &apps, &b);
        let provided_by = if existing.is_none() {
            find_bundled(&apps, &b, None)
        } else {
            None
        };
        // A ticked-by-default add-on stays off when another app already has it built in.
        let selected = a
            .addons
            .as_ref()
            .map_or(s.default && provided_by.is_none(), |l| l.contains(&s.entry));
        let mut problems = Vec::new();
        if selected && existing.is_none() {
            let sub = plan_one(st, &s.entry, &Answers::default()).await?;
            problems = sub
                .checks
                .iter()
                .filter(|c| c.level == "error")
                .map(|c| c.message.clone())
                .collect();
            for m in &problems {
                p.checks
                    .push(check("error", "addons", format!("{}: {m}", b.entry.name)));
            }
            p.download_mb += sub.download_mb;
        }
        p.addons.push(AddonView {
            entry: s.entry.clone(),
            name: b.entry.name.clone(),
            summary: b.entry.summary.clone(),
            reason: s.reason.clone(),
            selected,
            existing,
            provided_by,
            app: None,
            problems,
        });
    }
    p.ok = p.checks.iter().all(|c| c.level != "error");
    Ok(p)
}

async fn installed_apps(st: &State) -> Vec<hearth_core::model::AppDetail> {
    super::apps::list(st).await.0
}

/// An installed app that already is this entry and isn't anyone's add-on yet: linked to the
/// entry, or a single-container app running its main image (a broker bundled inside another
/// app doesn't count).
fn find_existing(st: &State, apps: &[hearth_core::model::AppDetail], b: &Bundle) -> Option<String> {
    let taken: HashSet<String> = st
        .with_db(|db| db.addons())
        .unwrap_or_default()
        .into_iter()
        .map(|(a, _)| a)
        .collect();
    let known = known_images(b);
    apps.iter()
        .filter(|a| !taken.contains(&a.summary.id))
        .find(
            |a| match linked_entry(st, &a.summary.id, a.store_app_id.as_deref()) {
                Some(e) => e == b.entry.id,
                None => match a.summary.images.as_slice() {
                    [one] => known.contains(&hearth_store::lint::parse_image(&one.reference).name),
                    _ => false,
                },
            },
        )
        .map(|a| a.summary.id.clone())
}

/// An app made of several containers, one of which runs the entry's image.
fn find_bundled(apps: &[hearth_core::model::AppDetail], b: &Bundle, skip: Option<&str>) -> Option<String> {
    let known = known_images(b);
    apps.iter()
        .filter(|a| Some(a.summary.id.as_str()) != skip)
        .find(|a| {
            let images: Vec<&str> = a.summary.images.iter().map(|i| i.reference.as_str()).collect();
            has_bundled(&known, &images)
        })
        .map(|a| a.summary.id.clone())
}

fn has_bundled(known: &[String], images: &[&str]) -> bool {
    images.len() > 1
        && images
            .iter()
            .any(|i| known.contains(&hearth_store::lint::parse_image(i).name))
}

/// The entry's main image and its `also_images`, as image names without tags.
fn known_images(b: &Bundle) -> Vec<String> {
    hearth_store::lint::main_image(&source_of(b))
        .into_iter()
        .chain(
            b.entry
                .also_images
                .iter()
                .map(|i| hearth_store::lint::parse_image(i).name),
        )
        .collect()
}

fn source_of(b: &Bundle) -> hearth_store::catalog::Source {
    hearth_store::catalog::Source {
        dir: PathBuf::new(),
        entry: b.entry.clone(),
        compose: b.compose.clone(),
        variants: b.variants.clone(),
    }
}

/// What an installed app's store entry offers, and what's already there.
pub async fn addons_of(st: &State, parent: &str) -> Vec<AddonView> {
    let apps = installed_apps(st).await;
    let Some((_, bundle)) = apps
        .iter()
        .find(|a| a.summary.id == parent)
        .and_then(|a| linked_entry(st, parent, a.store_app_id.as_deref()))
        .and_then(|e| st.store.bundle(&e))
    else {
        return Vec::new();
    };
    let links = st.with_db(|db| db.addons()).unwrap_or_default();
    let mut out = Vec::new();
    for s in &bundle.entry.addons {
        let Some((_, b)) = st.store.bundle(&s.entry) else {
            continue;
        };
        let app = apps
            .iter()
            .filter(|a| links.iter().any(|(c, p)| p == parent && c == &a.summary.id))
            .find(|a| {
                linked_entry(st, &a.summary.id, a.store_app_id.as_deref()).as_deref()
                    == Some(s.entry.as_str())
            })
            .map(|a| a.summary.id.clone());
        let existing = if app.is_none() {
            find_existing(st, &apps, &b).filter(|e| e != parent)
        } else {
            None
        };
        let provided_by = if app.is_none() && existing.is_none() {
            find_bundled(&apps, &b, Some(parent))
        } else {
            None
        };
        out.push(AddonView {
            entry: s.entry.clone(),
            name: b.entry.name.clone(),
            summary: b.entry.summary.clone(),
            reason: s.reason.clone(),
            selected: false,
            existing,
            provided_by,
            app,
            problems: Vec::new(),
        });
    }
    out
}

/// Records `app` as an add-on of `parent`. An app that wasn't installed from the store is also
/// linked to the entry, so it shows its notes and is recognised as that add-on.
pub fn link_as_addon(st: &State, app: &str, entry: &str, parent: &str) -> Result<(), String> {
    st.with_db(|db| {
        db.set_addon(app, parent)?;
        db.set_store_link(app, Some(entry))
    })
    .map_err(|e| e.to_string())
}

/// Plans one app: answers → options, variants, ports, checks, final compose.
async fn plan_one(st: &State, id: &str, a: &Answers) -> Result<InstallPlan, String> {
    let (app, bundle) = st
        .store
        .bundle(id)
        .ok_or_else(|| format!("the store has no app '{id}' (refresh the store?)"))?;
    let e = &bundle.entry;
    let mut checks = Vec::new();

    // Name.
    let name = a.name.clone().unwrap_or_else(|| e.app_name.clone());
    let existing = engine::hearth_apps(st).await.unwrap_or_default();
    let (all, _) = super::apps::list(st).await;
    let taken = |n: &str| existing.iter().any(|x| x == n) || all.iter().any(|x| x.summary.id == n);
    let name = if a.name.is_none() && taken(&name) {
        (2..100)
            .map(|i| format!("{name}-{i}"))
            .find(|n| !taken(n))
            .unwrap_or(name)
    } else {
        name
    };
    if !proto::is_valid_hearth_app_name(&name) {
        checks.push(check(
            "error",
            "name",
            format!("'{name}' can't be an app name: use lowercase letters, digits and '-'"),
        ));
    } else if taken(&name) {
        checks.push(check(
            "error",
            "name",
            format!("an app named '{name}' already exists; pick another name"),
        ));
    }
    let same_entry: Vec<String> = all
        .iter()
        .filter(|x| linked_entry(st, &x.summary.id, x.store_app_id.as_deref()).as_deref() == Some(id))
        .map(|x| x.summary.title.clone())
        .collect();
    if !same_entry.is_empty() {
        checks.push(check(
            "info",
            "name",
            format!(
                "{} is already installed ({}); this adds another copy",
                e.name,
                same_entry.join(", ")
            ),
        ));
    }

    // Host facts (folders from folder options outside the app's own data).
    let data_dir = format!("/var/lib/hearth/data/{name}");
    let mut folder_paths = Vec::new();
    for o in &e.options {
        if o.kind == OptionKind::Folder {
            let v = a.options.get(&o.id).cloned().unwrap_or_else(|| o.default.clone());
            if !v.starts_with("${APP_DATA}") {
                folder_paths.push(v);
            }
        }
    }
    let facts = host_facts(st, folder_paths).await;
    let hw = &facts.hardware;

    // Options.
    let r = resolve::resolve(e, &a.options, hw);
    for err in &r.errors {
        checks.push(check("error", "options", err.clone()));
    }
    let mut options = Vec::new();
    for o in &e.options {
        let mut unavailable = BTreeMap::new();
        for c in &o.choices {
            if let Some(need) = &c.needs
                && !hw.has(need)
            {
                unavailable.insert(c.id.clone(), format!("needs {}", resolve::need_words(need)));
            }
        }
        options.push(OptionView {
            id: o.id.clone(),
            value: r.answers.get(&o.id).cloned().unwrap_or_default(),
            unavailable,
        });
    }
    for o in &e.options {
        if o.kind == OptionKind::Folder {
            let v = r.answers.get(&o.id).cloned().unwrap_or_default();
            if !v.starts_with("${APP_DATA}") {
                match facts.paths.get(&v).map(String::as_str) {
                    Some("dir") => checks.push(check("ok", "folders", format!("{}: {v}", o.label))),
                    Some("file") => {
                        checks.push(check("error", "folders", format!("{v} is a file, not a folder")))
                    }
                    _ => checks.push(check(
                        "error",
                        "folders",
                        format!("{v} doesn't exist on this server; create it first or pick another folder"),
                    )),
                }
            }
        }
    }

    // Compose for these options.
    let compose_text = match resolve::render_compose(&bundle.compose, &bundle.variants, &r.variants) {
        Ok(t) => t,
        Err(err) => return Err(format!("the store entry is broken: {err}")),
    };
    let doc: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&compose_text).map_err(|e| format!("the store entry is broken: {e}"))?;

    // CPU type, per image.
    let arch = facts.arch.clone();
    if !e.requirements.architectures.contains(&arch) {
        checks.push(check(
            "error",
            "cpu",
            format!(
                "{} doesn't run on this server's CPU ({arch}); it supports {}",
                e.name,
                e.requirements.architectures.join(", ")
            ),
        ));
    }
    let mut download_mb = 0;
    let infos: HashMap<&str, &ImageInfo> = bundle.images.iter().map(|i| (i.image.as_str(), i)).collect();
    for (svc, img) in images_of(&doc) {
        if let Some(info) = infos.get(img.as_str()) {
            if !info.platforms.is_empty() && !info.platforms.iter().any(|p| p == &format!("linux/{arch}")) {
                checks.push(check(
                    "error",
                    "cpu",
                    format!("{svc}: {img} has no version for this CPU ({arch}); pick another option"),
                ));
            }
            download_mb += info.size_mb.get(&arch).copied().unwrap_or(0);
        }
    }
    if checks.iter().all(|c| c.topic != "cpu") {
        checks.push(check("ok", "cpu", format!("Runs on this CPU ({arch})")));
    }

    // Guided setup first: the chosen models count towards the disk check below.
    let setup = plan_setup(st, e, &a.setup, &r.answers, &facts, &mut checks).await;

    // RAM.
    let need = e.requirements.ram_mb;
    if facts.mem_total_mb < need {
        checks.push(check(
            "warn",
            "ram",
            format!(
                "Needs at least {} of RAM; this server has {} in total",
                size_text(need),
                size_text(facts.mem_total_mb)
            ),
        ));
    } else if facts.mem_available_mb < need {
        checks.push(check(
            "warn",
            "ram",
            format!(
                "Needs about {}; only {} is free right now (other apps use the rest)",
                size_text(need),
                size_text(facts.mem_available_mb)
            ),
        ));
    } else {
        checks.push(check(
            "ok",
            "ram",
            format!(
                "Needs about {}; {} is free",
                size_text(need),
                size_text(facts.mem_available_mb)
            ),
        ));
    }

    // Disk.
    let models_mb = setup.as_ref().map_or(0, |v| v.models_mb);
    let disk_needed = download_mb + e.requirements.data_mb + models_mb;
    match facts.disk_free_mb {
        Some(free) if free < disk_needed + 512 => checks.push(check(
            "error",
            "disk",
            format!(
                "Needs about {} of disk space ({} download + {} data{}); only {} is free",
                size_text(disk_needed),
                size_text(download_mb),
                size_text(e.requirements.data_mb),
                if models_mb > 0 {
                    format!(" + {} models", size_text(models_mb))
                } else {
                    String::new()
                },
                size_text(free)
            ),
        )),
        Some(free) if free < disk_needed * 2 + 2048 => checks.push(check(
            "warn",
            "disk",
            format!(
                "Needs about {}; {} is free, which is tight",
                size_text(disk_needed),
                size_text(free)
            ),
        )),
        Some(free) => checks.push(check(
            "ok",
            "disk",
            format!(
                "Needs about {}; {} is free",
                size_text(disk_needed),
                size_text(free)
            ),
        )),
        None => checks.push(check(
            "info",
            "disk",
            format!("Needs about {} (free space unknown)", size_text(disk_needed)),
        )),
    }

    // Ports.
    let in_use = engine::ports_in_use();
    let owners = port_owners(st).await;
    let https_ports: HashSet<u16> = st
        .with_db(|db| db.list_app_https())
        .unwrap_or_default()
        .iter()
        .map(|h| h.port)
        .collect();
    let busy = |proto: &str, p: u16| {
        in_use.contains(&(proto.to_string(), p)) || (proto == "tcp" && https_ports.contains(&p))
    };
    let mut planned: Vec<PlannedPort> = Vec::new();
    let mut chosen: BTreeMap<String, u16> = BTreeMap::new();
    let mut taken_now: HashSet<(String, u16)> = HashSet::new();
    // Ports sharing a variable (DNS on tcp + udp) are chosen together.
    let mut groups: Vec<(Option<String>, Vec<&hearth_store::model::PortSpec>)> = Vec::new();
    for p in &e.ports {
        match groups.iter_mut().find(|(k, _)| p.env.is_some() && k == &p.env) {
            Some((_, v)) => v.push(p),
            None => groups.push((p.env.clone(), vec![p])),
        }
    }
    for (env, specs) in groups {
        let first = specs[0];
        let protos: Vec<&str> = specs.iter().map(|s| s.protocol.as_str()).collect();
        let requested = env.as_ref().and_then(|k| a.ports.get(k)).copied();
        let start = requested.unwrap_or(first.port);
        let free = |p: u16| {
            protos
                .iter()
                .all(|pr| !busy(pr, p) && !taken_now.contains(&(pr.to_string(), p)))
        };
        let port = if free(start) {
            Some(start)
        } else if requested.is_none() && first.movable && env.is_some() {
            (start.saturating_add(1)..start.saturating_add(200)).find(|p| free(*p))
        } else {
            None
        };
        let label = first.label.clone();
        let proto_text = protos.join("+");
        match port {
            Some(p) => {
                if p != start {
                    let who = owners
                        .get(&("tcp".to_string(), start))
                        .map(|o| format!(" (by {o})"))
                        .unwrap_or_default();
                    checks.push(check(
                        "info",
                        "ports",
                        format!("{label}: port {start} is in use{who}, so {p} is used instead"),
                    ));
                } else {
                    checks.push(check(
                        "ok",
                        "ports",
                        format!("{label}: port {p}/{proto_text} is free"),
                    ));
                }
                for pr in &protos {
                    taken_now.insert((pr.to_string(), p));
                }
                if let Some(k) = &env {
                    chosen.insert(k.clone(), p);
                }
                for s in &specs {
                    planned.push(PlannedPort {
                        env: env.clone(),
                        label: s.label.clone(),
                        port: p,
                        protocol: s.protocol.as_str().to_string(),
                        default: s.port,
                        movable: s.movable,
                    });
                }
            }
            None => {
                let who = protos
                    .iter()
                    .find_map(|pr| owners.get(&(pr.to_string(), start)))
                    .map(|o| format!(" by {o}"))
                    .unwrap_or_default();
                let resolved = start == 53 && Path::new("/run/systemd/resolve/stub-resolv.conf").exists();
                let fix = if resolved && who.is_empty() {
                    "it's most likely systemd-resolved's DNS stub: set DNSStubListener=no in /etc/systemd/resolved.conf and restart systemd-resolved, then try again"
                } else if first.movable && env.is_some() {
                    "pick another port"
                } else {
                    "devices expect this exact port, so stop or remove the app that uses it first"
                };
                checks.push(check(
                    "error",
                    "ports",
                    format!(
                        "{label}: port {start}/{proto_text} is already in use on this server{who}; {fix}"
                    ),
                ));
                for s in &specs {
                    planned.push(PlannedPort {
                        env: env.clone(),
                        label: s.label.clone(),
                        port: start,
                        protocol: s.protocol.as_str().to_string(),
                        default: s.port,
                        movable: s.movable,
                    });
                }
            }
        }
    }

    // GPU.
    if e.requirements.gpu != hearth_store::model::GpuUse::None {
        if facts.gpus.is_empty() {
            checks.push(check(
                "info",
                "gpu",
                "No graphics chip found; the app uses the CPU",
            ));
        } else {
            checks.push(check("ok", "gpu", format!("Found: {}", facts.gpus.join("; "))));
        }
    }

    // HTTPS.
    let need_https = e.web.as_ref().map(|w| w.https).unwrap_or_default();
    let https = a.https.unwrap_or(need_https == HttpsNeed::Required);
    match need_https {
        HttpsNeed::Required if https => checks.push(check(
            "info",
            "https",
            "Needs HTTPS: Hearth turns it on for this app and gives it an https:// address",
        )),
        HttpsNeed::Required => checks.push(check(
            "warn",
            "https",
            "This app needs HTTPS to work properly; turn it on later in the app's HTTPS card",
        )),
        HttpsNeed::Recommended if !https => checks.push(check(
            "info",
            "https",
            "Some features (phone apps, camera) work best over HTTPS; you can turn it on now or later",
        )),
        _ => {}
    }

    // Env: option values, ports, host values. ${APP_DATA} is filled in at install.
    let mut env = r.env.clone();
    for (k, v) in &chosen {
        env.insert(k.clone(), v.to_string());
    }
    let render = group_gid("render").or_else(|| group_gid("video")).unwrap_or(0);
    let video = group_gid("video").unwrap_or(0);
    // Global defaults (Settings) win over what the host reports.
    let defaults: hearth_store::settings::Defaults =
        serde_json::from_str(&st.with_db(|db| db.setting("global_defaults"))).unwrap_or_default();
    env.insert("PUID".into(), defaults.puid.unwrap_or(st.host.puid).to_string());
    env.insert("PGID".into(), defaults.pgid.unwrap_or(st.host.pgid).to_string());
    env.insert(
        "TZ".into(),
        defaults.tz.clone().unwrap_or_else(|| st.host.tz.clone()),
    );
    if let Some(lang) = &defaults.lang {
        env.insert("LANG".into(), lang.clone());
    }
    env.insert("RENDER_GID".into(), render.to_string());
    env.insert("VIDEO_GID".into(), video.to_string());
    let mut generate = BTreeMap::new();
    for (k, v) in &e.env {
        if let Some(g) = &v.generate {
            generate.insert(k.clone(), g.clone());
        }
    }
    let used = find_vars(&compose_text);
    env.retain(|k, _| used.contains(k));

    // Guided setup: the account goes into .env (unused values are kept there), so it can be
    // shown later and the setup run again.
    if let (Some(spec), Some(view)) = (
        e.setup.as_ref().and_then(|s| s.account.as_ref()),
        setup.as_ref().and_then(|s| s.account.as_ref()),
    ) {
        env.insert(spec.user_var().to_string(), view.username.clone());
        match a.setup.password.as_deref().filter(|p| !p.is_empty()) {
            Some(p) => {
                env.insert(spec.password_var().to_string(), p.to_string());
                generate.remove(spec.password_var());
            }
            None => {
                generate.insert(spec.password_var().to_string(), "password".to_string());
            }
        }
    }

    // x-hearth: title, icon, web link, store details.
    let web_port = e.web.as_ref().and_then(|w| {
        w.port_env
            .as_ref()
            .and_then(|k| chosen.get(k).copied())
            .or(w.port)
    });
    let final_compose = add_x_hearth(
        &compose_text,
        e,
        &app,
        &st.store.icon_url(&app),
        web_port,
        &r.answers,
    )?;
    let ok = checks.iter().all(|c| c.level != "error");
    Ok(InstallPlan {
        entry: id.to_string(),
        kind: "compose".into(),
        name,
        user: None,
        users: Vec::new(),
        steps: Vec::new(),
        integrity: None,
        remove: Vec::new(),
        service: None,
        notice: e.notice.clone(),
        answers: r.answers,
        options,
        variants: r.variants,
        ports: planned,
        checks,
        ok,
        download_mb,
        disk_needed_mb: disk_needed,
        https,
        data_dir,
        compose: final_compose,
        addons: Vec::new(),
        setup,
        web_port,
        env,
        generate,
    })
}

// ----- native entries: a program installed into one person's home folder -----

/// The kind of a store entry, when it is in the store at all.
fn entry_kind(st: &State, id: &str) -> Option<EntryKind> {
    st.store.bundle(id).map(|(_, b)| b.entry.kind)
}

/// The real users on this host (uid 1000 and up, with a home folder).
async fn users(st: &State) -> Vec<String> {
    let v = st.helper.call(&Request::ListUsers).await.unwrap_or(Value::Null);
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|u| u.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Turns the entry's typed steps into the helper's (the two types are the same data).
fn native_steps(steps: &[Step]) -> Result<Vec<NativeStep>, String> {
    steps
        .iter()
        .map(|s| match s {
            Step::FetchText { fetch_text: t } => Ok(NativeStep::FetchText {
                url: t.url.clone(),
                var: t.var.clone(),
                pattern: t.pattern.clone(),
            }),
            Step::Fetch { fetch: f } => Ok(NativeStep::Fetch {
                url: f.url.clone(),
                name: f.name.clone(),
            }),
            Step::GpgVerify { gpg_verify: g } => Ok(NativeStep::GpgVerify {
                key: g.key.clone(),
                fingerprint: g.fingerprint.clone(),
                file: g.file.clone(),
                sig: g.sig.clone(),
            }),
            Step::Sha256Json { sha256_json: s } => Ok(NativeStep::Sha256Json {
                manifest: s.manifest.clone(),
                path: s.path.clone(),
                file: s.file.clone(),
            }),
            Step::Run { run } => Ok(NativeStep::Run {
                argv: run.argv.clone(),
            }),
        })
        .collect()
}

/// One step in plain words, for the install plan and the app's page.
fn step_text(step: &Step) -> String {
    match step {
        Step::FetchText { fetch_text: t } => format!("Reads {} (the version or a similar value)", t.url),
        Step::Fetch { fetch: f } => format!("Downloads {} from {}", f.name, f.url),
        Step::GpgVerify { gpg_verify: g } => format!(
            "Checks the signature of {} with the key {}…{}",
            g.file,
            &g.fingerprint[..8],
            &g.fingerprint[g.fingerprint.len().saturating_sub(8)..]
        ),
        Step::Sha256Json { sha256_json: s } => {
            format!("Checks the SHA-256 checksum of {} against {}", s.file, s.manifest)
        }
        Step::Run { run } => format!("Runs {}", run.argv.join(" ")),
    }
}

/// Plans a native entry: the user, the tools, the addresses, the steps, nothing about Docker.
async fn plan_native(st: &State, id: &str, a: &Answers) -> Result<InstallPlan, String> {
    let (_app, bundle) = st
        .store
        .bundle(id)
        .ok_or_else(|| format!("the store has no app '{id}' (refresh the store?)"))?;
    let e = &bundle.entry;
    let spec = e
        .native
        .as_ref()
        .ok_or_else(|| format!("the store entry {} has no native section", e.id))?;
    let mut checks = Vec::new();

    // Name.
    let (all, _) = super::apps::list(st).await;
    let taken = |n: &str| all.iter().any(|x| x.summary.id == n);
    let wanted = a.name.clone().unwrap_or_else(|| e.app_name.clone());
    let name = if a.name.is_none() && taken(&wanted) {
        (2..100)
            .map(|i| format!("{wanted}-{i}"))
            .find(|n| !taken(n))
            .unwrap_or(wanted)
    } else {
        wanted
    };
    if !proto::is_valid_hearth_app_name(&name) {
        checks.push(check(
            "error",
            "name",
            format!("'{name}' can't be an app name: use lowercase letters, digits and '-'"),
        ));
    } else if taken(&name) {
        checks.push(check(
            "error",
            "name",
            format!("an app named '{name}' already exists; pick another name"),
        ));
    }

    // CPU type.
    let arch = hearth_registry::Platform::host().architecture;
    if !e.requirements.architectures.contains(&arch) {
        checks.push(check(
            "error",
            "cpu",
            format!(
                "{} doesn't run on this server's CPU ({arch}); it supports {}",
                e.name,
                e.requirements.architectures.join(", ")
            ),
        ));
    } else {
        checks.push(check("ok", "cpu", format!("Runs on this CPU ({arch})")));
    }

    // The user.
    let people = users(st).await;
    let user = a
        .user
        .clone()
        .or_else(|| people.first().cloned())
        .unwrap_or_default();
    if people.is_empty() {
        checks.push(check(
            "error",
            "user",
            "This server has no normal user account (uid 1000 and up), so there's nowhere to install a program",
        ));
    } else if user.is_empty() || !people.iter().any(|p| p == &user) {
        checks.push(check(
            "error",
            "user",
            format!(
                "'{user}' isn't one of this server's users; pick {}",
                people.join(", ")
            ),
        ));
    } else {
        checks.push(check(
            "ok",
            "user",
            format!("{user} gets the program, in its home folder"),
        ));
    }

    // The tools the steps need.
    if !user.is_empty() && people.iter().any(|p| p == &user) {
        // A failed check is not the same as a missing tool: when the helper refuses the whole
        // request, every need used to look missing and the person was told to install tools that
        // were already there. Say what happened and let the install try.
        let found = match st
            .helper
            .call(&Request::NativeCheckTools {
                user: user.clone(),
                commands: spec.needs.clone(),
            })
            .await
        {
            Ok(v) => Some(v),
            Err(e) => {
                checks.push(check(
                    "warn",
                    "tools",
                    format!(
                        "Hearth could not check the tools this entry needs ({e}), so it can't say if they are all here; the install will fail if one is missing"
                    ),
                ));
                None
            }
        };
        if let Some(found) = found {
            for need in &spec.needs {
                let path = found
                    .get("tools")
                    .and_then(|t| t.get(need))
                    .and_then(Value::as_str);
                match path {
                    Some(p) => checks.push(check("ok", "tools", format!("{need}: {p}"))),
                    None => checks.push(check(
                        "error",
                        "tools",
                        format!(
                            "{need} is missing for {user}; install it first (for example: apt-get install {need})"
                        ),
                    )),
                }
            }
        }
    }

    // RAM: a program is much lighter than a container app, but say what it asks for.
    let facts = host_facts(st, Vec::new()).await;
    if e.requirements.ram_mb > 0 && facts.mem_total_mb < e.requirements.ram_mb {
        checks.push(check(
            "warn",
            "ram",
            format!(
                "{} asks for at least {} of RAM; this server has {}",
                e.name,
                size_text(e.requirements.ram_mb),
                size_text(facts.mem_total_mb)
            ),
        ));
    }

    // What it contacts, and what it keeps running.
    checks.push(check(
        "info",
        "network",
        format!(
            "Contacts only: {} (checked by the helper before every download)",
            spec.hosts.join(", ")
        ),
    ));
    if spec.integrity.method != hearth_store::model::IntegrityMethod::Checksum {
        checks.push(check("ok", "integrity", spec.integrity.text.clone()));
    } else {
        checks.push(check(
            "info",
            "integrity",
            format!("{} (a checksum from the same server)", spec.integrity.text),
        ));
    }

    // Already installed for that user?
    let same = all.iter().find(|x| {
        x.summary.id == name
            || (x.summary.kind == AppKind::Native
                && x.summary.title == e.name
                && linked_entry(st, &x.summary.id, x.store_app_id.as_deref()).as_deref() == Some(id))
    });
    if let Some(x) = same {
        checks.push(check(
            "info",
            "name",
            format!("{} is already on this server as '{}'", e.name, x.summary.id),
        ));
    }

    let steps: Vec<String> = spec.install.iter().map(step_text).collect();
    let service = spec.service.as_ref().map(|s| ServiceView {
        title: s.title.clone(),
        description: s.description.clone(),
        default: s.default,
    });
    let ok = checks.iter().all(|c| c.level != "error");
    Ok(InstallPlan {
        entry: id.to_string(),
        kind: "native".into(),
        name,
        user: Some(user),
        users: people,
        steps,
        integrity: Some(spec.integrity.text.clone()),
        remove: spec.remove.clone(),
        service,
        notice: e.notice.clone(),
        answers: BTreeMap::new(),
        options: Vec::new(),
        variants: Vec::new(),
        ports: Vec::new(),
        checks,
        ok,
        download_mb: 0,
        disk_needed_mb: 0,
        https: false,
        data_dir: String::new(),
        compose: String::new(),
        addons: Vec::new(),
        setup: None,
        web_port: None,
        env: BTreeMap::new(),
        generate: BTreeMap::new(),
    })
}

/// What the guided setup will do with these answers.
async fn plan_setup(
    st: &State,
    e: &Entry,
    a: &SetupAnswers,
    options: &BTreeMap<String, String>,
    facts: &HostFacts,
    checks: &mut Vec<Check>,
) -> Option<SetupView> {
    let s = e.setup.as_ref()?;
    let account = s.account.as_ref().map(|spec| {
        let username = a.username.clone().unwrap_or_else(|| spec.default_user.clone());
        let password = a.password.as_deref().unwrap_or_default();
        for problem in hearth_store::setup::check_account(spec, &username, password) {
            checks.push(check("error", "setup", problem));
        }
        AccountView {
            username,
            min_password: spec.min_password,
        }
    });
    let mut folders = Vec::new();
    let mut libraries = Vec::new();
    let mut library_types = Vec::new();
    if let Some(spec) = &s.libraries {
        library_types = spec.types.keys().cloned().collect();
        // The app's own (new, empty) data folder has nothing to find.
        if let Some(path) = options.get(&spec.option).filter(|p| p.starts_with('/')) {
            folders = subfolders(st, path).await;
        }
        match &a.libraries {
            Some(chosen) => {
                for problem in hearth_store::setup::check_libraries(spec, chosen) {
                    checks.push(check("error", "setup", problem));
                }
                for l in chosen.iter().filter(|l| !folders.contains(&l.folder)) {
                    checks.push(check(
                        "error",
                        "setup",
                        format!("The media folder has no folder named '{}'", l.folder),
                    ));
                }
                libraries = chosen.clone();
            }
            None => libraries = hearth_store::setup::detect(spec, &folders),
        }
    }
    // Models: nothing is picked for you. The install waits until at least one is chosen.
    let mut models = Vec::new();
    let mut selected_models = Vec::new();
    let mut models_mb = 0;
    if let Some(spec) = &s.models {
        let chosen: Vec<String> = a.models.clone().unwrap_or_default();
        for problem in hearth_store::setup::check_models(spec, &chosen) {
            checks.push(check("error", "setup", problem));
        }
        if chosen.is_empty() {
            checks.push(check(
                "error",
                "setup",
                "Pick at least one model to download".to_string(),
            ));
        }
        for c in &spec.choices {
            let fit = hearth_store::setup::fit_ram(c.ram_mb, facts.mem_total_mb);
            let selected = chosen.contains(&c.id);
            if selected {
                selected_models.push(c.id.clone());
                models_mb += c.download_mb;
                match fit {
                    "too_big" => checks.push(check(
                        "error",
                        "setup",
                        format!(
                            "{} needs about {} of memory; this server has {} in total. Pick a smaller model",
                            c.title,
                            size_text(c.ram_mb),
                            size_text(facts.mem_total_mb)
                        ),
                    )),
                    "tight" => checks.push(check(
                        "warn",
                        "setup",
                        format!(
                            "{} needs about {}: it runs, but other apps may have to make room",
                            c.title,
                            size_text(c.ram_mb)
                        ),
                    )),
                    _ => {}
                }
            }
            models.push(ModelView {
                id: c.id.clone(),
                title: c.title.clone(),
                good_at: c.good_at.clone(),
                download_mb: c.download_mb,
                ram_mb: c.ram_mb,
                note: c.note.clone(),
                recommended: c.recommended,
                fit,
                selected,
            });
        }
    }

    Some(SetupView {
        account,
        library_types,
        folders,
        libraries,
        models,
        selected_models,
        models_mb,
        steps: s
            .steps
            .iter()
            .filter(|x| !(x.each_model && models_mb == 0))
            .map(|x| x.name.clone())
            .collect(),
        checklist: super::setup::checklist(s, None),
    })
}

async fn subfolders(st: &State, path: &str) -> Vec<String> {
    st.helper
        .call(&Request::ListFolders {
            path: path.to_string(),
        })
        .await
        .ok()
        .and_then(|v| serde_json::from_value(v.get("folders")?.clone()).ok())
        .unwrap_or_default()
}

/// Records how a setup run went, and logs it.
fn record_setup(
    st: &State,
    job: &JobHandle,
    app: &str,
    result: &Result<super::setup::Outcome, String>,
    libraries: &[Library],
    models: &[String],
) {
    let (state, message) = match result {
        Ok(super::setup::Outcome::Done) => ("done", "Hearth finished the first-run setup.".to_string()),
        Ok(super::setup::Outcome::AlreadySetUp) => (
            "existing",
            "The app was already set up, so Hearth changed nothing. Sign in as before.".to_string(),
        ),
        Err(e) => ("failed", e.clone()),
    };
    job.log(match state {
        "failed" => format!(
            "warning: setup didn't finish: {message} (the app is installed; run the setup again from its page)"
        ),
        _ => message.clone(),
    });
    // Running it again on an app Hearth set up itself finds it set up: that stays "done", so
    // the saved sign-in details (which are the right ones) keep showing.
    let ours = st
        .with_db(|db| db.setup_status(app))
        .ok()
        .flatten()
        .is_some_and(|s| s.state == "done");
    let (state, message) = if state == "existing" && ours {
        (
            "done",
            "Already set up: there was nothing left to do.".to_string(),
        )
    } else {
        (state, message)
    };
    let status = SetupStatus {
        state: state.to_string(),
        message,
        libraries: serde_json::to_string(libraries).unwrap_or_default(),
        models: serde_json::to_string(models).unwrap_or_default(),
    };
    if let Err(e) = st.with_db(|db| db.set_setup_status(app, &status)) {
        job.log(format!("warning: couldn't save the setup result: {e}"));
    }
}

/// Runs the steps with the account saved in the app's `.env`.
async fn run_setup(
    st: &State,
    job: &JobHandle,
    app: &str,
    spec: &Setup,
    port: u16,
    libraries: &[Library],
    models: &[String],
) -> Result<(), String> {
    let (_, env_text) = engine::read_files(st, app).await?;
    let env = crate::compose_norm::parse_env(&env_text);
    let account = spec.account.as_ref().and_then(|a| {
        Some(super::setup::Account {
            username: env.get(a.user_var())?,
            password: env.get(a.password_var())?,
        })
    });
    let result = if spec.account.is_some() && account.is_none() {
        Err("the account saved at install is missing from the app's .env".to_string())
    } else {
        super::setup::run(job, spec, port, account, libraries, models).await
    };
    record_setup(st, job, app, &result, libraries, models);
    result.map(|_| ())
}

/// Runs an installed app's guided setup again (steps already done are skipped by the app).
pub async fn rerun_setup(st: &State, job: &JobHandle, app: &str) -> Result<Value, JobError> {
    let (spec, port) = setup_of(st, app)
        .await
        .ok_or_else(|| JobError::failed("this app has no guided setup"))?;
    let port = port.ok_or_else(|| JobError::failed("the app has no web port"))?;
    let status = st.with_db(|db| db.setup_status(app)).ok().flatten();
    let libraries: Vec<Library> = status
        .as_ref()
        .and_then(|s| serde_json::from_str(&s.libraries).ok())
        .unwrap_or_default();
    let models: Vec<String> = status
        .as_ref()
        .and_then(|s| serde_json::from_str(&s.models).ok())
        .unwrap_or_default();
    run_setup(st, job, app, &spec, port, &libraries, &models)
        .await
        .map_err(JobError::failed)?;
    Ok(json!({ "app": app }))
}

/// The guided setup and web port of an app installed from the store.
pub async fn setup_of(st: &State, app: &str) -> Option<(Setup, Option<u16>)> {
    let (compose, _) = engine::read_files(st, app).await.ok()?;
    let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&compose).ok()?;
    let x = doc.get("x-hearth")?;
    let id = x.get("store")?.get("id")?.as_str()?;
    let (_, bundle) = st.store.bundle(id)?;
    let port = x
        .get("web")
        .and_then(|w| w.get("port"))
        .and_then(serde_yaml_ng::Value::as_u64)
        .and_then(|p| u16::try_from(p).ok());
    Some((bundle.entry.setup?, port))
}

fn add_x_hearth(
    compose: &str,
    e: &Entry,
    app: &IndexApp,
    icon_url: &str,
    web_port: Option<u16>,
    answers: &BTreeMap<String, String>,
) -> Result<String, String> {
    use serde_yaml_ng::{Mapping, Value as Y};
    let mut doc: Y = serde_yaml_ng::from_str(compose).map_err(|e| e.to_string())?;
    let mut xh = Mapping::new();
    xh.insert("title".into(), e.name.clone().into());
    xh.insert("icon".into(), icon_url.into());
    if let (Some(w), Some(port)) = (&e.web, web_port) {
        let mut web = Mapping::new();
        web.insert("service".into(), w.service.clone().into());
        web.insert("port".into(), Y::Number(port.into()));
        web.insert("path".into(), w.path.clone().into());
        if let Some(h) = &w.health {
            web.insert("health".into(), h.clone().into());
        }
        xh.insert("web".into(), Y::Mapping(web));
        if !w.dashboard {
            xh.insert("dashboard".into(), Y::Bool(false));
        }
    }
    let mut store = Mapping::new();
    store.insert("id".into(), app.id.clone().into());
    let mut opts = Mapping::new();
    for (k, v) in answers {
        opts.insert(k.clone().into(), v.clone().into());
    }
    store.insert("options".into(), Y::Mapping(opts));
    let account = e.setup.as_ref().and_then(|s| s.account.as_ref());
    let mut labels: Vec<(String, String)> = Vec::new();
    if let Some(a) = account {
        labels.push(("Username".into(), a.user_var().into()));
        labels.push(("Password".into(), a.password_var().into()));
    }
    for (k, v) in &e.env {
        if let Some(label) = &v.show_as
            && !labels.iter().any(|(_, var)| var == k)
        {
            labels.push((label.clone(), k.clone()));
        }
    }
    let shown: Vec<Y> = labels
        .into_iter()
        .map(|(label, var)| {
            let mut m = Mapping::new();
            m.insert("label".into(), label.into());
            m.insert("env".into(), var.into());
            Y::Mapping(m)
        })
        .collect();
    if !shown.is_empty() {
        store.insert("show".into(), Y::Sequence(shown));
    }
    xh.insert("store".into(), Y::Mapping(store));
    if !e.backup_exclude.is_empty() {
        let mut b = Mapping::new();
        b.insert(
            "exclude".into(),
            Y::Sequence(e.backup_exclude.iter().map(|x| x.clone().into()).collect()),
        );
        xh.insert("backup".into(), Y::Mapping(b));
    }
    if let Some(m) = doc.as_mapping_mut() {
        m.insert("x-hearth".into(), Y::Mapping(xh));
    }
    serde_yaml_ng::to_string(&doc).map_err(|e| e.to_string())
}

fn random_secret(kind: &str) -> Result<String, String> {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).map_err(|e| e.to_string())?;
    Ok(match kind {
        "hex32" => hex::encode(buf),
        _ => {
            const ALPHA: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";
            buf.iter()
                .take(24)
                .map(|b| ALPHA[*b as usize % ALPHA.len()] as char)
                .collect()
        }
    })
}

/// Installs a store app and its chosen add-ons (runs as a job). A failing add-on doesn't undo
/// the app: it's reported, and can be added again from the app's page.
pub async fn install(
    st: &State,
    job: &JobHandle,
    id: &str,
    a: Answers,
    actor: &str,
) -> Result<Value, JobError> {
    let p = plan(st, id, &a).await.map_err(JobError::failed)?;
    if !p.ok {
        let errs: Vec<String> = p
            .checks
            .iter()
            .filter(|c| c.level == "error")
            .map(|c| c.message.clone())
            .collect();
        return Err(JobError::failed(errs.join("; ")));
    }
    if p.kind == "native" {
        let mut out = install_native(st, job, id, a, actor).await?;
        out["addons"] = json!([]);
        out["failed_addons"] = json!([]);
        return Ok(out);
    }
    if p.kind == "package" {
        // No add-ons, options, ports or data folders: the steps are the whole plan.
        return install_package(st, job, id, a, actor).await;
    }
    let parent = a.parent.clone();
    let mut out = install_one(st, job, id, a, actor).await?;
    if let Some(parent) = parent {
        st.with_db(|db| db.set_addon(&p.name, &parent))
            .map_err(|e| JobError::failed(e.to_string()))?;
    }
    let mut added = Vec::new();
    let mut failed = Vec::new();
    for x in p.addons.iter().filter(|x| x.selected) {
        if let Some(existing) = &x.existing {
            job.log(format!(
                "{} is already installed as '{existing}': linking it instead of adding a copy",
                x.name
            ));
            match link_as_addon(st, existing, &x.entry, &p.name) {
                Ok(()) => added.push(existing.clone()),
                Err(e) => failed.push(format!("{}: {e}", x.name)),
            }
            continue;
        }
        job.log(format!("adding {}", x.name));
        match install_one(st, job, &x.entry, Answers::default(), actor).await {
            Ok(v) => {
                let app = v["app"].as_str().unwrap_or_default().to_string();
                if let Err(e) = st.with_db(|db| db.set_addon(&app, &p.name)) {
                    failed.push(format!("{}: {e}", x.name));
                }
                added.push(app);
            }
            Err(_) => failed.push(format!("{}: the install failed (see above)", x.name)),
        }
    }
    for f in &failed {
        job.log(format!("warning: add-on {f}"));
    }
    out["addons"] = json!(added);
    out["failed_addons"] = json!(failed);
    Ok(out)
}

async fn install_one(
    st: &State,
    job: &JobHandle,
    id: &str,
    a: Answers,
    actor: &str,
) -> Result<Value, JobError> {
    job.log(format!("planning the install of {id}"));
    let p = plan_one(st, id, &a).await.map_err(JobError::failed)?;
    for c in &p.checks {
        if c.level != "ok" {
            job.log(format!("{}: {}", c.level, c.message));
        }
    }
    if !p.ok {
        let errs: Vec<String> = p
            .checks
            .iter()
            .filter(|c| c.level == "error")
            .map(|c| c.message.clone())
            .collect();
        return Err(JobError::failed(errs.join("; ")));
    }
    let (_, bundle) = st
        .store
        .bundle(id)
        .ok_or_else(|| JobError::failed("the store entry vanished"))?;
    let e = &bundle.entry;

    job.log("creating the app's data folders");
    let dirs: Vec<DataDirRequest> = e
        .data_dirs
        .iter()
        .map(|d| DataDirRequest {
            path: d.path.clone(),
            user: d.owner == "user",
        })
        .collect();
    let prepared = st
        .helper
        .call(&Request::PrepareAppData {
            app: p.name.clone(),
            dirs,
            uid: st.host.puid,
            gid: st.host.pgid,
        })
        .await
        .map_err(|e| JobError::failed(format!("can't create the data folders: {e}")))?;
    let root = prepared
        .get("root")
        .and_then(Value::as_str)
        .unwrap_or(&p.data_dir)
        .to_string();
    let created_root = prepared
        .get("created")
        .and_then(Value::as_array)
        .is_some_and(|c| c.iter().any(|x| x.as_str() == Some(root.as_str())));

    let mut sets: BTreeMap<String, String> = p
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.replace("${APP_DATA}", &root)))
        .collect();
    sets.insert("APP_DATA".into(), root.clone());
    for (k, kind) in &p.generate {
        sets.insert(k.clone(), random_secret(kind).map_err(JobError::failed)?);
    }

    let req = InstallRequest {
        app: p.name.clone(),
        compose: p.compose.clone(),
        sets,
        start: true,
        actor: actor.to_string(),
    };
    let result = engine::install(st, job, req).await;
    if let Err(err) = result {
        if created_root {
            let _ = st
                .helper
                .call(&Request::DeleteAppData {
                    app: p.name.clone(),
                    volumes: Vec::new(),
                    paths: vec![root.clone()],
                })
                .await;
        }
        return Err(err);
    }
    let mut out = json!({ "app": p.name, "entry": id });
    if let (Some(spec), Some(view)) = (&e.setup, &p.setup)
        && !spec.steps.is_empty()
    {
        let ok = match p.web_port {
            Some(port) => run_setup(
                st,
                job,
                &p.name,
                spec,
                port,
                &view.libraries,
                &view.selected_models,
            )
            .await
            .is_ok(),
            None => false,
        };
        out["setup_ok"] = json!(ok);
    }
    if p.https {
        job.log("turning on HTTPS for the app");
        match super::app_https::turn_on(st, &p.name, actor).await {
            Ok(urls) => {
                if let Some(u) = urls.first() {
                    job.log(format!("HTTPS address: {u}"));
                }
                out["https_urls"] = json!(urls);
            }
            Err(e) => job.log(format!(
                "warning: HTTPS couldn't be turned on: {e} (use the app's HTTPS card)"
            )),
        }
    }
    let account = e.setup.as_ref().is_some_and(|s| s.account.is_some());
    if account || e.env.values().any(|v| v.show_as.is_some()) {
        job.log("sign-in details are on the app's page (admins only)");
    }
    job.log(format!("{} is installed as '{}'", e.name, p.name));
    Ok(out)
}

/// Installs a native entry: the steps as the chosen user, then the app record (and its optional
/// service). Nothing is written to the app folder before the steps succeed.
async fn install_native(
    st: &State,
    job: &JobHandle,
    id: &str,
    a: Answers,
    actor: &str,
) -> Result<Value, JobError> {
    let p = plan_native(st, id, &a).await.map_err(JobError::failed)?;
    for c in &p.checks {
        if c.level != "ok" {
            job.log(format!("{}: {}", c.level, c.message));
        }
    }
    if !p.ok {
        let errs: Vec<String> = p
            .checks
            .iter()
            .filter(|c| c.level == "error")
            .map(|c| c.message.clone())
            .collect();
        return Err(JobError::failed(errs.join("; ")));
    }
    let (app, bundle) = st
        .store
        .bundle(id)
        .ok_or_else(|| JobError::failed("the store entry vanished"))?;
    let e = &bundle.entry;
    let spec = e
        .native
        .as_ref()
        .ok_or_else(|| JobError::failed("the store entry has no native section"))?;
    let user = p
        .user
        .clone()
        .ok_or_else(|| JobError::failed("no user to install for"))?;
    let steps = native_steps(&spec.install).map_err(JobError::failed)?;
    job.log(format!(
        "installing {} for {user} ({} steps, contacts only {})",
        e.name,
        steps.len(),
        spec.hosts.join(", ")
    ));
    let out = st
        .helper
        .call_stream(
            &Request::NativeInstall {
                app: p.name.clone(),
                user: user.clone(),
                hosts: spec.hosts.clone(),
                steps,
            },
            |l| job.log(format!("  {l}")),
        )
        .await
        .map_err(|e| JobError::failed(format!("the install failed: {e}")))?;

    // The record: a program app, plus the optional service.
    let wants_service = a
        .service
        .unwrap_or_else(|| spec.service.as_ref().is_some_and(|s| s.default));
    let mut def = AppDefinition {
        kind: AppKind::Native,
        title: e.name.clone(),
        icon: Some(st.store.icon_url(&app)),
        user: Some(user.clone()),
        version_cmd: Some(spec.version.clone()),
        remove_paths: Some(spec.remove.clone()),
        ..Default::default()
    };
    if wants_service && let Some(svc) = &spec.service {
        def.exec = Some(svc.exec.join(" "));
        def.restart = Some("on-failure".into());
    }
    let detail = super::kinds::add(st, job, &p.name, &def, wants_service, actor).await?;
    st.with_db(|db| db.set_store_link(&p.name, Some(id)))
        .map_err(|e| JobError::failed(e.to_string()))?;
    let version = version_of(st, &user, &spec.version).await;
    if let Some(v) = &version {
        job.log(v.to_string());
    }
    job.log(format!("{} is installed as '{}'", e.name, p.name));
    let mut result = json!({
        "app": p.name,
        "entry": id,
        "user": user,
        "version": version,
        "service": wants_service,
        "last_output": out.get("last_output").cloned().unwrap_or(Value::Null),
    });
    result["app_detail"] = detail;
    Ok(result)
}

/// Runs a native app's version command (None when it can't be read).
async fn version_of(st: &State, user: &str, argv: &[String]) -> Option<String> {
    st.helper
        .call(&Request::NativeVersion {
            user: user.to_string(),
            argv: argv.to_vec(),
        })
        .await
        .ok()
        .and_then(|v| v.get("version").and_then(Value::as_str).map(str::to_string))
}

/// Runs a native app's update steps (the same steps the entry lists for `update`).
pub async fn update_native(st: &State, job: &JobHandle, app: &str, _actor: &str) -> Result<Value, JobError> {
    let def = super::kinds::find(st, app)
        .await
        .ok_or_else(|| JobError::failed(format!("{app} isn't a service, native, link or package app")))?;
    if def.kind != AppKind::Native {
        return Err(JobError::failed(format!("{app} isn't a program app")));
    }
    let id = linked_entry(st, app, None)
        .ok_or_else(|| JobError::failed(format!("{app} isn't linked to a store entry")))?;
    let (_, bundle) = st
        .store
        .bundle(&id)
        .ok_or_else(|| JobError::failed(format!("the store has no entry '{id}' (refresh the store?)")))?;
    let spec = bundle
        .entry
        .native
        .as_ref()
        .ok_or_else(|| JobError::failed("the store entry isn't a program entry"))?;
    let user = def
        .user
        .clone()
        .ok_or_else(|| JobError::failed(format!("{app} has no user in its app.yaml")))?;
    if spec.update.is_empty() {
        return Err(JobError::failed(
            "this entry has no update steps; install the newer version by hand",
        ));
    }
    let steps = native_steps(&spec.update).map_err(JobError::failed)?;
    job.log(format!("updating {} for {user}", bundle.entry.name));
    st.helper
        .call_stream(
            &Request::NativeInstall {
                app: app.to_string(),
                user: user.clone(),
                hosts: spec.hosts.clone(),
                steps,
            },
            |l| job.log(format!("  {l}")),
        )
        .await
        .map_err(|e| JobError::failed(format!("the update failed: {e}")))?;
    let version = version_of(st, &user, &spec.version).await;
    if let Some(v) = &version {
        job.log(format!("now: {v}"));
    }
    Ok(json!({ "app": app, "version": version }))
}

/// Uninstalls a native app: the entry's `remove` files first, then the app record and its unit.
pub async fn uninstall_native(
    st: &State,
    job: &JobHandle,
    app: &str,
    def: &AppDefinition,
) -> Result<Value, JobError> {
    // A native app with a service is still running the program whose files about to go: stop it
    // first, or it keeps running from deleted files until the unit is removed.
    if def.exec.is_some() {
        let unit = format!("hearth-native-{app}.service");
        match st
            .helper
            .call(&Request::UnitAction {
                unit: unit.clone(),
                user: None,
                action: UnitAction::Stop,
            })
            .await
        {
            Ok(_) => job.log(format!("stopped {unit}")),
            Err(e) => job.log(format!(
                "couldn't stop {unit} ({e}); its files are removed anyway"
            )),
        }
    }
    let mut removed: Vec<String> = Vec::new();
    if let (Some(paths), Some(user)) = (&def.remove_paths, &def.user)
        && !paths.is_empty()
    {
        job.log(format!("removing {} from {user}'s home folder", paths.join(", ")));
        let v = st
            .helper
            .call(&Request::NativeRemovePaths {
                user: user.clone(),
                paths: paths.clone(),
            })
            .await
            .map_err(|e| JobError::failed(format!("the files couldn't be removed: {e}")))?;
        removed = v
            .get("removed")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
    }
    super::kinds::remove(st, job, app, def).await?;
    job.log(format!("{app} is uninstalled (its settings stay where they are)"));
    Ok(json!({ "removed": removed }))
}

// ----- package entries: a program installed with the system package manager (apt) -----

/// Turns the entry's typed steps into the helper's (the two types are the same data).
pub fn package_steps(steps: &[PackageStep]) -> Result<Vec<PackageStepDef>, String> {
    steps
        .iter()
        .map(|s| {
            Ok(match s {
                PackageStep::AptKey { apt_key: k } => PackageStepDef::AptKey {
                    url: k.url.clone(),
                    keyring: k.keyring.clone(),
                    fingerprint: k.fingerprint.clone(),
                },
                PackageStep::AptRepo { apt_repo: r } => PackageStepDef::AptRepo {
                    file: r.file.clone(),
                    url: r.url.clone(),
                    suite: r.suite.clone(),
                    components: r.components.clone(),
                    keyring: r.keyring.clone(),
                    architectures: r.architectures.clone(),
                },
                PackageStep::AptUpdate { apt_update: u } => {
                    PackageStepDef::AptUpdate { repo: u.repo.clone() }
                }
                PackageStep::AptInstall { apt_install: i } => PackageStepDef::AptInstall {
                    package: i.package.clone(),
                },
                PackageStep::AptRemove { apt_remove: r } => PackageStepDef::AptRemove {
                    package: r.package.clone(),
                },
                PackageStep::AptForget { apt_forget: f } => PackageStepDef::AptForget {
                    file: f.file.clone(),
                    keyring: f.keyring.clone(),
                },
            })
        })
        .collect()
}

/// The first and last 8 characters of a fingerprint, for a message.
fn short_fingerprint(f: &str) -> String {
    let n = f.chars().count();
    if n <= 16 {
        return f.to_string();
    }
    let head: String = f.chars().take(8).collect();
    let tail: String = f.chars().skip(n - 8).collect();
    format!("{head}…{tail}")
}

/// One step in plain words, for the install plan and the app's page.
fn package_step_text(step: &PackageStep) -> String {
    match step {
        PackageStep::AptKey { apt_key: k } => format!(
            "Fetches the key from {} and checks it really is {} before trusting it",
            k.url,
            short_fingerprint(&k.fingerprint)
        ),
        PackageStep::AptRepo { apt_repo: r } => format!(
            "Adds the repository {} (suite {}, {}) in a file under /etc/apt/sources.list.d",
            r.url,
            r.suite,
            r.components.join(" ")
        ),
        PackageStep::AptUpdate { apt_update: u } => {
            format!("Refreshes the package lists from {}", u.repo)
        }
        PackageStep::AptInstall { apt_install: i } => {
            format!("Installs {} and what it needs with apt", i.package)
        }
        PackageStep::AptRemove { apt_remove: r } => {
            format!("Removes the package {} with apt (its settings stay)", r.package)
        }
        PackageStep::AptForget { apt_forget: f } => {
            format!("Removes the repository {} and its key from this server", f.file)
        }
    }
}

/// A distro name as a person reads it (`debian` → `Debian`).
fn distro_title(id: &str) -> String {
    let mut c = id.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// What the entry supports, in words: "Ubuntu 22.04 or newer, Debian 12 or newer".
fn distro_words(spec: &PackageSpec) -> String {
    spec.distros
        .iter()
        .map(|d| format!("{} {} or newer", distro_title(&d.id), d.min_version))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The system this server runs, as a person reads it.
fn host_system(os: &crate::sysupdate::OsRelease) -> String {
    if !os.pretty_name.is_empty() {
        return os.pretty_name.clone();
    }
    match (os.id.is_empty(), os.version_id.is_empty()) {
        (false, false) => format!("{} {}", distro_title(&os.id), os.version_id),
        (false, true) => distro_title(&os.id),
        _ => "an unknown system".to_string(),
    }
}

/// Is this the system the entry names? `id_like` counts too, so a derived system (Linux Mint is
/// Ubuntu) is checked against Ubuntu's rule.
async fn plan_package(st: &State, id: &str, a: &Answers) -> Result<InstallPlan, String> {
    let (_app, bundle) = st
        .store
        .bundle(id)
        .ok_or_else(|| format!("the store has no app '{id}' (refresh the store?)"))?;
    let e = &bundle.entry;
    let spec = e
        .package
        .as_ref()
        .ok_or_else(|| format!("the store entry {} has no package section", e.id))?;
    let mut checks = Vec::new();

    // Name.
    let (all, _) = super::apps::list(st).await;
    let taken = |n: &str| all.iter().any(|x| x.summary.id == n);
    let wanted = a.name.clone().unwrap_or_else(|| e.app_name.clone());
    let name = if a.name.is_none() && taken(&wanted) {
        (2..100)
            .map(|i| format!("{wanted}-{i}"))
            .find(|n| !taken(n))
            .unwrap_or(wanted)
    } else {
        wanted
    };
    if !proto::is_valid_hearth_app_name(&name) {
        checks.push(check(
            "error",
            "name",
            format!("'{name}' can't be an app name: use lowercase letters, digits and '-'"),
        ));
    } else if taken(&name) {
        checks.push(check(
            "error",
            "name",
            format!("an app named '{name}' already exists; pick another name"),
        ));
    }

    // CPU type.
    let arch = hearth_registry::Platform::host().architecture;
    if !e.requirements.architectures.contains(&arch) {
        checks.push(check(
            "error",
            "cpu",
            format!(
                "{} doesn't run on this server's CPU ({arch}); it supports {}",
                e.name,
                e.requirements.architectures.join(", ")
            ),
        ));
    } else {
        checks.push(check("ok", "cpu", format!("Runs on this CPU ({arch})")));
    }

    // The system: apt only works on Debian-based systems, and an entry may name the ones it is
    // built for. This is a guess the helper checks again before it touches anything.
    let os = crate::sysupdate::os_release();
    let host = host_system(&os);
    let family = |x: &str| os.id == x || os.id_like.iter().any(|l| l == x);
    if spec.distros.is_empty() {
        if family("debian") || family("ubuntu") {
            checks.push(check(
                "ok",
                "system",
                format!("{host} uses apt, which this entry needs"),
            ));
        } else {
            checks.push(check(
                "error",
                "system",
                format!(
                    "{} installs with apt, which {host} doesn't have; it needs Ubuntu or Debian",
                    e.name
                ),
            ));
        }
    } else {
        let words = distro_words(spec);
        let found = spec
            .distros
            .iter()
            .find(|d| os.id == d.id || os.id_like.iter().any(|l| l == &d.id));
        match found {
            None => checks.push(check(
                "error",
                "system",
                format!("{} needs {words}; this server runs {host}", e.name),
            )),
            Some(_) if os.version_id.is_empty() => checks.push(check(
                "warn",
                "system",
                format!(
                    "Hearth can't read this server's version ({host}); {} needs {words}. The install tries anyway",
                    e.name
                ),
            )),
            Some(d) => {
                if crate::sysupdate::reboot::version_cmp(&os.version_id, &d.min_version)
                    == std::cmp::Ordering::Less
                {
                    checks.push(check(
                        "error",
                        "system",
                        format!("{} needs {words}; this server runs {host}", e.name),
                    ));
                } else {
                    checks.push(check(
                        "ok",
                        "system",
                        format!("{host} is supported: this needs {words}"),
                    ));
                }
            }
        }
    }

    // RAM: an app with a window needs more than its install size, but say what it asks for.
    let facts = host_facts(st, Vec::new()).await;
    if e.requirements.ram_mb > 0 && facts.mem_total_mb < e.requirements.ram_mb {
        checks.push(check(
            "warn",
            "ram",
            format!(
                "{} asks for at least {} of RAM; this server has {}",
                e.name,
                size_text(e.requirements.ram_mb),
                size_text(facts.mem_total_mb)
            ),
        ));
    }

    // What it contacts, and how the package is checked.
    checks.push(check(
        "info",
        "network",
        format!(
            "Contacts only: {} (checked by the helper before every download)",
            spec.hosts.join(", ")
        ),
    ));
    if spec.integrity.method == IntegrityMethod::Checksum {
        checks.push(check(
            "info",
            "integrity",
            format!("{} (a checksum from the same server)", spec.integrity.text),
        ));
    } else {
        checks.push(check("ok", "integrity", spec.integrity.text.clone()));
    }
    checks.push(check(
        "info",
        "system",
        format!(
            "Installs the system package '{}' as root, for every user on this server",
            spec.name
        ),
    ));

    // Already installed?
    if let Some(x) = all.iter().find(|x| {
        x.summary.id == name
            || (x.summary.kind == AppKind::Package
                && linked_entry(st, &x.summary.id, x.store_app_id.as_deref()).as_deref() == Some(id))
    }) {
        checks.push(check(
            "info",
            "name",
            format!("{} is already on this server as '{}'", e.name, x.summary.id),
        ));
    }

    let steps: Vec<String> = spec.install.iter().map(package_step_text).collect();
    let remove: Vec<String> = spec.remove.iter().map(package_step_text).collect();
    let ok = checks.iter().all(|c| c.level != "error");
    Ok(InstallPlan {
        entry: id.to_string(),
        kind: "package".into(),
        name,
        user: None,
        users: Vec::new(),
        steps,
        integrity: Some(spec.integrity.text.clone()),
        remove,
        service: None,
        notice: e.notice.clone(),
        answers: BTreeMap::new(),
        options: Vec::new(),
        variants: Vec::new(),
        ports: Vec::new(),
        checks,
        ok,
        download_mb: 0,
        disk_needed_mb: 0,
        https: false,
        data_dir: String::new(),
        compose: String::new(),
        addons: Vec::new(),
        setup: None,
        web_port: None,
        env: BTreeMap::new(),
        generate: BTreeMap::new(),
    })
}

/// The version apt reports for a package (None when it isn't installed).
pub async fn package_version(st: &State, package: &str) -> Option<String> {
    st.helper
        .call(&Request::PackageEntryVersion {
            package: package.to_string(),
        })
        .await
        .ok()
        .and_then(|v| v.get("version").and_then(Value::as_str).map(str::to_string))
}

/// Installs a package entry: the steps as root, then the app record. Nothing is written to the app
/// folder before the steps succeed.
async fn install_package(
    st: &State,
    job: &JobHandle,
    id: &str,
    a: Answers,
    actor: &str,
) -> Result<Value, JobError> {
    let p = plan_package(st, id, &a).await.map_err(JobError::failed)?;
    for c in &p.checks {
        if c.level != "ok" {
            job.log(format!("{}: {}", c.level, c.message));
        }
    }
    if !p.ok {
        let errs: Vec<String> = p
            .checks
            .iter()
            .filter(|c| c.level == "error")
            .map(|c| c.message.clone())
            .collect();
        return Err(JobError::failed(errs.join("; ")));
    }
    let (app, bundle) = st
        .store
        .bundle(id)
        .ok_or_else(|| JobError::failed("the store entry vanished"))?;
    let e = &bundle.entry;
    let spec = e
        .package
        .as_ref()
        .ok_or_else(|| JobError::failed("the store entry has no package section"))?;
    let steps = package_steps(&spec.install).map_err(JobError::failed)?;
    job.log(format!(
        "installing {} with apt as root ({} steps, contacts only {})",
        e.name,
        steps.len(),
        spec.hosts.join(", ")
    ));
    let out = st
        .helper
        .call_stream(
            &Request::PackageEntryRun {
                app: p.name.clone(),
                hosts: spec.hosts.clone(),
                steps,
            },
            |l| job.log(format!("  {l}")),
        )
        .await
        .map_err(|e| JobError::failed(format!("the install failed: {e}")))?;

    let def = AppDefinition {
        kind: AppKind::Package,
        title: e.name.clone(),
        icon: Some(st.store.icon_url(&app)),
        package: Some(spec.name.clone()),
        // apt, not Flatpak: the system's own package manager.
        package_backend: Some("native".into()),
        version_cmd: Some(spec.version.clone()),
        ..Default::default()
    };
    let detail = super::kinds::add(st, job, &p.name, &def, false, actor).await?;
    st.with_db(|db| db.set_store_link(&p.name, Some(id)))
        .map_err(|e| JobError::failed(e.to_string()))?;
    let version = package_version(st, &spec.name).await;
    if let Some(v) = &version {
        job.log(v.to_string());
    }
    job.log(format!("{} is installed as '{}'", e.name, p.name));
    let mut result = json!({
        "app": p.name,
        "entry": id,
        "version": version,
        "last_output": out.get("last_output").cloned().unwrap_or(Value::Null),
    });
    result["app_detail"] = detail;
    Ok(result)
}

/// The Update button for a program from the store: a `kind: native` entry (one user's home) or a
/// `kind: package` entry (apt, for the whole server).
pub async fn update_program(st: &State, job: &JobHandle, app: &str, actor: &str) -> Result<Value, JobError> {
    let def = super::kinds::find(st, app)
        .await
        .ok_or_else(|| JobError::failed(format!("{app} isn't a service, native, link or package app")))?;
    match def.kind {
        AppKind::Native => update_native(st, job, app, actor).await,
        AppKind::Package => update_package(st, job, app, &def).await,
        _ => Err(JobError::failed(format!("{app} isn't a program app"))),
    }
}

/// Runs a package entry's update steps: apt installs the newer version of the same package.
async fn update_package(
    st: &State,
    job: &JobHandle,
    app: &str,
    def: &AppDefinition,
) -> Result<Value, JobError> {
    let id = linked_entry(st, app, None)
        .ok_or_else(|| JobError::failed(format!("{app} isn't linked to a store entry")))?;
    let (_, bundle) = st
        .store
        .bundle(&id)
        .ok_or_else(|| JobError::failed(format!("the store has no entry '{id}' (refresh the store?)")))?;
    let spec = bundle
        .entry
        .package
        .as_ref()
        .ok_or_else(|| JobError::failed("the store entry isn't a package entry"))?;
    if spec.update.is_empty() {
        return Err(JobError::failed(
            "this entry has no update steps; update the package by hand (apt-get install --only-upgrade)",
        ));
    }
    let steps = package_steps(&spec.update).map_err(JobError::failed)?;
    job.log(format!("updating {} with apt as root", bundle.entry.name));
    st.helper
        .call_stream(
            &Request::PackageEntryRun {
                app: app.to_string(),
                hosts: spec.hosts.clone(),
                steps,
            },
            |l| job.log(format!("  {l}")),
        )
        .await
        .map_err(|e| JobError::failed(format!("the update failed: {e}")))?;
    let package = def.package.clone().unwrap_or_else(|| spec.name.clone());
    let version = package_version(st, &package).await;
    if let Some(v) = &version {
        job.log(format!("now: {v}"));
    }
    Ok(json!({ "app": app, "version": version }))
}

// ----- links between installed apps and store entries -----

/// The store entry an installed app belongs to: from its compose file (store installs) or a link
/// made by the user.
pub fn linked_entry(st: &State, app: &str, from_compose: Option<&str>) -> Option<String> {
    from_compose
        .filter(|s| s.contains('.'))
        .map(str::to_string)
        .or_else(|| st.with_db(|db| db.store_link(app).ok().flatten()))
}

/// A store entry for "link it?" on an app without images (a program or service): the one entry
/// whose app name is the app's id, or whose name is its title. None when nothing or several match.
pub fn suggest_entry_by_name(st: &State, id: &str, title: &str) -> Option<String> {
    let found: Vec<String> = st
        .store
        .bundles()
        .into_iter()
        .filter(|b| b.entry.app_name == id || b.entry.name.eq_ignore_ascii_case(title.trim()))
        .map(|b| b.entry.id.clone())
        .collect();
    match found.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// A store entry whose main image the app runs, for "link it?".
pub fn suggest_entry(st: &State, images: &[String]) -> Option<String> {
    let names: HashSet<String> = images
        .iter()
        .map(|i| hearth_store::lint::parse_image(i).name)
        .collect();
    let mut found: Vec<(String, String)> = Vec::new();
    for b in st.store.bundles() {
        if known_images(&b).iter().any(|i| names.contains(i)) {
            found.push((b.entry.name.clone(), b.entry.id.clone()));
        }
    }
    found.sort();
    found.into_iter().next().map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broker_inside_another_app_counts_as_built_in() {
        let known = vec![hearth_store::lint::parse_image("eclipse-mosquitto").name];
        assert!(has_bundled(
            &known,
            &["tsightler/ring-mqtt:latest", "eclipse-mosquitto:2"]
        ));
        // On its own it's the add-on itself (linkable), not a built-in one.
        assert!(!has_bundled(&known, &["eclipse-mosquitto:2"]));
        assert!(!has_bundled(&known, &["nginx:alpine", "redis:7"]));
    }
}
