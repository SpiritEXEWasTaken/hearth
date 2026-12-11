//! The daemon ↔ helper protocol.
//!
//! The helper runs as root and accepts only these typed operations, as one JSON object per line.
//! There is no "run this command" or raw Docker API passthrough: every operation is listed here,
//! and arguments are validated by the helper before use.

use crate::model::DockerEndpoint;
use serde::{Deserialize, Serialize};

/// Maximum log lines a single request may ask for.
pub const MAX_LOG_TAIL: u32 = 10_000;
/// Maximum bytes of log output returned by one request.
pub const MAX_LOG_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Ping,
    /// Docker endpoints that exist on this host (root daemon, rootless sockets under /run/user).
    ListEndpoints,
    /// `GET /containers/json?all=true`
    ListContainers {
        endpoint: DockerEndpoint,
    },
    /// `GET /containers/{id}/json`
    InspectContainer {
        endpoint: DockerEndpoint,
        id: String,
    },
    /// `GET /images/{id}/json`
    InspectImage {
        endpoint: DockerEndpoint,
        id: String,
    },
    /// `GET /containers/{id}/logs`, demultiplexed into lines.
    ContainerLogs {
        endpoint: DockerEndpoint,
        id: String,
        tail: u32,
        /// Unix seconds; only lines after this time.
        since: Option<i64>,
    },
    /// Names of CasaOS apps (directories under /var/lib/casaos/apps).
    ListCasaosApps,
    /// The CasaOS app's compose file, verbatim. The daemon redacts secrets before showing it to anyone.
    ReadCasaosApp {
        name: String,
    },

    // ----- Hearth-managed apps (root Docker, files under /var/lib/hearth/apps/<app>) -----
    /// Names of Hearth apps.
    ListHearthApps,
    /// `compose.yaml` and (if asked) `.env` of a Hearth app.
    ReadAppFiles {
        app: String,
        include_env: bool,
    },
    /// Writes `compose.yaml` and `.env` atomically and records a history revision.
    /// Returns the new revision number.
    WriteAppFiles {
        app: String,
        compose: String,
        env: String,
        message: String,
        actor: String,
    },
    /// Revision list (no file contents).
    ListHistory {
        app: String,
    },
    /// One revision's files.
    ReadRevision {
        app: String,
        revision: u32,
    },
    /// Moves the app directory to /var/lib/hearth/removed/<app>-<time> (nothing is deleted).
    RemoveAppDir {
        app: String,
    },
    /// Moves a compose app's folder, backups and Hearth data folder to a new name. The app's
    /// containers must be removed first. Nothing is moved unless every destination is free.
    RenameApp {
        from: String,
        to: String,
    },
    /// Read-only: service units of the system, or of one user.
    ListUnits {
        user: Option<String>,
    },
    /// Runs `docker compose` for a Hearth app. Streams progress lines.
    Compose {
        app: String,
        action: ComposeAction,
        /// Limit to these services (empty: all).
        services: Vec<String>,
    },
    /// `docker compose config --format json`: the fully resolved project.
    ComposeConfig {
        app: String,
    },
    /// Validates compose text (with its .env) without writing anything: `docker compose config -q`.
    ValidateCompose {
        app: String,
        compose: String,
        env: String,
    },
    /// `POST /images/{source}/tag`
    TagImage {
        source: String,
        repo: String,
        tag: String,
    },
    /// `DELETE /images/{name}` (untag; the image is removed when nothing else uses it).
    RemoveImage {
        name: String,
    },
    /// `GET /images/json` (root Docker).
    ListImages,
    /// Deletes data on uninstall: the project's named volumes, and bind sources under the
    /// Hearth data root. Other paths are reported, never deleted.
    DeleteAppData {
        app: String,
        volumes: Vec<String>,
        paths: Vec<String>,
    },
    /// Read-only facts for store installs: which of `paths` exist (`dir`, `file` or `missing`),
    /// free space where Docker keeps images, and whether Docker has the Nvidia runtime.
    HostFacts {
        paths: Vec<String>,
    },
    /// Read-only: the folders (names only) inside one folder, for the folder picker.
    ListFolders {
        path: String,
    },
    /// Creates the app's data folder (`<data root>/<app>`) and the given folders below it
    /// (relative paths only), owned by root or by `uid:gid`. Existing folders are left alone.
    /// Answers `{"root": "<data root>/<app>"}`.
    PrepareAppData {
        app: String,
        dirs: Vec<DataDirRequest>,
        uid: u32,
        gid: u32,
    },
    /// Writes a backup archive of the app (files, named volumes, bind-mounted data).
    CreateBackup {
        app: String,
        /// Container paths to leave out (e.g. a media library).
        exclude_targets: Vec<String>,
        /// Host paths to leave out, matched by prefix (e.g. `/DATA/Media`).
        #[serde(default)]
        exclude_host_prefixes: Vec<String>,
    },
    ListBackups {
        app: String,
    },
    /// Restores data and files from a backup archive (the app must be stopped).
    RestoreBackup {
        app: String,
        file: String,
    },
    /// Deletes old backups beyond `keep`.
    PruneBackups {
        app: String,
        keep: u32,
    },
    /// Migration: archives /var/lib/casaos, /etc/casaos, the CasaOS unit files and the settings of
    /// every container and image (as JSON) into /var/backups/hearth/casaos/.
    BackupCasaos,
    /// `pg_dumpall` of a Postgres service of a compose project (any app, CasaOS or Hearth),
    /// streamed into /var/backups/hearth/<app>/<app>-<service>-db-<time>.sql.gz.
    DumpPostgres {
        app: String,
        service: String,
    },
    /// Off-box backups: writes (or replaces) the root-only environment file of a target
    /// (`RESTIC_PASSWORD`, and for B2 `B2_ACCOUNT_ID` / `B2_ACCOUNT_KEY`).
    OffboxWriteSecret {
        target: String,
        values: Vec<(String, String)>,
    },
    /// Off-box backups: removes a target's secret file (the remote repository is kept).
    OffboxDropSecret {
        target: String,
    },
    /// Off-box backups: finds restic at a fixed path and answers `{"path","version"}`.
    OffboxResticVersion,
    /// Off-box backups: `restic init` (an existing repository counts as done).
    OffboxInit {
        target: String,
        repo: String,
    },
    /// Off-box backups: uploads one local backup archive with `restic backup --stdin`.
    OffboxBackup {
        target: String,
        repo: String,
        app: String,
        /// A backup file name as returned by `ListBackups`.
        file: String,
    },
    /// Off-box backups: lists snapshots (`restic snapshots --json`).
    OffboxSnapshots {
        target: String,
        repo: String,
    },
    /// Off-box backups: restores one archive out of a snapshot into the app's backup folder
    /// and answers `{"file"}` (the new local backup name, ready for `RestoreBackup`).
    OffboxRestore {
        target: String,
        repo: String,
        app: String,
        snapshot: String,
        /// The original backup file name, from the snapshot's `hearth-file:` tag.
        file: String,
    },
    /// Off-box backups: deletes one snapshot and frees its space (`restic forget <id> --prune`).
    OffboxForget {
        target: String,
        repo: String,
        /// A full or short snapshot id (never `latest`).
        snapshot: String,
    },
    /// Off-box backups: the bytes an app's backup would include, with the excluded paths.
    OffboxScan {
        app: String,
        /// Host paths left out (prefix match), e.g. media libraries.
        exclude_host_prefixes: Vec<String>,
    },
    /// Hands an app back to CasaOS: `casaos-cli app-management install -f <CasaOS's own file>`
    /// (the app's containers must be removed first). CasaOS creates them asynchronously; the
    /// daemon waits and checks.
    CasaosApply {
        app: String,
    },

    // ----- M5: HTTPS -----
    /// Certificates for this machine's Tailscale names (from tailscaled's LocalAPI, which only
    /// root or the Tailscale operator may use). Empty when Tailscale isn't running or has no
    /// HTTPS certificates enabled.
    TailscaleCerts,
    /// Lets Home Assistant accept requests through Hearth's HTTPS proxy: adds `http:
    /// use_x_forwarded_for` and `trusted_proxies` to the app's configuration.yaml (backup kept next
    /// to it), only when the file has no `http:` section yet. Hearth apps only.
    HaTrustProxy {
        app: String,
        dry_run: bool,
    },

    // ----- M4: system updates (package manager, Flatpak) -----
    /// Distro, package backends and whether a reboot is needed.
    SystemInfo,
    /// Available updates from every backend. With `refresh`, the package lists are downloaded
    /// first (apt update / dnf makecache / Flatpak summaries); this can take a minute.
    SystemUpdates {
        refresh: bool,
    },
    /// Installs updates. `ids` are `SystemUpdate::id`s from the current list; empty means all
    /// (or all security updates with `security_only`). Streams progress lines.
    SystemUpgrade {
        ids: Vec<String>,
        security_only: bool,
    },

    // ----- M4b: packages -----
    /// Searches package names. `backend`: `native` (the distro's packages), `flatpak`, or
    /// `all`.
    PackageSearch {
        terms: Vec<String>,
        backend: String,
    },
    /// Details of one package.
    PackageInfo {
        name: String,
        backend: String,
    },
    /// Installs or removes packages. With `simulate`, nothing changes and the result is a
    /// `PackagePlan`; otherwise progress is streamed and the result is a `PackageResult`.
    PackageChange {
        action: PackageAction,
        names: Vec<String>,
        backend: String,
        simulate: bool,
    },

    // ----- M4c: service, native, link and package apps -----
    /// `app.yaml` of every app that has one: `[[id, yaml], …]`.
    ListAppDefinitions,
    /// Writes `app.yaml` (with a history revision). Returns the revision number.
    WriteAppDefinition {
        app: String,
        yaml: String,
        message: String,
        actor: String,
    },
    /// State of a system unit, or of a user's unit when `user` is set.
    UnitStatus {
        unit: String,
        user: Option<String>,
    },
    UnitAction {
        unit: String,
        user: Option<String>,
        action: UnitAction,
    },
    /// Recent journal lines of a unit.
    UnitLogs {
        unit: String,
        user: Option<String>,
        tail: u32,
        /// Unix seconds; only lines after this time.
        since: Option<i64>,
    },
    /// Writes `hearth-native-<app>.service` under /var/lib/hearth/units and links it into
    /// systemd (not started). The daemon renders the unit text.
    InstallNativeUnit {
        app: String,
        unit_text: String,
    },
    /// Stops, disables and unlinks a native app's unit (the file is kept with the app folder).
    RemoveNativeUnit {
        app: String,
    },

    // ----- Store native entries: a program installed into one person's home folder -----
    /// Runs a native entry's typed steps (`kind: native`) as `user`, in Hearth's own scratch
    /// folder. The helper checks every address, program, file name and fingerprint itself:
    /// nothing runs as root, nothing outside `hosts` is contacted, and the user's files are
    /// only touched by the steps the entry lists. Streams progress lines.
    NativeInstall {
        app: String,
        user: String,
        /// Hosts the steps may contact (every address must be on one of them).
        hosts: Vec<String>,
        steps: Vec<NativeStep>,
    },
    /// Removes the files and folders a native entry owns (`remove` paths), inside the user's
    /// home folder and only below `.local/`. Missing paths are not an error.
    NativeRemovePaths {
        user: String,
        paths: Vec<String>,
    },
    /// Read-only: which of `commands` this user can run (a fixed program, or found in its PATH).
    NativeCheckTools {
        user: String,
        commands: Vec<String>,
    },
    /// Read-only: runs a native app's version command as its user. Answers `{"version"}` (the
    /// first line it printed) or `{"version": null}` when it printed nothing.
    NativeVersion {
        user: String,
        argv: Vec<String>,
    },
    /// Read-only: real Linux users (uid 1000 and up) with a home folder, for the install form.
    ListUsers,

    // ----- Store package entries: a program installed with the system package manager -----
    /// Runs a `kind: package` entry's typed steps as root. This is the only request that writes
    /// outside Hearth's own folders: the apt files a package entry names
    /// (`/etc/apt/sources.list.d/<name>.list`, `/usr/share/keyrings/<name>.asc`) and what apt does
    /// to `/usr`. The helper checks every address, file name and fingerprint again before it
    /// runs anything, and it only ever does what the steps say: no shell text. Streams progress
    /// lines.
    PackageEntryRun {
        app: String,
        /// Hosts the steps may contact (every address must be on one of them).
        hosts: Vec<String>,
        steps: Vec<PackageStepDef>,
    },
    /// Read-only: the installed version of a package (`dpkg-query`), or none.
    PackageEntryVersion {
        package: String,
    },
}

/// One step of a native entry (the store's `kind: native` entries).
///
/// Addresses and arguments may use `{home}`, `{user}`, `{scratch}`, `{os}`, `{arch}` and the
/// names of earlier `fetch_text` steps; the helper fills them in and re-checks the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum NativeStep {
    /// Download a short text, check it against an anchored pattern, keep it as `var`.
    FetchText {
        url: String,
        var: String,
        pattern: String,
    },
    /// Download a file into `{scratch}/<name>`.
    Fetch { url: String, name: String },
    /// Check a detached OpenPGP signature of `{scratch}/<file>` with the key in
    /// `{scratch}/<key>`; the key must have exactly `fingerprint` (40 upper-case hex digits).
    GpgVerify {
        key: String,
        fingerprint: String,
        file: String,
        sig: String,
    },
    /// Compare the SHA-256 of `{scratch}/<file>` with the string at `path` (dotted) in the JSON
    /// file `{scratch}/<manifest>`.
    Sha256Json {
        manifest: String,
        path: String,
        file: String,
    },
    /// Run a program (an argument list, no shell) as the user, inside `{scratch}`.
    Run { argv: Vec<String> },
}

/// One step of a `kind: package` entry (a program from the system package manager).
///
/// Every step is a fixed operation with checked arguments: there is no shell and no free command
/// text, so the helper can say exactly what an entry does to the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum PackageStepDef {
    /// Download the repository key, check its fingerprint, and write it to
    /// `/usr/share/keyrings/<keyring>`.
    AptKey {
        url: String,
        keyring: String,
        fingerprint: String,
    },
    /// Write `/etc/apt/sources.list.d/<file>`: one `deb` line for this repository, signed by the
    /// key the raw `keyring` holds.
    AptRepo {
        file: String,
        url: String,
        suite: String,
        components: Vec<String>,
        keyring: String,
        architectures: Vec<String>,
    },
    /// `apt-get update` for the repository an `apt_repo` step wrote.
    AptUpdate { repo: String },
    /// `apt-get install` of the package, with its dependencies and recommends.
    AptInstall { package: String },
    /// `apt-get remove` of the package, keeping its settings.
    AptRemove { package: String },
    /// Remove the repository file and its key from the host.
    AptForget { file: String, keyring: String },
}

/// The folder package entries write their key into (as root).
pub const APT_KEYRING_DIR: &str = "/usr/share/keyrings";
/// The folder package entries write their repository file into (as root).
pub const APT_LIST_DIR: &str = "/etc/apt/sources.list.d";
/// Most steps one package entry may have, in each list.
pub const PACKAGE_MAX_STEPS: usize = 20;

/// A file name a package entry may write in the apt folders: plain, no folder, no `..`, and with
/// the ending that folder uses (`.list` for the repository file, `.asc` or `.gpg` for the key).
pub fn is_valid_apt_file(n: &str, endings: &[&str]) -> bool {
    !n.is_empty()
        && n.len() <= 100
        && !n.starts_with('.')
        && !n.contains("..")
        && endings.iter().any(|e| n.ends_with(e) && n.len() > e.len())
        && n.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))
}

/// An apt distribution, suite or component word: letters, digits and `._+-~/`, no spaces and no
/// leading `-` (so it can never be read as an apt option).
pub fn is_valid_apt_word(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-~/:".contains(c))
}

/// Most steps one native entry may have.
pub const NATIVE_MAX_STEPS: usize = 40;
/// Most hosts a native entry may list.
pub const NATIVE_MAX_HOSTS: usize = 8;
/// Programs a `run` step may start by bare name (the rest must be a path in the home folder).
pub const NATIVE_RUN_PROGRAMS: &[&str] = &["bash", "sh", "tar", "unzip", "uv", "pipx", "python3", "npm"];
/// Commands a native entry may say the host needs.
pub const NATIVE_NEEDS: &[&str] = &[
    "curl", "gpg", "bash", "tar", "unzip", "python3", "git", "tmux", "npm", "bzip2",
];
/// Largest file a `fetch` step may download (the installer, a manifest, a signature).
pub const NATIVE_MAX_FETCH_BYTES: u64 = 256 * 1024 * 1024;
/// Largest text a `fetch_text` step may download.
pub const NATIVE_MAX_TEXT_BYTES: usize = 64 * 1024;

/// A host name an entry may list: lowercase letters, digits, `-` and `.`, at least one dot.
pub fn is_valid_native_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.contains('.')
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// The host of an `https://` address; `None` for anything else (a port, user info, http).
pub fn https_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty() && !host.contains('@') && !host.contains(':'))
        .then_some(host)
        .filter(|h| is_valid_native_host(h))
}

/// A plain file name inside the scratch folder: no folders, no `..`, no leading dot.
pub fn is_valid_native_file_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 100
        && !n.starts_with('.')
        && !n.contains("..")
        && n.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))
}

/// A variable name from `fetch_text`: lowercase letters and `_` (never one of the built-ins).
pub fn is_valid_native_var(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && !["home", "user", "scratch", "os", "arch"].contains(&v)
        && v.chars().all(|c| c.is_ascii_lowercase() || c == '_')
}

/// An OpenPGP key fingerprint: 40 upper-case hex digits.
pub fn is_valid_fingerprint(s: &str) -> bool {
    s.len() == 40
        && s.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
}

/// A `remove` path: relative, at least two parts deep, inside `.local/`, no `..`.
pub fn is_valid_native_remove_path(p: &str) -> bool {
    let parts: Vec<&str> = p.split('/').collect();
    !p.is_empty()
        && p.len() <= 200
        && parts.len() >= 3
        && parts[0] == ".local"
        && p.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-+@".contains(c))
        })
}

/// A program a `run` step (or a version command) may start by bare name. A path is only
/// allowed when it is inside the user's home folder or the scratch folder: the helper checks
/// that separately, since only it knows the home folder.
pub fn is_allowed_native_program(argv0: &str) -> bool {
    NATIVE_RUN_PROGRAMS.contains(&argv0)
}

/// A path a `run` step may start instead of a known program name: absolute, no `..`, plain
/// characters, and inside `home` or `scratch`.
pub fn is_native_program_path(argv0: &str, home: &str, scratch: &str) -> bool {
    argv0.starts_with('/')
        && !argv0.contains("..")
        && argv0.len() <= 300
        && argv0
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+@".contains(c))
        && [home, scratch]
            .iter()
            .any(|root| !root.is_empty() && argv0.starts_with(&format!("{root}/")))
}

/// What to do with a systemd unit. Start and stop also enable and disable it, so a stopped
/// app stays stopped after a reboot (the same rule as compose apps).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitAction {
    Start,
    Stop,
    Restart,
}

/// A systemd unit name: letters, digits and `@._:-`, ending in `.service` (or another unit
/// type), never starting with `-`.
pub fn is_valid_unit_name(s: &str) -> bool {
    let types = [".service", ".socket", ".timer", ".target", ".mount", ".path"];
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with('-')
        && types.iter().any(|t| s.ends_with(t) && s.len() > t.len())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "@._:-\\".contains(c))
}

/// A Linux user name (as Hearth accepts it).
pub fn is_valid_user_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && !s.starts_with('-')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageAction {
    Install,
    Remove,
}

impl PackageAction {
    pub fn as_str(self) -> &'static str {
        match self {
            PackageAction::Install => "install",
            PackageAction::Remove => "remove",
        }
    }
}

/// A package name or Flatpak app id Hearth passes to a package manager: letters, digits and
/// `._+-:@/`, never starting with `-`.
pub fn is_valid_package_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-:@/".contains(c))
}

/// What `docker compose` should do. Each maps to one fixed command line in the helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ComposeAction {
    Pull,
    /// `up -d --pull missing`; with `no_start`, `up --no-start` (create only). `no_deps` adds
    /// `--no-deps`.
    Up {
        no_start: bool,
        no_deps: bool,
        force_recreate: bool,
    },
    Start,
    Stop,
    Restart,
    /// `down`; never removes volumes unless `volumes` is true.
    Down {
        volumes: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response {
    Ok {
        data: serde_json::Value,
    },
    Err {
        message: String,
    },
    /// A progress line from a long operation; more messages follow until `Ok` or `Err`.
    Progress {
        line: String,
    },
}

/// One saved revision of an app's files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Revision {
    pub revision: u32,
    pub time: i64,
    pub actor: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// `app.yaml`, for service/native/link/package apps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupInfo {
    pub file: String,
    pub size_bytes: u64,
    pub created_at: i64,
}

/// Data of a `ContainerLogs` response.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Logs {
    pub lines: Vec<LogRecord>,
    /// True when output was cut at `MAX_LOG_BYTES`.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogRecord {
    pub stream: String,
    pub line: String,
}

/// Validates a Docker object id or name: letters, digits, `_`, `.`, `-`, and `:`/`/`/`@` for image
/// references. Rejects anything that could change the request path.
pub fn is_valid_docker_ref(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 512
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-:/@".contains(c))
}

/// Validates a Hearth app name: it becomes the compose project name and a directory name,
/// so lowercase letters, digits, `-` and `_`, starting with a letter or digit.
pub fn is_valid_hearth_app_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Validates a compose service name.
pub fn is_valid_service_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// Validates an off-box target id (it becomes a file name).
pub fn is_valid_offbox_target(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Validates a restic repository: an absolute local path (no `..`) or `b2:<bucket>[:<prefix>]`.
pub fn is_valid_offbox_repo(s: &str) -> bool {
    if s.len() < 2 || s.len() > 1000 || s.chars().any(|c| c.is_control()) {
        return false;
    }
    if let Some(rest) = s.strip_prefix("b2:") {
        let (bucket, prefix) = rest.split_once(':').unwrap_or((rest, ""));
        let bucket_ok =
            (6..=63).contains(&bucket.len()) && bucket.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        let prefix_ok = prefix.len() <= 200
            && !prefix.contains("..")
            && prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-/:".contains(c));
        return bucket_ok && prefix_ok;
    }
    s.starts_with('/')
        && !s.contains("..")
        && !s.ends_with('/')
        && s.chars().all(|c| !c.is_control() && c != '\n')
}

/// Validates a restic snapshot id: a full or short hex id, or `latest`.
pub fn is_valid_restic_snapshot(s: &str) -> bool {
    s == "latest" || ((8..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Validates a backup file name (as returned by `ListBackups`).
pub fn is_valid_backup_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with('.')
        && s.ends_with(".tar.gz")
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// Validates a CasaOS app (directory) name.
pub fn is_valid_app_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_and_user_names() {
        assert!(is_valid_unit_name("smbd.service"));
        assert!(is_valid_unit_name("devmon@devmon.service"));
        assert!(is_valid_unit_name("claude-remote-control.service"));
        assert!(!is_valid_unit_name("smbd"));
        assert!(!is_valid_unit_name(".service"));
        assert!(!is_valid_unit_name("--now.service"));
        assert!(!is_valid_unit_name("a b.service"));
        assert!(is_valid_user_name("jarvis"));
        assert!(!is_valid_user_name("-root"));
        assert!(!is_valid_user_name("ja rvis"));
    }

    #[test]
    fn package_names() {
        assert!(is_valid_package_name("vim"));
        assert!(is_valid_package_name("libstdc++6"));
        assert!(is_valid_package_name("org.mozilla.firefox"));
        assert!(is_valid_package_name("python3.13:amd64"));
        assert!(!is_valid_package_name("--noconfirm"));
        assert!(!is_valid_package_name("vim; rm -rf /"));
        assert!(!is_valid_package_name(""));
    }

    #[test]
    fn request_wire_format_is_tagged() {
        let r = Request::InspectContainer {
            endpoint: DockerEndpoint::Rootless { uid: 1000 },
            id: "jellyfin".into(),
        };
        let s = serde_json::to_string(&r).unwrap_or_default();
        assert_eq!(
            s,
            r#"{"op":"inspect_container","endpoint":{"kind":"rootless","uid":1000},"id":"jellyfin"}"#
        );
    }

    #[test]
    fn docker_ref_validation() {
        assert!(is_valid_docker_ref("jellyfin"));
        assert!(is_valid_docker_ref("sha256:abc123"));
        assert!(is_valid_docker_ref("ghcr.io/immich-app/immich-server:v3"));
        assert!(!is_valid_docker_ref(""));
        assert!(!is_valid_docker_ref("../../etc"));
        assert!(!is_valid_docker_ref("a?all=1"));
        assert!(!is_valid_docker_ref("a b"));
        assert!(!is_valid_docker_ref("a#b"));
    }

    #[test]
    fn app_name_validation() {
        assert!(is_valid_app_name("affectionate_romain"));
        assert!(is_valid_app_name("big-bear-playit"));
        assert!(!is_valid_app_name("../etc"));
        assert!(!is_valid_app_name("a/b"));
        assert!(!is_valid_app_name(".hidden"));
        assert!(!is_valid_app_name(""));
    }

    #[test]
    fn offbox_targets() {
        assert!(is_valid_offbox_target("external"));
        assert!(is_valid_offbox_target("b2-cloud"));
        assert!(!is_valid_offbox_target("../etc"));
        assert!(!is_valid_offbox_target("External"));
        assert!(!is_valid_offbox_target("a b"));
        assert!(!is_valid_offbox_target(""));
    }

    #[test]
    fn offbox_repositories() {
        assert!(is_valid_offbox_repo("/mnt/usb/hearth"));
        assert!(is_valid_offbox_repo("b2:hearth-backups"));
        assert!(is_valid_offbox_repo("b2:hearth-backups:jarvis/snapshots"));
        // Local paths must be absolute and can't climb out.
        assert!(!is_valid_offbox_repo("relative/path"));
        assert!(!is_valid_offbox_repo("/mnt/usb/../etc"));
        assert!(!is_valid_offbox_repo("/mnt/usb/"));
        // B2 bucket names are bucketed by the provider's rules.
        assert!(!is_valid_offbox_repo("b2:ab"));
        assert!(!is_valid_offbox_repo("b2:has_underscore"));
        assert!(!is_valid_offbox_repo("b2:hearth-backups:../x"));
        assert!(!is_valid_offbox_repo("s3:bucket"));
    }

    #[test]
    fn native_hosts_and_addresses() {
        assert!(is_valid_native_host("downloads.claude.ai"));
        assert!(!is_valid_native_host("localhost"));
        assert!(!is_valid_native_host("-bad.com"));
        assert!(!is_valid_native_host("a..b"));
        assert_eq!(
            https_host("https://downloads.claude.ai/claude-code-releases/latest"),
            Some("downloads.claude.ai")
        );
        assert_eq!(https_host("http://downloads.claude.ai/x"), None);
        assert_eq!(https_host("https://user@downloads.claude.ai/x"), None);
        assert_eq!(https_host("https://downloads.claude.ai:8443/x"), None);
        assert_eq!(https_host("https://a.com/../../etc"), Some("a.com"));
    }

    #[test]
    fn native_steps_validate() {
        assert!(is_valid_native_file_name("manifest.json.sig"));
        assert!(is_valid_native_file_name("claude-key.asc"));
        assert!(!is_valid_native_file_name(".hidden"));
        assert!(!is_valid_native_file_name("../x"));
        assert!(!is_valid_native_file_name("a/b"));
        assert!(is_valid_native_var("version"));
        assert!(!is_valid_native_var("home"));
        assert!(!is_valid_native_var("Version"));
        assert!(is_valid_fingerprint("31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE"));
        assert!(!is_valid_fingerprint("31ddde24ddfab679f42d7bd2baa929ff1a7ecace"));
        assert!(!is_valid_fingerprint("31DDDE24"));
        assert!(is_allowed_native_program("bash"));
        assert!(!is_allowed_native_program("curl"));
        assert!(!is_allowed_native_program("/bin/sh"));
        assert!(!is_allowed_native_program("/home/a/.local/bin/claude"));
        // A path is only allowed inside the user's home or the scratch folder.
        assert!(is_native_program_path(
            "/home/a/.local/bin/claude",
            "/home/a",
            "/var/lib/hearth/native-scratch/x"
        ));
        assert!(is_native_program_path(
            "/var/lib/hearth/native-scratch/x/install.sh",
            "/home/a",
            "/var/lib/hearth/native-scratch/x"
        ));
        assert!(!is_native_program_path(
            "/home/a/../../etc/passwd",
            "/home/a",
            "/var/lib/hearth/native-scratch/x"
        ));
        assert!(!is_native_program_path(
            "/bin/sh",
            "/home/a",
            "/var/lib/hearth/native-scratch/x"
        ));
    }

    #[test]
    fn native_remove_paths_stay_in_local() {
        assert!(is_valid_native_remove_path(".local/bin/claude"));
        assert!(is_valid_native_remove_path(".local/share/claude"));
        assert!(!is_valid_native_remove_path(".claude/settings.json"));
        assert!(!is_valid_native_remove_path(".local"));
        assert!(!is_valid_native_remove_path(".local/../.ssh"));
        assert!(!is_valid_native_remove_path("/etc/passwd"));
        assert!(!is_valid_native_remove_path(""));
    }

    #[test]
    fn offbox_snapshots() {
        assert!(is_valid_restic_snapshot("latest"));
        assert!(is_valid_restic_snapshot("0123abcd"));
        assert!(is_valid_restic_snapshot(&"a".repeat(64)));
        assert!(!is_valid_restic_snapshot(""));
        assert!(!is_valid_restic_snapshot("0123abc"));
        assert!(!is_valid_restic_snapshot("not-hex!"));
        assert!(!is_valid_restic_snapshot("../../etc"));
    }
}

/// A certificate and its private key for one Tailscale name (PEM).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TailscaleCert {
    pub domain: String,
    pub cert_pem: String,
    pub key_pem: String,
}

/// One folder for [`Request::PrepareAppData`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DataDirRequest {
    /// Relative to the app's data folder.
    pub path: String,
    /// Owned by the app user (`uid:gid`) instead of root.
    pub user: bool,
}
