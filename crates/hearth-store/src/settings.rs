//! Global defaults (set once in Settings, filled into every install and Easy Config form) and the
//! time zone list the time zone picker shows.
//!
//! The zone list is read from the host's `tzdata.zi` (zic's compact text form). Zones are the `Z`
//! lines; links (`L target alias`) count as zones too, since users pick aliases like `US/Eastern`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Zone names from a `tzdata.zi` text, sorted and without duplicates.
pub fn zones_from_tzdata(text: &str) -> Vec<String> {
    let mut out: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some("Z"), Some(name)) => Some(name.to_string()),
                (Some("L"), Some(_target)) => parts.next().map(str::to_string),
                _ => None,
            }
        })
        .filter(|n| valid_zone_name(n))
        .collect();
    out.sort();
    out.dedup();
    out
}

fn valid_zone_name(name: &str) -> bool {
    !name.is_empty()
        && (name.contains('/') || name == "UTC" || name == "GMT")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c))
}

/// Pull the zone to show at the top of the picker, the server's own zone first. `timedatectl`'s
/// output has a `Time zone: <zone> (<abbr>, <offset>)` line.
pub fn zone_from_timedatectl(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("Time zone:")?;
        rest.split_whitespace().next().map(str::to_string)
    })
}

/// Global defaults. Every field is optional: unset means "ask on each install".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Defaults {
    /// IANA zone, e.g. `Europe/Amsterdam`.
    pub tz: Option<String>,
    /// User id the apps should run as (`PUID`).
    pub puid: Option<u32>,
    /// Group id the apps should run as (`PGID`).
    pub pgid: Option<u32>,
    /// Language code, e.g. `en_US` (`LANG`).
    pub lang: Option<String>,
    /// Named media folders on the host (`movies` → `/srv/media/movies`).
    pub folders: BTreeMap<String, String>,
}

impl Defaults {
    /// Check the values against the known zone list and the folder rules. Returns every problem.
    pub fn check(&self, zones: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(tz) = &self.tz
            && !zones.iter().any(|z| z == tz)
        {
            out.push(format!("'{tz}' is not a known time zone"));
        }
        if let Some(lang) = &self.lang
            && !valid_lang(lang)
        {
            out.push(format!("'{lang}' is not a language code like en_US"));
        }
        for (name, path) in &self.folders {
            if !path.starts_with('/') {
                out.push(format!("folder '{name}' must be an absolute path"));
            }
            if path.contains("..") {
                out.push(format!("folder '{name}' must not contain '..'"));
            }
        }
        out
    }
}

fn valid_lang(s: &str) -> bool {
    let (a, b) = match s.split_once('_') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    (2..=3).contains(&a.len())
        && a.chars().all(|c| c.is_ascii_lowercase())
        && b.is_none_or(|b| b.len() == 2 && b.chars().all(|c| c.is_ascii_uppercase()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const TZ: &str = "Z Africa/Abidjan -0:16:8 - LMT 1912\nL Australia/Sydney Australia/ACT\nZ Europe/Amsterdam 1:0 - CET\nZ Etc/GMT 0 - GMT\n";

    #[test]
    fn zones_include_links_and_are_sorted() {
        let z = zones_from_tzdata(TZ);
        assert_eq!(
            z,
            vec!["Africa/Abidjan", "Australia/ACT", "Etc/GMT", "Europe/Amsterdam"]
        );
    }

    #[test]
    fn server_zone_comes_from_timedatectl() {
        let out = "               Local time: Sun 2026-11-29 16:00:00 EST\n           Time zone: America/New_York (EST, -0500)\n";
        assert_eq!(zone_from_timedatectl(out).as_deref(), Some("America/New_York"));
        assert_eq!(zone_from_timedatectl("nothing here"), None);
    }

    #[test]
    fn defaults_are_checked() {
        let zones = zones_from_tzdata(TZ);
        let ok = Defaults {
            tz: Some("Europe/Amsterdam".into()),
            lang: Some("en_US".into()),
            folders: [("movies".to_string(), "/srv/media/movies".to_string())].into(),
            ..Default::default()
        };
        assert!(ok.check(&zones).is_empty());
        let bad = Defaults {
            tz: Some("Mars/Olympus".into()),
            lang: Some("english".into()),
            folders: [("movies".to_string(), "media/../x".to_string())].into(),
            ..Default::default()
        };
        assert_eq!(bad.check(&zones).len(), 4);
    }

    #[test]
    fn defaults_round_trip_and_missing_fields_are_fine() {
        let d: Defaults = serde_json::from_str(r#"{"tz":"UTC","future":1}"#).unwrap();
        assert_eq!(d.tz.as_deref(), Some("UTC"));
        assert_eq!(d.puid, None);
    }
}
