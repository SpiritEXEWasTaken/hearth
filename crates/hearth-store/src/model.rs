//! The store entry format: `apps/<id>/app.yaml` in the store repository.
//!
//! Hearth reads entries leniently: unknown fields are ignored, so a catalog that uses a field
//! newer than this build still loads. The store's CI (`hearth-store lint`) is strict instead:
//! it rejects unknown fields with [`unknown_fields`], so a typo fails before publishing.
//! `schema/app.schema.json` in the store repo describes the same format for editors; this file
//! is the authority.

use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value;
use std::collections::BTreeMap;

/// Field names in `app.yaml` (as paths like `requirements.ram_mb` or `ports[0].port`) that this
/// build doesn't know. Empty when the text has only known fields. Empty values (null, `[]`, `{}`)
/// don't count, since the typed model drops them on the way back.
pub fn unknown_fields(text: &str) -> Result<Vec<String>, String> {
    let src: Value = serde_yaml_ng::from_str(text).map_err(|e| e.to_string())?;
    let entry: Entry = serde_yaml_ng::from_str(text).map_err(|e| e.to_string())?;
    let back = serde_yaml_ng::to_value(&entry).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    walk(&src, &back, "", &mut out);
    Ok(out)
}

fn walk(src: &Value, back: &Value, path: &str, out: &mut Vec<String>) {
    match (src, back) {
        (Value::Mapping(s), Value::Mapping(b)) => {
            for (k, v) in s {
                let key = match k {
                    Value::String(k) => k.clone(),
                    other => serde_yaml_ng::to_string(other)
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                };
                let here = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match b.get(k) {
                    Some(bv) => walk(v, bv, &here, out),
                    None if !is_empty(v) => out.push(here),
                    None => {}
                }
            }
        }
        (Value::Sequence(s), Value::Sequence(b)) => {
            for (i, (sv, bv)) in s.iter().zip(b.iter()).enumerate() {
                walk(sv, bv, &format!("{path}[{i}]"), out);
            }
        }
        _ => {}
    }
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Sequence(s) => s.is_empty(),
        Value::Mapping(m) => m.is_empty(),
        _ => false,
    }
}

/// Store categories. The store page shows them in this order.
pub const CATEGORIES: &[(&str, &str)] = &[
    ("media", "Media"),
    ("photos", "Photos"),
    ("files", "Files & sync"),
    ("home", "Smart home"),
    ("security", "Passwords & security"),
    ("network", "Network & DNS"),
    ("documents", "Documents"),
    ("ai", "AI"),
    ("gaming", "Gaming"),
    ("productivity", "Productivity"),
    ("monitoring", "Monitoring"),
    ("development", "Development"),
    ("downloads", "Downloads"),
    ("communication", "Communication"),
    ("other", "Other"),
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    /// Reverse-domain id, e.g. `org.jellyfin.jellyfin`. Never changes once published.
    pub id: String,
    pub name: String,
    /// One line, shown on store cards.
    pub summary: String,
    /// A few short paragraphs in plain text (blank line between paragraphs).
    pub description: String,
    pub category: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub upstream: Upstream,
    /// SPDX licence of the app itself.
    pub license: String,
    /// File in the entry folder (`icon.svg` or `icon.png`).
    pub icon: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub screenshots: Vec<Screenshot>,
    /// Default app name on this server (`jellyfin`); the user can change it.
    pub app_name: String,
    /// The app's web page, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<WebSpec>,
    pub requirements: Requirements,
    /// Shown before installing and on the app's page, e.g. "No movies, TV shows or music are
    /// provided."
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// Ports published on the host. Every published port in the compose file must be listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortSpec>,
    /// Values for `.env`: fixed values, generated secrets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvSpec>,
    /// Install menu.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<OptionSpec>,
    /// Folders under `${APP_DATA}` that Hearth creates before the first start, with their owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_dirs: Vec<DataDir>,
    /// Image tags that aren't a track (e.g. Immich's exact Postgres build), with the reason.
    /// Keys are image names without tag (`ghcr.io/immich-app/postgres`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pin_reasons: BTreeMap<String, String>,
    /// Container paths left out of backups (caches, thumbnails).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backup_exclude: Vec<String>,
    /// Things to know after installing, shown on the app's page (plain text lines).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after_install: Vec<String>,
    /// The app's own backup feature, if it has one (Home Assistant's Backups page, Immich's database
    /// dumps). Shown after an off-box backup, as a second copy made the app's own way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin_backup: Option<BuiltinBackup>,
    /// Companion apps offered at install time and later; each is its own store entry and is
    /// installed as its own app, linked to this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addons: Vec<AddonSpec>,
    /// Other images that are the same app (an older or third-party build), without tags. Used to
    /// recognise installed apps; never installed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_images: Vec<String>,
    /// Plain-language labels for settings on the Easy Config form, by variable name (`TZ`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, FieldSpec>,
    /// Guided setup: questions, first-run steps and a checklist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<crate::setup::Setup>,
    /// `compose` (default), `native` (a program in one Linux user's home) or `package` (a
    /// program from the system package manager, for the whole host).
    #[serde(default, skip_serializing_if = "EntryKind::is_compose")]
    pub kind: EntryKind,
    /// How a `native` entry installs, updates and is removed. Required when `kind: native`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeSpec>,
    /// How a `package` entry installs, updates and is removed. Required when `kind: package`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<PackageSpec>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    #[default]
    Compose,
    Native,
    Package,
}

impl EntryKind {
    pub fn is_compose(&self) -> bool {
        *self == EntryKind::Compose
    }

    /// A program Hearth installs without Docker (`native` or `package`).
    pub fn is_program(&self) -> bool {
        *self != EntryKind::Compose
    }
}

/// A program Hearth installs into a person's home (not a Docker app).
///
/// Everything a native entry runs is a typed [`Step`], never free shell text, so the store's CI
/// can check every address and the install plan can list exactly what will happen. Steps run as
/// the Linux user picked at install time (never root).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NativeSpec {
    /// Hosts the steps may contact. Every address in a step must be on one of them.
    pub hosts: Vec<String>,
    /// An address that must exist (CI requests it), e.g. the "latest version" file.
    pub check_url: String,
    /// How the download is checked, in plain words (shown before installing).
    pub integrity: Integrity,
    /// Commands the host must have (`curl`, `gpg`, `bash`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    pub install: Vec<Step>,
    /// Run by the app's Update button.
    pub update: Vec<Step>,
    /// A command that prints the installed version (first word is a path under the home folder).
    pub version: Vec<String>,
    /// Files and folders removed on uninstall, relative to the user's home and inside `.local/`.
    /// The user's own files and settings are never listed here.
    pub remove: Vec<String>,
    /// An optional program kept running as the user's service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<NativeService>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Integrity {
    pub method: IntegrityMethod,
    /// What is checked and against what, e.g. "SHA-256 of the program from a manifest signed with
    /// Anthropic's release key".
    pub text: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IntegrityMethod {
    /// A checksum from the same server as the download (catches damage, not a hacked server).
    Checksum,
    /// A signature checked against a key fingerprint written in the entry.
    Signature,
    /// A signed checksum list.
    Both,
}

/// One step. Addresses and arguments may use `{home}`, `{user}`, `{scratch}` (a temporary folder
/// that is deleted afterwards), `{os}` (`linux`), `{arch}` (`x64` or `arm64`) and the names given
/// by earlier `fetch_text` steps.
///
/// In YAML a step is a one-key map: `- fetch: {url: ..., name: ...}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Step {
    /// Download a short text, check it against `pattern` and keep it as a variable.
    FetchText { fetch_text: FetchText },
    /// Download a file into `{scratch}/<name>`.
    Fetch { fetch: Fetch },
    /// Check a detached OpenPGP signature of `{scratch}/<file>` with the key in `{scratch}/<key>`;
    /// fails unless the key has exactly this fingerprint (40 hex digits).
    GpgVerify { gpg_verify: GpgVerify },
    /// Check the SHA-256 of `file` (a path) against the string at `path` (dotted) in the JSON file
    /// `{scratch}/<manifest>`.
    Sha256Json { sha256_json: Sha256Json },
    /// Run a program (argument list, no shell) as the user, in `{scratch}`.
    Run { run: Run },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FetchText {
    pub url: String,
    pub var: String,
    pub pattern: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Fetch {
    pub url: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GpgVerify {
    pub key: String,
    pub fingerprint: String,
    pub file: String,
    pub sig: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Sha256Json {
    pub manifest: String,
    pub path: String,
    pub file: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Run {
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NativeService {
    /// Name on the install form ("Start a Remote Control server").
    pub title: String,
    pub description: String,
    /// The command (first word under the home folder).
    pub exec: Vec<String>,
    /// Ticked when the install form opens.
    #[serde(default)]
    pub default: bool,
}

/// A program installed with the system package manager (apt), for the whole host.
///
/// Everything a package entry runs is a typed [`PackageStep`], never free shell text, so the
/// store's CI can check every address and the install plan can list exactly what will happen.
/// The steps need root: they run through Hearth's helper as root, and only after the person
/// confirms the plan on the install form.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PackageSpec {
    /// The package the manager installs, updates and removes (`claude-desktop`).
    pub name: String,
    /// Hosts the steps may contact. Every address in a step must be on one of them.
    pub hosts: Vec<String>,
    /// An address that must exist (CI requests it), e.g. the repository's `Release` file.
    pub check_url: String,
    /// The systems the package is built for: `ID` from `/etc/os-release` and the oldest release
    /// that works. An empty list means any Debian-based system.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub distros: Vec<Distro>,
    /// How the package is checked, in plain words (apt checks the repository's own signature).
    pub integrity: Integrity,
    pub install: Vec<PackageStep>,
    pub update: Vec<PackageStep>,
    /// Run on uninstall: remove the package, then forget the repository it came from.
    pub remove: Vec<PackageStep>,
    /// A command that prints the installed version (`dpkg-query -W -f=${Version} <name>`).
    pub version: Vec<String>,
}

/// One system the package is built for: `ID` in `/etc/os-release` (`debian`, `ubuntu`) and the
/// oldest release that works (`12`, `22.04`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Distro {
    pub id: String,
    pub min_version: String,
}

/// One step of a `package` entry. In YAML a step is a one-key map: `- apt_install: {package: x}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum PackageStep {
    /// Download the repository's key, check its fingerprint and write it to
    /// `/usr/share/keyrings/<keyring>`.
    AptKey { apt_key: AptKey },
    /// Write `/etc/apt/sources.list.d/<file>` with one `deb` line for this repository.
    AptRepo { apt_repo: AptRepo },
    /// Refresh the package lists from the repository an `apt_repo` step wrote.
    AptUpdate { apt_update: AptUpdate },
    /// Install the package (and what it needs) with apt.
    AptInstall { apt_install: AptInstall },
    /// Remove the package, keeping its settings.
    AptRemove { apt_remove: AptRemove },
    /// Remove the repository file and its key from the host (uninstall).
    AptForget { apt_forget: AptForget },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AptKey {
    pub url: String,
    /// File name under `/usr/share/keyrings` (`claude-desktop-archive-keyring.asc`).
    pub keyring: String,
    /// The only fingerprint the key may have: 40 upper-case hex digits.
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AptRepo {
    /// File name under `/etc/apt/sources.list.d` (`claude-desktop.list`).
    pub file: String,
    /// The repository's base address, without a suite (`https://downloads.claude.ai/claude-desktop/apt/stable`).
    pub url: String,
    pub suite: String,
    pub components: Vec<String>,
    /// The key file an earlier `apt_key` step writes; the line points at it with `signed-by=`.
    pub keyring: String,
    /// CPU architectures the repository publishes (`amd64`, `arm64`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub architectures: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AptUpdate {
    /// The repository file this refresh covers, from an earlier `apt_repo` step.
    pub repo: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AptInstall {
    pub package: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AptRemove {
    pub package: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AptForget {
    /// The repository file an `apt_repo` step wrote.
    pub file: String,
    /// The key an `apt_key` step wrote.
    pub keyring: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AddonSpec {
    /// The add-on's store entry id.
    pub entry: String,
    /// Shown next to the checkbox ("For Matter devices").
    pub reason: String,
    /// Ticked when the install form opens.
    #[serde(default)]
    pub default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BuiltinBackup {
    /// Plain-text steps, in order.
    pub steps: Vec<String>,
    /// The app's own page about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FieldSpec {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Upstream {
    pub website: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Screenshot {
    /// File in the entry folder (`screenshots/1.webp`).
    pub file: String,
    pub caption: String,
    /// Where it came from: `own` (taken by the store maintainers) or the upstream URL.
    pub source: String,
    /// Licence of the image when it came from upstream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum HttpsNeed {
    /// Works fine over plain HTTP on the home network.
    #[default]
    No,
    /// Some features (camera, microphone, install as an app, notifications) need HTTPS.
    Recommended,
    /// The app (or its phone apps) won't work without HTTPS.
    Required,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WebSpec {
    pub service: String,
    /// The `ports` entry (by its env variable) that serves the web page. Omit for host networking,
    /// where `port` is the fixed port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default = "slash")]
    pub path: String,
    /// Readiness URL path used by the health gate (defaults to `path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    #[serde(default)]
    pub https: HttpsNeed,
    /// Show a tile on the dashboard (false for API-only apps such as Ollama).
    #[serde(default = "yes")]
    pub dashboard: bool,
}

fn slash() -> String {
    "/".into()
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum GpuUse {
    /// The app doesn't use a GPU.
    #[default]
    None,
    /// Can use one (faster), works without.
    Optional,
    /// Works without, but slowly.
    Recommended,
    /// Won't work without.
    Required,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Requirements {
    /// RAM the app needs to run at all (all its containers, MB).
    pub ram_mb: u64,
    /// RAM for comfortable use (MB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_recommended_mb: Option<u64>,
    /// A typical size of the app's own data (database, config, caches; not your media), MB.
    pub data_mb: u64,
    /// CPU architectures every image supports (`amd64`, `arm64`, `arm`). CI checks the registry.
    pub architectures: Vec<String>,
    #[serde(default)]
    pub gpu: GpuUse,
    /// Uses host networking (sees the LAN directly: discovery, mDNS).
    #[serde(default)]
    pub host_network: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Tcp,
    Udp,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PortSpec {
    /// The `.env` variable the compose file uses for the host port (`WEB_PORT`). Omit for host
    /// networking, where the port is fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// Default host port.
    pub port: u16,
    #[serde(default)]
    pub protocol: Protocol,
    /// What it's for, in words ("Web page", "DNS").
    pub label: String,
    /// Can another host port be used if this one is taken? (No for DNS: devices expect 53.)
    #[serde(default = "yes")]
    pub movable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnvSpec {
    /// A fixed value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Generate a random value at install: `password` (24 letters/digits), `hex32` (64 hex chars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generate: Option<String>,
    /// Show this value to the user once after installing, with this label (e.g. an admin password).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_as: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OptionKind {
    /// Pick one of `choices`.
    Choice,
    /// GPU acceleration: like `choice`, but choices with `needs` are only offered when the host
    /// has that hardware, and `auto` picks the best one found.
    Gpu,
    /// On/off.
    Switch,
    /// A folder on the host, stored in `env`.
    Folder,
    /// A line of text, stored in `env`.
    Text,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OptionSpec {
    pub id: String,
    pub kind: OptionKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Choice/gpu: a choice id (`auto` for gpu). Switch: `true`/`false`. Folder/text: the value.
    pub default: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Choice>,
    /// Switch: what "on" and "off" do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<Effect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off: Option<Effect>,
    /// Folder/text: the `.env` variable that gets the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Choice {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Hardware this choice needs: `dri` (Intel/AMD GPU), `nvidia`, `amd` (AMD GPU, ROCm),
    /// `intel` (Intel GPU).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<String>,
    #[serde(flatten)]
    pub effect: Effect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Effect {
    /// Variant overlays (`variants/<name>.yaml`) merged onto the base compose, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
    /// `.env` values set by this choice.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DataDir {
    /// Path below `${APP_DATA}` (`config`, `library`).
    pub path: String,
    /// Owner: `root` or `user` (the PUID/PGID user apps run as).
    #[serde(default = "root")]
    pub owner: String,
}

fn root() -> String {
    "root".into()
}

impl Entry {
    pub fn category_name(&self) -> &str {
        CATEGORIES
            .iter()
            .find(|(id, _)| *id == self.category)
            .map(|(_, n)| *n)
            .unwrap_or("Other")
    }

    pub fn option(&self, id: &str) -> Option<&OptionSpec> {
        self.options.iter().find(|o| o.id == id)
    }

    /// Every variant name used by any option.
    pub fn variant_names(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for o in &self.options {
            let effects = o
                .choices
                .iter()
                .map(|c| &c.effect)
                .chain(o.on.iter())
                .chain(o.off.iter());
            for e in effects {
                for name in &e.variants {
                    if !v.contains(name) {
                        v.push(name.clone());
                    }
                }
            }
        }
        v
    }
}

/// Is this a valid entry id? Reverse-domain: lowercase letters, digits, `-`, at least two dots
/// separated parts.
pub fn valid_id(id: &str) -> bool {
    let parts: Vec<&str> = id.split('.').collect();
    parts.len() >= 2
        && id.len() <= 100
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && !p.starts_with('-')
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ENTRY: &str = r#"
id: org.example.app
name: Example
summary: s
description: d
category: media
upstream: {website: "https://e.org", source: "https://github.com/e/e"}
license: MIT
icon: icon.svg
app_name: example
requirements: {ram_mb: 100, data_mb: 10, architectures: [amd64]}
env:
  FIXED: {value: "1"}
"#;

    #[test]
    fn known_fields_pass() {
        assert_eq!(unknown_fields(ENTRY), Ok(vec![]));
    }

    #[test]
    fn unknown_fields_are_reported_by_path_but_still_parse() {
        let text = format!(
            "{}future_field: 1\n",
            ENTRY.replace("architectures: [amd64]}", "architectures: [amd64], gpu_hint: x}")
        );
        let found = unknown_fields(&text).unwrap();
        assert_eq!(
            found,
            vec!["requirements.gpu_hint".to_string(), "future_field".to_string()]
        );
        // Hearth's own read still works with the unknown fields present.
        let entry: Entry = serde_yaml_ng::from_str(&text).unwrap();
        assert_eq!(entry.id, "org.example.app");
    }

    #[test]
    fn empty_values_are_not_unknown() {
        let text = format!("{ENTRY}tags: []\nnotice: ~\n");
        assert_eq!(unknown_fields(&text), Ok(vec![]));
    }
}
