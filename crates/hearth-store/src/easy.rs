//! Easy Config: the editable settings of an app's compose file, as typed fields.
//!
//! The compose file stays the source of truth. This module only reads the fields Hearth knows
//! (environment values, published ports, host folders) and writes one value back; everything
//! else in the file is left as it was. Types come from the name and the value, so the same
//! code works for store apps and for apps Hearth didn't install.

use serde::Serialize;
use serde_yaml_ng::{Mapping, Value};

/// What kind of editor a field gets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FieldKind {
    /// Free text.
    Text,
    /// Hidden by default, with a "make new" button.
    Secret,
    /// `true` / `false`.
    Switch,
    /// A host port that maps to the container port `container`.
    Port { container: u16 },
    /// An IANA time zone (`TZ`): searchable list, detected zone at the top.
    TimeZone,
    /// A Linux user id (`PUID`, `UID`, `USER_ID`).
    User,
    /// A Linux group id (`PGID`, `GID`, `GROUP_ID`).
    Group,
    /// A folder on the host (a bind mount).
    Folder { container_path: String },
    /// A language code (`LANG`, `LANGUAGE`).
    Language,
}

/// One editable setting.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Field {
    /// The compose service the setting belongs to.
    pub service: String,
    /// Where the value lives: `env:NAME`, `port:<index>` or `volume:<index>`.
    pub location: String,
    /// Label shown on the form: the variable name, or a description of the port or folder.
    pub label: String,
    pub value: String,
    /// Flattened, so the JSON has `"kind": "secret"` (and `container` / `container_path`
    /// for ports and folders) next to the other fields.
    #[serde(flatten)]
    pub kind: FieldKind,
}

/// Guess a field's type from its variable name and current value.
pub fn guess_kind(name: &str, value: &str) -> FieldKind {
    let up = name.to_ascii_uppercase();
    if up == "TZ" || up == "TIMEZONE" || up.ends_with("_TZ") {
        return FieldKind::TimeZone;
    }
    if matches!(up.as_str(), "PUID" | "UID" | "USER_ID" | "PUID_USER") {
        return FieldKind::User;
    }
    if matches!(up.as_str(), "PGID" | "GID" | "GROUP_ID") {
        return FieldKind::Group;
    }
    if up == "LANG" || up == "LANGUAGE" || up.ends_with("_LANG") {
        return FieldKind::Language;
    }
    if [
        "PASSWORD",
        "PASSWD",
        "SECRET",
        "TOKEN",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
    ]
    .iter()
    .any(|w| up.contains(w))
    {
        return FieldKind::Secret;
    }
    if matches!(value.to_ascii_lowercase().as_str(), "true" | "false") {
        return FieldKind::Switch;
    }
    FieldKind::Text
}

/// The editable fields of every service in a compose file, in file order.
pub fn fields(compose: &str) -> Result<Vec<Field>, String> {
    let doc: Value = serde_yaml_ng::from_str(compose).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for (service, svc) in services(&doc) {
        for (name, value) in env_pairs(svc) {
            let kind = guess_kind(&name, &value);
            out.push(Field {
                service: service.clone(),
                location: format!("env:{name}"),
                label: name,
                value,
                kind,
            });
        }
        for (i, item) in list(svc, "ports").iter().enumerate() {
            if let Some((host, container)) = port_pair(item) {
                out.push(Field {
                    service: service.clone(),
                    location: format!("port:{i}"),
                    label: format!("Port for {container}"),
                    value: host.to_string(),
                    kind: FieldKind::Port { container },
                });
            }
        }
        for (i, item) in list(svc, "volumes").iter().enumerate() {
            if let Some((host, container)) = bind_mount(item) {
                out.push(Field {
                    service: service.clone(),
                    location: format!("volume:{i}"),
                    label: format!("Folder for {container}"),
                    value: host,
                    kind: FieldKind::Folder {
                        container_path: container,
                    },
                });
            }
        }
    }
    Ok(out)
}

/// Write one value back. `location` is one of the values from [`Field::location`].
pub fn set_value(compose: &str, service: &str, location: &str, value: &str) -> Result<String, String> {
    let mut doc: Value = serde_yaml_ng::from_str(compose).map_err(|e| e.to_string())?;
    let svc = service_mut(&mut doc, service).ok_or_else(|| format!("no service '{service}'"))?;
    if let Some(name) = location.strip_prefix("env:") {
        set_env(svc, name, value)?;
    } else if let Some(i) = location.strip_prefix("port:") {
        let i: usize = i.parse().map_err(|_| format!("bad location '{location}'"))?;
        let item = list_mut(svc, "ports", i)?;
        let text = item
            .as_str()
            .ok_or("port is not in host:container form")?
            .to_string();
        port_pair(item).ok_or("port is not in host:container form")?;
        // Keep a bind address ("127.0.0.1:") and a protocol ("/udp") as they were.
        let parts: Vec<&str> = text.split(':').collect();
        let new = match parts.as_slice() {
            [_, c] => format!("{value}:{c}"),
            [ip, _, c] => format!("{ip}:{value}:{c}"),
            _ => return Err("port is not in host:container form".into()),
        };
        *item = Value::String(new);
    } else if let Some(i) = location.strip_prefix("volume:") {
        let i: usize = i.parse().map_err(|_| format!("bad location '{location}'"))?;
        let item = list_mut(svc, "volumes", i)?;
        let (_, container) = bind_mount(item).ok_or("volume is not a host folder")?;
        *item = Value::String(format!("{value}:{container}"));
    } else {
        return Err(format!("bad location '{location}'"));
    }
    serde_yaml_ng::to_string(&doc).map_err(|e| e.to_string())
}

fn services(doc: &Value) -> Vec<(String, &Value)> {
    match doc.get("services") {
        Some(Value::Mapping(m)) => m
            .iter()
            .filter_map(|(k, v)| k.as_str().map(|k| (k.to_string(), v)))
            .collect(),
        _ => Vec::new(),
    }
}

fn service_mut<'a>(doc: &'a mut Value, name: &str) -> Option<&'a mut Value> {
    doc.get_mut("services")?.get_mut(name)
}

fn list<'a>(svc: &'a Value, key: &str) -> Vec<&'a Value> {
    match svc.get(key) {
        Some(Value::Sequence(s)) => s.iter().collect(),
        _ => Vec::new(),
    }
}

fn list_mut<'a>(svc: &'a mut Value, key: &str, i: usize) -> Result<&'a mut Value, String> {
    match svc.get_mut(key) {
        Some(Value::Sequence(s)) => s.get_mut(i).ok_or_else(|| format!("no {key} item {i}")),
        _ => Err(format!("no {key}")),
    }
}

/// Environment as (name, value) pairs, from either the map or the `NAME=value` list form.
fn env_pairs(svc: &Value) -> Vec<(String, String)> {
    match svc.get("environment") {
        Some(Value::Mapping(m)) => m
            .iter()
            .filter_map(|(k, v)| Some((k.as_str()?.to_string(), scalar(v)?)))
            .collect(),
        Some(Value::Sequence(s)) => s
            .iter()
            .filter_map(|v| v.as_str())
            .filter_map(|s| {
                let (k, v) = s.split_once('=')?;
                Some((k.to_string(), v.to_string()))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn set_env(svc: &mut Value, name: &str, value: &str) -> Result<(), String> {
    let map = svc.as_mapping_mut().ok_or("service is not a mapping")?;
    let key = Value::String("environment".into());
    match map.get_mut(&key) {
        Some(Value::Mapping(m)) => {
            m.insert(Value::String(name.into()), Value::String(value.into()));
            Ok(())
        }
        Some(Value::Sequence(s)) => {
            let prefix = format!("{name}=");
            let entry = format!("{name}={value}");
            match s
                .iter()
                .position(|v| v.as_str().is_some_and(|x| x.starts_with(&prefix)))
            {
                Some(i) => s[i] = Value::String(entry),
                None => s.push(Value::String(entry)),
            }
            Ok(())
        }
        Some(_) => Err("environment has an unknown form".into()),
        None => {
            let mut m = Mapping::new();
            m.insert(Value::String(name.into()), Value::String(value.into()));
            map.insert(key, Value::Mapping(m));
            Ok(())
        }
    }
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `"8096:8096"` or `"127.0.0.1:8096:8096"` → (host, container). Ranges and bare ports are skipped.
fn port_pair(item: &Value) -> Option<(u16, u16)> {
    let s = item.as_str()?;
    let parts: Vec<&str> = s.split(':').collect();
    let (host, container) = match parts.as_slice() {
        [h, c] => (*h, *c),
        [_, h, c] => (*h, *c),
        _ => return None,
    };
    let host: u16 = host.parse().ok()?;
    let container = container.split('/').next()?.parse().ok()?;
    Some((host, container))
}

/// `"/srv/media:/media:ro"` → (host folder, container folder). Named volumes are skipped.
fn bind_mount(item: &Value) -> Option<(String, String)> {
    let s = item.as_str()?;
    let mut parts = s.splitn(3, ':');
    let host = parts.next()?;
    let container = parts.next()?;
    if host.starts_with('/') || host.starts_with("./") || host.starts_with("${") {
        Some((host.to_string(), container.to_string()))
    } else {
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const COMPOSE: &str = r#"
services:
  jellyfin:
    image: jellyfin/jellyfin
    environment:
      TZ: Europe/Amsterdam
      PUID: "1000"
      JELLYFIN_PASSWORD: hunter2
      HW_ACCEL: true
    ports:
      - "8096:8096"
      - "127.0.0.1:7359:7359/udp"
    volumes:
      - /srv/media:/media:ro
      - jellyfin-config:/config
"#;

    #[test]
    fn guesses_types_from_names_and_values() {
        assert_eq!(guess_kind("TZ", "x"), FieldKind::TimeZone);
        assert_eq!(guess_kind("PUID", "1000"), FieldKind::User);
        assert_eq!(guess_kind("PGID", "1000"), FieldKind::Group);
        assert_eq!(guess_kind("LANG", "en_US"), FieldKind::Language);
        assert_eq!(guess_kind("ADMIN_PASSWORD", "x"), FieldKind::Secret);
        assert_eq!(guess_kind("HW_ACCEL", "true"), FieldKind::Switch);
        assert_eq!(guess_kind("NAME", "x"), FieldKind::Text);
    }

    #[test]
    fn lists_env_ports_and_host_folders_but_not_named_volumes() {
        let f = fields(COMPOSE).unwrap();
        let loc: Vec<&str> = f.iter().map(|x| x.location.as_str()).collect();
        assert_eq!(
            loc,
            vec![
                "env:TZ",
                "env:PUID",
                "env:JELLYFIN_PASSWORD",
                "env:HW_ACCEL",
                "port:0",
                "port:1",
                "volume:0"
            ]
        );
        assert_eq!(f[4].kind, FieldKind::Port { container: 8096 });
        assert_eq!(f[5].kind, FieldKind::Port { container: 7359 });
        assert_eq!(
            f[6].kind,
            FieldKind::Folder {
                container_path: "/media".into()
            }
        );
    }

    #[test]
    fn fields_serialize_with_a_flat_kind() {
        let f = fields(COMPOSE).unwrap();
        let json: serde_json::Value = serde_json::to_value(&f[2]).unwrap();
        assert_eq!(json["kind"], "secret");
        assert_eq!(json["label"], "JELLYFIN_PASSWORD");
        let port: serde_json::Value = serde_json::to_value(&f[4]).unwrap();
        assert_eq!(port["kind"], "port");
        assert_eq!(port["container"], 8096);
        let folder: serde_json::Value = serde_json::to_value(&f[6]).unwrap();
        assert_eq!(folder["container_path"], "/media");
    }

    #[test]
    fn sets_one_value_and_keeps_the_rest() {
        let out = set_value(COMPOSE, "jellyfin", "env:TZ", "Europe/Paris").unwrap();
        let f = fields(&out).unwrap();
        assert_eq!(f[0].value, "Europe/Paris");
        assert_eq!(f[1].value, "1000");
        let out = set_value(&out, "jellyfin", "port:0", "8100").unwrap();
        let f = fields(&out).unwrap();
        assert_eq!(f[4].value, "8100");
        assert_eq!(f[4].kind, FieldKind::Port { container: 8096 });
        assert!(out.contains("jellyfin-config:/config"));
    }

    #[test]
    fn list_form_environment_is_updated_in_place() {
        let text = "services:\n  app:\n    environment:\n      - TZ=UTC\n      - X=1\n";
        let out = set_value(text, "app", "env:TZ", "Asia/Tokyo").unwrap();
        assert!(out.contains("TZ=Asia/Tokyo"));
        assert!(out.contains("X=1"));
        let out = set_value(&out, "app", "env:NEW", "v").unwrap();
        assert!(out.contains("NEW=v"));
    }

    #[test]
    fn port_change_keeps_bind_address_and_protocol() {
        let out = set_value(COMPOSE, "jellyfin", "port:1", "7400").unwrap();
        assert!(out.contains("127.0.0.1:7400:7359/udp"), "{out}");
    }

    #[test]
    fn bad_locations_are_refused() {
        assert!(set_value(COMPOSE, "jellyfin", "env", "x").is_err());
        assert!(set_value(COMPOSE, "nope", "env:TZ", "x").is_err());
        assert!(set_value(COMPOSE, "jellyfin", "port:9", "1").is_err());
    }
}
