//! Where the HTTPS web UI listens: every address (the default), or only the ones you pick, so
//! another app can use port 443 on a different address of this server.
//!
//! A change made through the web UI is a trial: it goes back on its own unless it's confirmed
//! ("Keep") within a short time, and an unconfirmed change never survives a restart. That way a
//! wrong choice can't lock you out. Changes through the socket (`hearth web listen`) apply at once:
//! the socket doesn't depend on the web UI, so it's also the way back.

use super::State;
use super::api::ApiError;
use super::auth::Principal;
use super::web::{Handler, LocalIp};
use axum::extract::State as AxState;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use hearth_core::Error;
use hearth_core::model::scopes;
use hearth_core::output::Envelope;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

/// The chosen addresses (JSON list of IPs); not set = every address.
const KEY: &str = "web_listen_ips";
/// An unconfirmed change: what to go back to, and when.
const PENDING_KEY: &str = "web_listen_pending";
/// How often addresses that couldn't be used (Tailscale not up yet at boot) are tried again.
const RETRY: Duration = Duration::from_secs(30);

fn confirm_secs() -> u64 {
    // Tests shorten the trial; everyone else gets two minutes.
    std::env::var("HEARTH_WEB_LISTEN_CONFIRM_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Pending {
    /// The addresses before the change (None = every address).
    previous: Option<Vec<IpAddr>>,
    /// Unix time when it goes back.
    until: i64,
}

struct Running {
    acceptor: tokio_rustls::TlsAcceptor,
    limit: Arc<tokio::sync::Semaphore>,
    handler: Handler,
    /// What should be listening, and the loops that are.
    wanted: Vec<SocketAddr>,
    loops: Vec<(SocketAddr, JoinHandle<()>)>,
}

/// The web UI's listening sockets, which can be swapped while Hearth runs.
#[derive(Default)]
pub struct WebListeners {
    /// The addresses from `--web-listen` / `HEARTH_WEB_LISTEN` (default `[::]:443`): used when no
    /// addresses are chosen, and the port for chosen ones.
    base: Mutex<Vec<SocketAddr>>,
    running: tokio::sync::Mutex<Option<Running>>,
}

impl WebListeners {
    pub fn set_base(&self, base: Vec<SocketAddr>) {
        *self.base.lock().unwrap_or_else(|p| p.into_inner()) = base;
    }

    fn port(&self) -> u16 {
        self.base
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .first()
            .map_or(443, SocketAddr::port)
    }

    /// The sockets for these chosen addresses (None = the base addresses).
    fn addrs(&self, chosen: Option<&[IpAddr]>) -> Vec<SocketAddr> {
        match chosen {
            Some(ips) => {
                let port = self.port();
                ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()
            }
            None => self.base.lock().unwrap_or_else(|p| p.into_inner()).clone(),
        }
    }

    /// Starts listening (called once the TLS setup is ready).
    pub async fn start(
        &self,
        st: &State,
        acceptor: tokio_rustls::TlsAcceptor,
        limit: Arc<tokio::sync::Semaphore>,
        handler: Handler,
    ) {
        let chosen = startup_choice(st);
        let wanted = self.addrs(chosen.as_deref());
        let mut r = Running {
            acceptor,
            limit,
            handler,
            wanted,
            loops: Vec::new(),
        };
        bind_missing(&mut r);
        *self.running.lock().await = Some(r);
    }

    /// Switches to these sockets. Fails (and keeps the old ones) if none of them can be used.
    async fn switch(&self, wanted: Vec<SocketAddr>) -> Result<Vec<String>, String> {
        let mut guard = self.running.lock().await;
        let Some(r) = guard.as_mut() else {
            return Err("the web UI isn't running (started with --web-listen off?)".into());
        };
        let old = std::mem::replace(&mut r.wanted, wanted);
        // Close first: a wildcard socket on the port blocks binding single addresses on it.
        close_all(r).await;
        let failed = bind_missing(r);
        if r.loops.is_empty() {
            r.wanted = old;
            bind_missing(r);
            return Err(format!("couldn't listen on any of them: {}", failed.join("; ")));
        }
        Ok(failed)
    }

    async fn listening(&self) -> (Vec<String>, Vec<String>) {
        let guard = self.running.lock().await;
        let Some(r) = guard.as_ref() else {
            return (Vec::new(), Vec::new());
        };
        let on: Vec<String> = r.loops.iter().map(|(a, _)| a.to_string()).collect();
        let off = r
            .wanted
            .iter()
            .filter(|a| !r.loops.iter().any(|(b, _)| b == *a))
            .map(ToString::to_string)
            .collect();
        (on, off)
    }

    /// Tries the addresses that couldn't be used before, every 30 seconds.
    pub async fn retry_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(RETRY).await;
            if let Some(r) = self.running.lock().await.as_mut()
                && r.loops.len() < r.wanted.len()
            {
                bind_missing(r);
            }
        }
    }
}

async fn close_all(r: &mut Running) {
    for (_, h) in r.loops.drain(..) {
        h.abort();
        // Waiting makes sure the socket is closed before anything binds the port again.
        let _ = h.await;
    }
}

/// Binds each wanted address that isn't listening yet; returns the failures.
fn bind_missing(r: &mut Running) -> Vec<String> {
    let mut failed = Vec::new();
    for addr in r.wanted.clone() {
        if r.loops.iter().any(|(a, _)| *a == addr) {
            continue;
        }
        match super::web::bind(addr) {
            Ok(l) => {
                tracing::info!(%addr, "web UI listening (HTTPS)");
                let h = tokio::spawn(super::web::accept_loop(
                    l,
                    r.acceptor.clone(),
                    r.limit.clone(),
                    r.handler.clone(),
                ));
                r.loops.push((addr, h));
            }
            Err(e) => {
                tracing::warn!(%addr, "web UI not listening: {e}");
                failed.push(format!("{addr}: {e}"));
            }
        }
    }
    failed
}

fn read_chosen(st: &State) -> Option<Vec<IpAddr>> {
    st.with_db(|db| db.raw_setting(KEY))
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn save_chosen(st: &State, chosen: Option<&[IpAddr]>) -> Result<(), String> {
    let v = chosen.map(|c| serde_json::to_string(c).unwrap_or_default());
    st.with_db(|db| db.set_raw_setting(KEY, v.as_deref()))
}

fn read_pending(st: &State) -> Option<Pending> {
    st.with_db(|db| db.raw_setting(PENDING_KEY))
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn save_pending(st: &State, p: Option<&Pending>) -> Result<(), String> {
    let v = p.map(|p| serde_json::to_string(p).unwrap_or_default());
    st.with_db(|db| db.set_raw_setting(PENDING_KEY, v.as_deref()))
}

/// The addresses to use at startup. A change that was never confirmed is undone here.
fn startup_choice(st: &State) -> Option<Vec<IpAddr>> {
    if let Some(p) = read_pending(st) {
        tracing::warn!("the web UI addresses were changed but never confirmed: going back");
        let _ = save_chosen(st, p.previous.as_deref());
        let _ = save_pending(st, None);
    }
    read_chosen(st)
}

/// Addresses that can be chosen, with a label saying how people reach them.
#[derive(Serialize)]
pub struct Choice {
    ip: IpAddr,
    label: &'static str,
    /// The address this request came in on.
    current: bool,
}

fn label(ip: &IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(v) if v.is_loopback() => "this server only",
        IpAddr::V6(v) if v.is_loopback() => "this server only",
        IpAddr::V4(v) if v.octets()[0] == 100 && (v.octets()[1] & 0xc0) == 64 => "Tailscale",
        IpAddr::V6(v) if v.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0] => "Tailscale",
        IpAddr::V4(v) if v.is_private() => "home network",
        IpAddr::V4(_) => "public",
        IpAddr::V6(_) => "home network (IPv6)",
    }
}

fn choices(st: &State, current: Option<IpAddr>) -> Vec<Choice> {
    let mut ips: Vec<IpAddr> = super::tls::local_names(&st.hostname)
        .iter()
        .filter_map(|n| n.parse().ok())
        .collect();
    // An address already chosen stays listed even while it's missing (Tailscale down).
    for ip in read_chosen(st).unwrap_or_default() {
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    ips.into_iter()
        .map(|ip| Choice {
            label: label(&ip),
            current: current == Some(ip),
            ip,
        })
        .collect()
}

#[derive(Serialize)]
pub struct ListenView {
    /// None = every address.
    chosen: Option<Vec<IpAddr>>,
    port: u16,
    choices: Vec<Choice>,
    /// Sockets listening now.
    listening: Vec<String>,
    /// Chosen sockets that couldn't be opened (tried again every 30 s).
    not_listening: Vec<String>,
    /// Unix time an unconfirmed change goes back, if there is one.
    pending_until: Option<i64>,
}

async fn view(st: &State, current: Option<IpAddr>) -> ListenView {
    let (listening, not_listening) = st.web_listeners.listening().await;
    ListenView {
        chosen: read_chosen(st),
        port: st.web_listeners.port(),
        choices: choices(st, current),
        listening,
        not_listening,
        pending_until: read_pending(st).map(|p| p.until),
    }
}

pub fn routes() -> Router<State> {
    Router::new()
        .route("/v1/web/listen", get(show).put(set))
        .route("/v1/web/listen/keep", post(keep))
}

fn local(ip: Option<Extension<LocalIp>>) -> Option<IpAddr> {
    ip.and_then(|Extension(LocalIp(ip))| ip)
}

async fn show(
    AxState(st): AxState<State>,
    p: Principal,
    ip: Option<Extension<LocalIp>>,
) -> ApiResult<ListenView> {
    p.require(scopes::READ)?;
    Ok(Json(Envelope::success(view(&st, local(ip)).await)))
}

#[derive(Deserialize)]
struct SetBody {
    /// The addresses to listen on; null or left out = every address.
    #[serde(default)]
    addresses: Option<Vec<IpAddr>>,
    #[serde(default)]
    dry_run: bool,
}

async fn set(
    AxState(st): AxState<State>,
    p: Principal,
    ip: Option<Extension<LocalIp>>,
    Json(b): Json<SetBody>,
) -> ApiResult<ListenView> {
    p.require(scopes::ADMIN)?;
    let current = local(ip);
    let mut chosen = b.addresses.clone();
    if let Some(list) = chosen.as_mut() {
        let mut seen = Vec::new();
        list.retain(|a| {
            let a = a.to_canonical();
            let new = !seen.contains(&a);
            seen.push(a);
            new
        });
        *list = seen;
        if list.is_empty() {
            return Err(Error::Usage("pick at least one address (or every address)".into()).into());
        }
        let known = choices(&st, None);
        if let Some(bad) = list.iter().find(|a| !known.iter().any(|c| c.ip == **a)) {
            return Err(Error::Usage(format!("{bad} isn't an address of this server")).into());
        }
        if list.iter().any(IpAddr::is_unspecified) {
            return Err(Error::Usage("use \"every address\" instead of 0.0.0.0 or ::".into()).into());
        }
    }
    if b.dry_run {
        let mut v = view(&st, current).await;
        v.chosen = chosen;
        return Ok(Json(Envelope::success(v)));
    }
    let previous = read_chosen(&st);
    // Over the web it's a trial (unless it's going back to every address, which can't lock anyone
    // out); over the socket it's final.
    let trial = p.uid.is_none() && chosen.is_some();
    let addrs = st.web_listeners.addrs(chosen.as_deref());
    let failed = st.web_listeners.switch(addrs).await.map_err(Error::Usage)?;
    save_chosen(&st, chosen.as_deref()).map_err(Error::Other)?;
    if trial {
        // Going back restores what was there before the first unconfirmed change.
        let previous = read_pending(&st).map_or(previous, |p| p.previous);
        let until = super::db::now() + confirm_secs() as i64;
        save_pending(&st, Some(&Pending { previous, until })).map_err(Error::Other)?;
        tokio::spawn(revert_later(st.clone(), until));
    } else {
        save_pending(&st, None).map_err(Error::Other)?;
    }
    tracing::info!(
        addresses = ?chosen,
        trial,
        failed = ?failed,
        by = %p.actor(),
        "web UI addresses changed"
    );
    Ok(Json(Envelope::success(view(&st, current).await)))
}

/// Goes back if the trial started at `until` is still unconfirmed by then.
async fn revert_later(st: State, until: i64) {
    let wait = (until - super::db::now()).max(0) as u64;
    tokio::time::sleep(Duration::from_secs(wait)).await;
    let Some(p) = read_pending(&st).filter(|p| p.until == until) else {
        return; // kept, or changed again since
    };
    tracing::warn!("the new web UI addresses weren't confirmed: going back");
    let addrs = st.web_listeners.addrs(p.previous.as_deref());
    match st.web_listeners.switch(addrs).await {
        Ok(_) => {
            let _ = save_chosen(&st, p.previous.as_deref());
            let _ = save_pending(&st, None);
        }
        Err(e) => tracing::warn!("going back failed: {e} (restart Hearth to go back)"),
    }
}

async fn keep(
    AxState(st): AxState<State>,
    p: Principal,
    ip: Option<Extension<LocalIp>>,
) -> ApiResult<ListenView> {
    p.require(scopes::ADMIN)?;
    if read_pending(&st).is_some() {
        save_pending(&st, None).map_err(Error::Other)?;
        tracing::info!(by = %p.actor(), "web UI addresses kept");
    }
    Ok(Json(Envelope::success(view(&st, local(ip)).await)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(label(&"127.0.0.1".parse().unwrap()), "this server only");
        assert_eq!(label(&"100.80.173.62".parse().unwrap()), "Tailscale");
        assert_eq!(label(&"fd7a:115c:a1e0::e432:ad3f".parse().unwrap()), "Tailscale");
        assert_eq!(label(&"10.0.0.75".parse().unwrap()), "home network");
        assert_eq!(label(&"100.200.1.1".parse().unwrap()), "public");
    }
}
