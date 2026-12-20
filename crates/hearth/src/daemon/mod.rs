//! `hearth daemon`: the unprivileged service behind the CLI (and later the web UI and app).

mod api;
mod api_changes;
mod api_store;
mod app_https;
pub mod apps;
mod auth;
mod autoupdate;
pub mod db;
mod doctor;
mod domain;
mod engine;
mod health;
mod helper_client;
mod jobs;
mod kinds;
mod migrate;
mod notes;
mod notify;
mod notify_events;
mod notify_quiet;
mod offbox;
mod ports;
mod proxy;
mod recipes;
mod release_notes;
mod rename;
mod setup;
pub mod stats;
pub mod store;
mod system;
mod tls;
mod versions;
mod web;
mod web_auth;
mod web_listen;

use db::Db;
use hearth_registry::RegistryClient;
use helper_client::HelperClient;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket: PathBuf,
    pub helper_socket: PathBuf,
    pub state_dir: PathBuf,
    /// Delay before the first background version check.
    pub first_check_delay: Duration,
    /// Interval between background version checks.
    pub check_interval: Duration,
    /// Values for `PUID`/`PGID` when a compose file expects them.
    pub puid: u32,
    pub pgid: u32,
    /// Addresses for the HTTPS web UI (empty: no web UI).
    pub web_listen: Vec<std::net::SocketAddr>,
    /// Plain-HTTP port that redirects to the web UI (None: off).
    pub web_redirect_port: Option<u16>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        DaemonConfig {
            socket: "/run/hearth/hearth.sock".into(),
            helper_socket: "/run/hearth-helper/helper.sock".into(),
            state_dir: "/var/lib/hearth".into(),
            first_check_delay: Duration::from_secs(120),
            check_interval: Duration::from_secs(6 * 3600),
            puid: 1000,
            pgid: 1000,
            web_listen: vec!["[::]:443".parse().expect("address")],
            web_redirect_port: Some(80),
        }
    }
}

#[derive(Clone)]
pub struct State {
    helper: HelperClient,
    db: Arc<Mutex<Db>>,
    registry: Arc<RegistryClient>,
    hostname: String,
    check_lock: Arc<tokio::sync::Mutex<()>>,
    jobs: Arc<jobs::Jobs>,
    host: Arc<HostDefaults>,
    system: Arc<system::SystemState>,
    certs: Arc<tls::CertStore>,
    web: Arc<web_auth::WebAuth>,
    proxies: Arc<proxy::Proxies>,
    web_listeners: Arc<web_listen::WebListeners>,
    store: Arc<store::Store>,
    notifier: Arc<notify_events::Notifier>,
    /// When the domain was last read, and its base name.
    domain_cache: Arc<Mutex<(Option<std::time::Instant>, Option<String>)>>,
    /// The app list, which costs one Docker inspect per container and image. A store page asks
    /// for it three or four times in one view, so it is kept for a moment (see
    /// [`State::apps_cached`]). Dropped when a job finishes, so a change shows at once.
    apps_cache: Arc<Mutex<AppsCache>>,
    state_dir: PathBuf,
}

/// Every app on every endpoint, and the warnings from listing them.
pub type AppList = (Vec<hearth_core::model::AppDetail>, Vec<String>);
/// When the app list was taken, and the list itself (see [`State::apps_cached`]).
type AppsCache = (Option<std::time::Instant>, Option<Arc<AppList>>);

/// How long the app list is kept. Short enough that an outside change (a container stopped by
/// hand) shows almost at once, long enough to cover one page view.
const APPS_TTL: Duration = Duration::from_secs(2);

/// Values filled into compose files that expect a manager to provide them.
#[derive(Debug, Clone)]
pub struct HostDefaults {
    pub puid: u32,
    pub pgid: u32,
    pub tz: String,
}

/// The host's time zone: /etc/timezone, else the /etc/localtime link, else UTC.
pub fn host_timezone() -> String {
    if let Ok(t) = std::fs::read_to_string("/etc/timezone") {
        let t = t.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| {
            let s = p.to_string_lossy().into_owned();
            s.split_once("zoneinfo/").map(|(_, z)| z.to_string())
        })
        .unwrap_or_else(|| "UTC".to_string())
}

impl State {
    /// The app list from a moment ago, if it is still fresh.
    pub fn apps_cached(&self) -> Option<AppList> {
        let cache = self.apps_cache.lock().unwrap_or_else(|p| p.into_inner());
        match (&cache.0, &cache.1) {
            (Some(at), Some(list)) if at.elapsed() < APPS_TTL => Some((list.0.clone(), list.1.clone())),
            _ => None,
        }
    }

    /// Keeps a freshly listed set of apps for the next reader.
    pub fn remember_apps(&self, list: AppList) {
        let mut cache = self.apps_cache.lock().unwrap_or_else(|p| p.into_inner());
        *cache = (Some(std::time::Instant::now()), Some(Arc::new(list)));
    }

    /// Drops the cached app list. Called when a job finishes and when an app is added or
    /// removed outside a job, so nobody is shown the list from before the change.
    pub fn forget_apps(&self) {
        let mut cache = self.apps_cache.lock().unwrap_or_else(|p| p.into_inner());
        *cache = (None, None);
    }

    /// Re-reads the domain on next use (after it's set up or removed).
    pub fn forget_domain(&self) {
        self.domain_cache.lock().unwrap_or_else(|p| p.into_inner()).0 = None;
    }

    /// `<name>.duckdns.org` when your own domain is set up.
    pub fn domain_base(&self) -> Option<String> {
        let mut cache = self.domain_cache.lock().unwrap_or_else(|p| p.into_inner());
        if cache.0.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
            *cache = (
                Some(std::time::Instant::now()),
                domain::load_config(self).map(|c| c.base()),
            );
        }
        cache.1.clone()
    }

    /// Runs `f` with the database. Never call across an `.await`.
    pub fn with_db<R>(&self, f: impl FnOnce(&Db) -> R) -> R {
        let guard = self.db.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&guard)
    }
}

pub async fn run(cfg: DaemonConfig) -> Result<(), String> {
    std::fs::create_dir_all(&cfg.state_dir).map_err(|e| format!("{}: {e}", cfg.state_dir.display()))?;
    let db = Db::open(&cfg.state_dir.join("hearth.db")).map_err(|e| format!("database: {e}"))?;
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_else(|_| "localhost".into());
    let registry =
        RegistryClient::new(concat!("hearth/", env!("CARGO_PKG_VERSION"))).map_err(|e| e.to_string())?;
    let state = State {
        helper: HelperClient::new(cfg.helper_socket.clone()),
        db: Arc::new(Mutex::new(db)),
        registry: Arc::new(registry),
        certs: Arc::new(tls::CertStore::new(&cfg.state_dir, &hostname)),
        web: Arc::new(web_auth::WebAuth::new(&cfg.state_dir)),
        proxies: Arc::new(proxy::Proxies::default()),
        web_listeners: Arc::new(web_listen::WebListeners::default()),
        store: Arc::new(store::Store::new(&cfg.state_dir)),
        notifier: Arc::new(notify_events::Notifier::new(&cfg.state_dir)),
        domain_cache: Arc::new(Mutex::new((None, None))),
        apps_cache: Arc::new(Mutex::new((None, None) as AppsCache)),
        state_dir: cfg.state_dir.clone(),
        hostname,
        check_lock: Arc::new(tokio::sync::Mutex::new(())),
        jobs: Arc::new(jobs::Jobs::default()),
        host: Arc::new(HostDefaults {
            puid: cfg.puid,
            pgid: cfg.pgid,
            tz: host_timezone(),
        }),
        system: Arc::new(system::SystemState::load(&cfg.state_dir)),
    };

    if let Some(dir) = cfg.socket.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let _ = std::fs::remove_file(&cfg.socket);
    let listener =
        tokio::net::UnixListener::bind(&cfg.socket).map_err(|e| format!("{}: {e}", cfg.socket.display()))?;
    // Owner and group (the `hearth` group) may connect; nobody else.
    std::fs::set_permissions(&cfg.socket, std::fs::Permissions::from_mode(0o660))
        .map_err(|e| format!("{}: {e}", cfg.socket.display()))?;

    match state.helper.call(&hearth_core::proto::Request::Ping).await {
        Ok(_) => tracing::info!("helper reachable"),
        Err(e) => tracing::warn!("helper not reachable yet: {e}"),
    }

    // Make Hearth apps match their desired state once Docker has settled after a boot.
    let st = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        engine::reconcile(&st).await;
    });

    tokio::spawn(versions::scheduler(
        state.clone(),
        cfg.first_check_delay,
        cfg.check_interval,
    ));

    tokio::spawn(system::scheduler(state.clone()));
    tokio::spawn(notify_events::dispatcher(state.clone()));
    tokio::spawn(notify_events::monitor(state.clone()));
    tokio::spawn(doctor::scheduler(state.clone()));
    tokio::spawn(offbox::scheduler(state.clone()));
    store::spawn_refresher(state.clone());

    if !cfg.web_listen.is_empty() {
        let users = state.with_db(|db| db.count_users()).unwrap_or(0);
        state.web.init(users);
        // The local certificate must exist before the first connection; Tailscale's comes later.
        let certs = state.certs.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || certs.refresh_local())
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        {
            tracing::warn!("local HTTPS certificate: {e}");
        }
        state.certs.set_domain(domain::load_certs(&state));
        tokio::spawn(tls::refresher(state.clone()));
        state.web_listeners.set_redirect_port(cfg.web_redirect_port);
        tokio::spawn(web::serve(state.clone(), cfg.web_listen.clone()));
        for (app, problem) in state.proxies.sync(&state) {
            tracing::warn!(app, "app HTTPS: {problem}");
        }
    }

    tracing::info!(socket = %cfg.socket.display(), "daemon listening");
    let app = api::router(state).into_make_service_with_connect_info::<auth::Peer>();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| e.to_string())
}

async fn shutdown_signal() {
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => return std::future::pending().await,
    };
    tokio::select! {
        _ = term.recv() => {},
        _ = tokio::signal::ctrl_c() => {},
    }
    tracing::info!("shutting down");
}
