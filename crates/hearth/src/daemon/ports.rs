//! The port map: which app uses which host port, ports two apps both want, and ports open on the
//! host that no Hearth app explains. Read-only.
//!
//! Sources: each Hearth app's compose file (published ports), each app's HTTPS proxy port, Hearth's
//! own web UI ports, and /proc/net for what is actually listening. Apps Hearth doesn't manage (and
//! containers on host or ipvlan networks) show up only as "open, not from a Hearth app".

use super::State;
use super::api::ApiError;
use super::auth::Principal;
use axum::routing::get;
use axum::{Json, Router, extract::State as AxState};
use hearth_core::model::scopes;
use hearth_core::output::Envelope;
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Owner {
    /// App id, or "hearth" for Hearth itself.
    pub app: String,
    /// What the port is for: "published", "https" (Hearth's HTTPS proxy), "web ui", "redirect".
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PortRow {
    pub proto: String,
    pub port: u16,
    pub owners: Vec<Owner>,
    /// Something is listening/bound on it now.
    pub open: bool,
    /// More than one owner wants it.
    pub clash: bool,
}

#[derive(Debug, Serialize)]
pub struct PortMap {
    pub ports: Vec<PortRow>,
    pub clashes: usize,
    /// Apps whose compose file couldn't be read (their ports are missing).
    pub warnings: Vec<String>,
}

/// Builds the rows: every claimed port, plus open ports nobody claimed. Sorted by port, then proto.
pub fn build(claims: &[(String, u16, Owner)], open: &HashSet<(String, u16)>) -> Vec<PortRow> {
    let mut map: BTreeMap<(u16, String), Vec<Owner>> = BTreeMap::new();
    for (proto, port, owner) in claims {
        let v = map.entry((*port, proto.clone())).or_default();
        if !v.contains(owner) {
            v.push(owner.clone());
        }
    }
    for (proto, port) in open {
        map.entry((*port, proto.clone())).or_default();
    }
    map.into_iter()
        .map(|((port, proto), owners)| {
            let apps: HashSet<&str> = owners.iter().map(|o| o.app.as_str()).collect();
            PortRow {
                open: open.contains(&(proto.clone(), port)),
                clash: apps.len() > 1,
                proto,
                port,
                owners,
            }
        })
        .collect()
}

/// The port of an http(s) URL (explicit, else 80/443).
pub fn url_port(url: &str) -> Option<u16> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    match host.rsplit_once(':') {
        Some((h, p)) if !host.starts_with('[') || h.ends_with(']') => p.parse().ok(),
        _ => match scheme {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        },
    }
}

pub fn routes() -> Router<State> {
    Router::new().route("/v1/ports", get(port_map))
}

async fn port_map(AxState(st): AxState<State>, p: Principal) -> ApiResult<PortMap> {
    p.require(scopes::READ)?;
    let mut claims = Vec::new();
    let mut warnings = Vec::new();
    let (https, redirect) = st.web_listeners.configured_ports();
    let own = |role: &str| Owner {
        app: "hearth".into(),
        role: role.into(),
    };
    claims.push(("tcp".to_string(), https, own("web ui")));
    if let Some(r) = redirect {
        claims.push(("tcp".to_string(), r, own("redirect")));
    }
    let (apps, _) = super::apps::list(&st).await;
    for a in &apps {
        if let Some(port) = a.summary.web_url.as_deref().and_then(url_port) {
            claims.push((
                "tcp".into(),
                port,
                Owner {
                    app: a.summary.id.clone(),
                    role: "web".into(),
                },
            ));
        }
        if let Some(port) = a.summary.https_port {
            claims.push((
                "tcp".into(),
                port,
                Owner {
                    app: a.summary.id.clone(),
                    role: "https".into(),
                },
            ));
        }
    }
    match super::engine::hearth_apps(&st).await {
        Ok(ids) => {
            for id in ids {
                match super::engine::read_files(&st, &id).await {
                    Ok((compose, _)) => {
                        for (proto, port) in super::engine::published_ports(&compose) {
                            claims.push((
                                proto,
                                port,
                                Owner {
                                    app: id.clone(),
                                    role: "published".into(),
                                },
                            ));
                        }
                    }
                    Err(e) => warnings.push(format!("{id}: can't read its compose file ({e})")),
                }
            }
        }
        Err(e) => warnings.push(format!("can't list Hearth apps: {e}")),
    }
    let ports = build(&claims, &super::engine::ports_in_use());
    let clashes = ports.iter().filter(|r| r.clash).count();
    Ok(Json(Envelope::success(PortMap {
        ports,
        clashes,
        warnings,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(app: &str, role: &str) -> Owner {
        Owner {
            app: app.into(),
            role: role.into(),
        }
    }

    #[test]
    fn clash_open_and_unclaimed() {
        let claims = vec![
            ("tcp".to_string(), 8080, o("a", "published")),
            ("tcp".to_string(), 8080, o("b", "published")),
            ("udp".to_string(), 8080, o("a", "published")),
            ("tcp".to_string(), 8443, o("a", "https")),
            ("tcp".to_string(), 8443, o("a", "https")),
        ];
        let open: HashSet<_> = [("tcp".to_string(), 8080), ("tcp".to_string(), 22)].into();
        let rows = build(&claims, &open);
        let keys: Vec<_> = rows.iter().map(|r| (r.port, r.proto.as_str())).collect();
        assert_eq!(
            keys,
            vec![(22, "tcp"), (8080, "tcp"), (8080, "udp"), (8443, "tcp")]
        );
        assert!(rows[0].owners.is_empty() && rows[0].open && !rows[0].clash);
        assert!(rows[1].clash && rows[1].open);
        assert!(!rows[2].clash && !rows[2].open);
        assert_eq!(rows[3].owners.len(), 1);
        assert!(!rows[3].clash);
    }

    #[test]
    fn ports_of_urls() {
        assert_eq!(url_port("http://jarvis:8123/"), Some(8123));
        assert_eq!(url_port("http://jarvis:8080/admin"), Some(8080));
        assert_eq!(url_port("https://jarvis/x"), Some(443));
        assert_eq!(url_port("http://[::1]:9000/"), Some(9000));
        assert_eq!(url_port("http://[::1]/"), Some(80));
        assert_eq!(url_port("nonsense"), None);
    }

    #[test]
    fn same_app_two_roles_is_not_a_clash() {
        let claims = vec![
            ("tcp".to_string(), 9000, o("a", "published")),
            ("tcp".to_string(), 9000, o("a", "https")),
        ];
        let rows = build(&claims, &HashSet::new());
        assert!(!rows[0].clash);
    }
}
