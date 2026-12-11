//! Package store entries (`kind: package`): the typed steps of a program installed with apt.
//!
//! The store's CI checks the entry, but the helper does not trust it: every address, file name,
//! fingerprint and package name is checked again here. The helper runs as root, but its sandbox
//! keeps `/usr`, `/boot` and `/etc` read-only, so each write and each apt run goes through a short
//! systemd unit (`systemd-run`, the same way Hearth installs system updates). Everything temporary
//! lives in a scratch folder that is deleted in every case, including a failure.

use crate::helper::{HelperConfig, Out};
use crate::sysupdate::run;
use hearth_core::proto::{self, APT_KEYRING_DIR, APT_LIST_DIR, PackageStepDef};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Longest one apt step may take (a big download).
const STEP_TIMEOUT: Duration = Duration::from_secs(900);
/// The version command must answer quickly.
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
/// Total wall time for one run.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(3600);
/// Largest key file Hearth downloads.
const MAX_KEY_BYTES: u64 = 1024 * 1024;
/// Most components in one repository line.
const MAX_COMPONENTS: usize = 5;
/// Lines of a step's own output shown in the job log.
const SHOWN_LINES: usize = 20;

/// The absolute path of a program the helper runs. Never searched on PATH: a fixed list of
/// places, so a stray file in a directory cannot take its place.
fn program(name: &str) -> Result<PathBuf, String> {
    ["/usr/local/bin", "/usr/bin", "/bin"]
        .iter()
        .map(|d| Path::new(d).join(name))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("{name} isn't installed on this server"))
}

/// The last lines of a step's output, for the job log.
fn tail(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() > SHOWN_LINES {
        lines = lines.split_off(lines.len() - SHOWN_LINES);
        let mut s = String::from("…\n");
        s.push_str(&lines.join("\n"));
        return s;
    }
    lines.join("\n")
}

// ----- what the helper refuses -----

/// The host of an address, checked against the entry's hosts (https only, no port, no user info).
fn check_address(url: &str, hosts: &[String]) -> Result<(), String> {
    let host = proto::https_host(url)
        .ok_or_else(|| format!("'{url}' isn't an https:// address with a plain host"))?;
    if !hosts.iter().any(|h| h == host) {
        return Err(format!("'{url}' isn't on one of the entry's hosts"));
    }
    Ok(())
}

/// A package name apt is given on its own: no option, no version, no architecture suffix, no path.
fn check_package(n: &str) -> Result<(), String> {
    // A Debian package name is lowercase letters, digits and `. + -`, and never starts with `-`
    // (apt would read that as an option). The store's lint says the same, but the helper checks
    // it again: the entry is not trusted here.
    let plain = n.len() <= 100
        && n.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || ".+-".contains(c));
    if !plain || !proto::is_valid_package_name(n) {
        return Err(format!("'{n}' isn't a plain package name"));
    }
    Ok(())
}

fn check_file(what: &str, n: &str, endings: &[&str]) -> Result<(), String> {
    if proto::is_valid_apt_file(n, endings) {
        Ok(())
    } else {
        Err(format!(
            "{what} '{n}' must be a plain file name ending in {}",
            endings.join(" or ")
        ))
    }
}

/// The one line written into `/etc/apt/sources.list.d/<file>`.
fn deb_line(repo: &PackageStepDef) -> Result<String, String> {
    let PackageStepDef::AptRepo {
        url,
        suite,
        components,
        keyring,
        architectures,
        ..
    } = repo
    else {
        return Err("not a repository step".into());
    };
    let mut options = Vec::new();
    if !architectures.is_empty() {
        options.push(format!("arch={}", architectures.join(",")));
    }
    options.push(format!("signed-by={APT_KEYRING_DIR}/{keyring}"));
    Ok(format!(
        "deb [{}] {} {} {}",
        options.join(" "),
        url,
        suite,
        components.join(" ")
    ))
}

/// Checks the whole step list before anything runs, so a bad entry fails at once and with a clear
/// message. Each list (install, update, remove) is checked on its own: the values a step writes are
/// only visible inside the list that writes them.
fn check_steps(hosts: &[String], steps: &[PackageStepDef]) -> Result<(), String> {
    if steps.is_empty() || steps.len() > proto::PACKAGE_MAX_STEPS {
        return Err(format!(
            "a package entry runs 1 to {} steps at a time",
            proto::PACKAGE_MAX_STEPS
        ));
    }
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    let mut repos: BTreeSet<&str> = BTreeSet::new();
    // An update list has no repository step: it uses the one the install wrote.
    let writes_repo = steps.iter().any(|s| matches!(s, PackageStepDef::AptRepo { .. }));
    for (i, step) in steps.iter().enumerate() {
        let at = format!("step {}", i + 1);
        match step {
            PackageStepDef::AptKey {
                url,
                keyring,
                fingerprint,
            } => {
                check_address(url, hosts)?;
                check_file(&at, keyring, &[".asc", ".gpg"])?;
                if !proto::is_valid_fingerprint(fingerprint) {
                    return Err(format!(
                        "{at}: '{fingerprint}' isn't a key fingerprint (40 upper-case hex digits)"
                    ));
                }
                if !keys.insert(keyring.as_str()) {
                    return Err(format!("{at}: the key '{keyring}' is written twice"));
                }
            }
            PackageStepDef::AptRepo {
                file,
                url,
                suite,
                components,
                keyring,
                architectures,
            } => {
                check_file(&at, file, &[".list"])?;
                check_address(url, hosts)?;
                if !proto::is_valid_apt_word(suite) {
                    return Err(format!("{at}: '{suite}' isn't a repository suite"));
                }
                if components.is_empty() || components.len() > MAX_COMPONENTS {
                    return Err(format!(
                        "{at}: a repository needs 1 to {MAX_COMPONENTS} components"
                    ));
                }
                for c in components {
                    if !proto::is_valid_apt_word(c) {
                        return Err(format!("{at}: '{c}' isn't a repository component"));
                    }
                }
                for a in architectures {
                    if a != "amd64" && a != "arm64" {
                        return Err(format!("{at}: '{a}' isn't amd64 or arm64"));
                    }
                }
                if keyring.is_empty() {
                    return Err(format!("{at}: a repository line needs its key (signed-by)"));
                }
                if !keys.contains(keyring.as_str()) {
                    return Err(format!(
                        "{at}: the keyring '{keyring}' isn't written by an earlier step"
                    ));
                }
                if !repos.insert(file.as_str()) {
                    return Err(format!("{at}: the repository '{file}' is written twice"));
                }
            }
            PackageStepDef::AptUpdate { repo } => {
                check_file(&at, repo, &[".list"])?;
                // A file an earlier step in this same list writes is not on disk yet, so it needs no
                // check here. A file from an earlier run must already be there.
                if !repos.contains(repo.as_str()) {
                    if writes_repo {
                        return Err(format!(
                            "{at}: '{repo}' isn't written by an earlier repository step"
                        ));
                    }
                    let path = Path::new(APT_LIST_DIR).join(repo);
                    if !path.is_file() {
                        return Err(format!(
                            "{at}: {APT_LIST_DIR}/{repo} doesn't exist, so there is nothing to refresh"
                        ));
                    }
                }
            }
            PackageStepDef::AptInstall { package } | PackageStepDef::AptRemove { package } => {
                check_package(package)?;
            }
            PackageStepDef::AptForget { file, keyring } => {
                check_file(&at, file, &[".list"])?;
                check_file(&at, keyring, &[".asc", ".gpg"])?;
                // Only a repository line Hearth would write itself: never someone else's file.
                let path = Path::new(APT_LIST_DIR).join(file);
                if let Ok(text) = std::fs::read_to_string(&path) {
                    if text.len() > 4096 {
                        return Err(format!("{at}: {APT_LIST_DIR}/{file} is not a short apt file"));
                    }
                    let ours = text.lines().filter(|l| !l.trim().is_empty()).all(|l| {
                        l.starts_with("deb [") && l.contains(&format!("{APT_KEYRING_DIR}/{keyring}"))
                    });
                    if !ours {
                        return Err(format!(
                            "{at}: {APT_LIST_DIR}/{file} wasn't written for the key '{keyring}', so Hearth leaves it alone"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

// ----- running a step as root -----

/// A scratch folder for this run, private to root and empty.
fn make_scratch(cfg: &HelperConfig, app: &str, kind: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(&cfg.native_scratch_dir)
        .map_err(|e| format!("{}: {e}", cfg.native_scratch_dir.display()))?;
    let mut buf = [0u8; 6];
    getrandom::fill(&mut buf).map_err(|e| e.to_string())?;
    let dir = cfg
        .native_scratch_dir
        .join(format!("{kind}-{app}-{}", hex::encode(buf)));
    std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

/// Runs a program as a short systemd unit (outside this process's sandbox) and sends its output
/// to the job log while it runs.
async fn step(
    name: &str,
    prog: &Path,
    args: &[&str],
    out: &mut Out<'_>,
    timeout: Duration,
) -> Result<(), String> {
    let prog = prog.to_string_lossy().into_owned();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let fut = run::unconfined(name, &prog, args, &tx, timeout);
    tokio::pin!(fut);
    let code = loop {
        tokio::select! {
            r = &mut fut => {
                while let Ok(line) = rx.try_recv() {
                    out.progress(&line).await;
                }
                break r?;
            }
            Some(line) = rx.recv() => out.progress(&line).await,
        }
    };
    if code != 0 {
        return Err(format!("{prog} failed (exit code {code})"));
    }
    Ok(())
}

/// Downloads one short file as root, with the same rules as a native entry: https only, and the
/// address it ended on (after redirects) must be on the entry's hosts.
async fn download(url: &str, path: &Path, hosts: &[String], what: &str) -> Result<(), String> {
    check_address(url, hosts)?;
    let curl = program("curl")?;
    let max = MAX_KEY_BYTES.to_string();
    let out_file = path.to_string_lossy().into_owned();
    let args: Vec<String> = vec![
        "--fail".into(),
        "--silent".into(),
        "--show-error".into(),
        "--location".into(),
        "--max-redirs".into(),
        "3".into(),
        "--proto".into(),
        "=https".into(),
        "--proto-redir".into(),
        "=https".into(),
        "--max-time".into(),
        "120".into(),
        "--max-filesize".into(),
        max,
        "--output".into(),
        out_file,
        "--write-out".into(),
        "\nEFFECTIVE:%{url_effective}".into(),
        "--url".into(),
        url.to_string(),
    ];
    let mut borrowed: Vec<&str> = Vec::with_capacity(args.len());
    for a in &args {
        borrowed.push(a.as_str());
    }
    let curl_s = curl.to_string_lossy();
    let r = run::capture(&curl_s, &borrowed, Duration::from_secs(180)).await?;
    if r.code != 0 {
        return Err(format!("downloading the {what} failed: {}", tail(&r.stdout)));
    }
    if let Some(end) = r.stdout.lines().rev().find_map(|l| l.strip_prefix("EFFECTIVE:")) {
        check_address(end.trim(), hosts)?;
    }
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() || meta.len() > MAX_KEY_BYTES || meta.len() == 0 {
        return Err(format!("{what} isn't a file of 1 to {MAX_KEY_BYTES} bytes"));
    }
    Ok(())
}

/// Checks that the downloaded key has exactly the pinned fingerprint.
async fn check_fingerprint(scratch: &Path, key_file: &Path, fingerprint: &str) -> Result<(), String> {
    let gpg = program("gpg")?;
    let home = scratch.join("gnupg");
    std::fs::create_dir_all(&home).map_err(|e| format!("{}: {e}", home.display()))?;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", home.display()))?;
    let home_s = home.to_string_lossy().into_owned();
    let key_s = key_file.to_string_lossy().into_owned();
    let gpg_s = gpg.to_string_lossy();
    let import = run::capture(
        &gpg_s,
        &[
            "--batch",
            "--no-tty",
            "--homedir",
            home_s.as_str(),
            "--import",
            key_s.as_str(),
        ],
        STEP_TIMEOUT,
    )
    .await?;
    if import.code != 0 {
        return Err(format!(
            "the repository key couldn't be read: {}",
            tail(&import.stdout)
        ));
    }
    let listing = run::capture(
        &gpg_s,
        &[
            "--batch",
            "--no-tty",
            "--with-colons",
            "--fingerprint",
            "--homedir",
            home_s.as_str(),
            "--list-keys",
        ],
        VERSION_TIMEOUT,
    )
    .await?;
    if listing.code != 0 {
        return Err(format!(
            "the repository key couldn't be listed: {}",
            tail(&listing.stdout)
        ));
    }
    let found: Vec<&str> = listing
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix("fpr:"))
        .filter_map(|rest| rest.split(':').nth(8))
        .filter(|f| proto::is_valid_fingerprint(f))
        .collect();
    if found != [fingerprint] {
        return Err(format!(
            "the repository key has fingerprint {} instead of {fingerprint}, so Hearth stopped",
            if found.is_empty() {
                "none".to_string()
            } else {
                found.join(", ")
            }
        ));
    }
    Ok(())
}

/// Writes a file the helper made into an apt folder, as root through systemd, owned by root.
async fn place(name: &str, from: &Path, to: &str, out: &mut Out<'_>) -> Result<(), String> {
    let install = program("install")?;
    let from_s = from.to_string_lossy().into_owned();
    step(
        name,
        &install,
        &["-o", "root", "-g", "root", "-m", "0644", from_s.as_str(), to],
        out,
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| format!("could not write {to}: {e}"))
}

async fn run_steps(
    hosts: &[String],
    steps: &[PackageStepDef],
    scratch: &Path,
    out: &mut Out<'_>,
) -> Result<String, String> {
    let total = tokio::time::Instant::now();
    let apt_get = program("apt-get")?;
    let mut last_output = String::new();
    for (i, st) in steps.iter().enumerate() {
        if total.elapsed() > TOTAL_TIMEOUT {
            return Err("this took too long and Hearth stopped it".into());
        }
        let n = format!("{}/{}", i + 1, steps.len());
        match st {
            PackageStepDef::AptKey {
                url,
                keyring,
                fingerprint,
            } => {
                out.progress(&format!("{n}: downloading the repository key"))
                    .await;
                let file = scratch.join("repo-key.asc");
                download(url, &file, hosts, "repository key").await?;
                out.progress(&format!("{n}: checking the key's fingerprint"))
                    .await;
                check_fingerprint(scratch, &file, fingerprint).await?;
                out.progress(&format!("{n}: writing {APT_KEYRING_DIR}/{keyring}"))
                    .await;
                let to = format!("{APT_KEYRING_DIR}/{keyring}");
                place("pkg-key", &file, &to, out).await?;
            }
            PackageStepDef::AptRepo { file, .. } => {
                let line = deb_line(st)?;
                out.progress(&format!("{n}: adding the repository ({line})"))
                    .await;
                let local = scratch.join("repo.list");
                std::fs::write(&local, format!("{line}\n"))
                    .map_err(|e| format!("{}: {e}", local.display()))?;
                let to = format!("{APT_LIST_DIR}/{file}");
                place("pkg-repo", &local, &to, out).await?;
            }
            PackageStepDef::AptUpdate { repo } => {
                out.progress(&format!("{n}: refreshing the package lists")).await;
                let source = format!("Dir::Etc::sourcelist={APT_LIST_DIR}/{repo}");
                step(
                    "pkg-update",
                    &apt_get,
                    &[
                        "-o",
                        source.as_str(),
                        "-o",
                        "Dir::Etc::sourceparts=-",
                        "-o",
                        "APT::Get::List-Cleanup=0",
                        "-o",
                        "Acquire::Retries=2",
                        "update",
                    ],
                    out,
                    STEP_TIMEOUT,
                )
                .await?;
            }
            PackageStepDef::AptInstall { package } => {
                out.progress(&format!("{n}: installing {package} (this can take a while)"))
                    .await;
                let (ok, text) = apt(
                    &apt_get,
                    &[
                        "install",
                        "-y",
                        "-o",
                        "Dpkg::Options::=--force-confold",
                        package.as_str(),
                    ],
                    out,
                )
                .await?;
                last_output = text;
                if !ok {
                    return Err(format!("apt couldn't install {package}"));
                }
            }
            PackageStepDef::AptRemove { package } => {
                out.progress(&format!("{n}: removing {package}")).await;
                let (ok, text) = apt(&apt_get, &["remove", "-y", package.as_str()], out).await?;
                last_output = text;
                if !ok {
                    return Err(format!("apt couldn't remove {package}"));
                }
            }
            PackageStepDef::AptForget { file, keyring } => {
                out.progress(&format!("{n}: forgetting the repository")).await;
                let rm = program("rm")?;
                let list = format!("{APT_LIST_DIR}/{file}");
                let key = format!("{APT_KEYRING_DIR}/{keyring}");
                step(
                    "pkg-forget",
                    &rm,
                    &["-f", list.as_str(), key.as_str()],
                    out,
                    Duration::from_secs(60),
                )
                .await?;
            }
        }
    }
    Ok(last_output)
}

/// `apt-get` with its output in the job log. Answers whether it succeeded and what it printed.
async fn apt(apt_get: &Path, args: &[&str], out: &mut Out<'_>) -> Result<(bool, String), String> {
    let prog = apt_get.to_string_lossy().into_owned();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let fut = run::unconfined("pkg-apt", &prog, args, &tx, STEP_TIMEOUT);
    tokio::pin!(fut);
    let mut last: Vec<String> = Vec::new();
    let code = loop {
        tokio::select! {
            r = &mut fut => {
                while let Ok(line) = rx.try_recv() {
                    last.push(line.clone());
                    out.progress(&line).await;
                }
                break r?;
            }
            Some(line) = rx.recv() => {
                last.push(line.clone());
                out.progress(&line).await;
            }
        }
    };
    if last.len() > 200 {
        last = last.split_off(last.len() - 200);
    }
    Ok((code == 0, last.join("\n")))
}

/// Runs one entry's steps as root and answers what happened.
pub async fn run(
    cfg: &HelperConfig,
    app: &str,
    hosts: &[String],
    steps: &[PackageStepDef],
    out: &mut Out<'_>,
) -> Result<Value, String> {
    if !proto::is_valid_hearth_app_name(app) {
        return Err(format!("invalid app name '{app}'"));
    }
    if hosts.is_empty() || hosts.len() > proto::NATIVE_MAX_HOSTS {
        return Err(format!(
            "a package entry lists 1 to {} hosts",
            proto::NATIVE_MAX_HOSTS
        ));
    }
    for h in hosts {
        if !proto::is_valid_native_host(h) {
            return Err(format!("'{h}' isn't a host name"));
        }
    }
    if program("apt-get").is_err() {
        return Err("this server has no apt, so a package entry can't be installed here".into());
    }
    check_steps(hosts, steps)?;
    let scratch = make_scratch(cfg, app, "pkg")?;
    let result = run_steps(hosts, steps, &scratch, out).await;
    // The scratch folder goes away in every case, including a failure.
    let cleaned = std::fs::remove_dir_all(&scratch);
    let last = match result {
        Ok(s) => s,
        Err(e) => {
            return Err(match cleaned {
                Ok(()) => e,
                Err(e2) => format!("{e} (and {} couldn't be removed: {e2})", scratch.display()),
            });
        }
    };
    Ok(json!({
        "app": app,
        "steps": steps.len(),
        "last_output": tail(&last),
    }))
}

/// The installed version of a package (`dpkg-query`), or none when it isn't installed.
pub async fn version(package: &str) -> Result<Value, String> {
    check_package(package)?;
    let prog = program("dpkg-query")?;
    let prog_s = prog.to_string_lossy();
    let r = run::capture(&prog_s, &["-W", "-f=${Version}", package], VERSION_TIMEOUT).await?;
    let first = r
        .stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .filter(|_| r.code == 0)
        .map(|l| l.chars().take(120).collect::<String>());
    Ok(json!({ "ok": r.code == 0, "version": first }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["downloads.claude.ai".to_string()]
    }

    fn key() -> PackageStepDef {
        PackageStepDef::AptKey {
            url: "https://downloads.claude.ai/claude-desktop/key.asc".into(),
            keyring: "claude-desktop-archive-keyring.asc".into(),
            fingerprint: "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE".into(),
        }
    }

    fn repo() -> PackageStepDef {
        PackageStepDef::AptRepo {
            file: "claude-desktop.list".into(),
            url: "https://downloads.claude.ai/claude-desktop/apt/stable".into(),
            suite: "stable".into(),
            components: vec!["main".into()],
            keyring: "claude-desktop-archive-keyring.asc".into(),
            architectures: vec!["amd64".into(), "arm64".into()],
        }
    }

    #[test]
    fn the_repository_line_is_what_apt_expects() {
        assert_eq!(
            deb_line(&repo()).unwrap(),
            "deb [arch=amd64,arm64 signed-by=/usr/share/keyrings/claude-desktop-archive-keyring.asc] \
             https://downloads.claude.ai/claude-desktop/apt/stable stable main"
        );
        let no_arch = PackageStepDef::AptRepo {
            file: "claude-desktop.list".into(),
            url: "https://downloads.claude.ai/claude-desktop/apt/stable".into(),
            suite: "stable".into(),
            components: vec!["main".into()],
            keyring: "claude-desktop-archive-keyring.asc".into(),
            architectures: Vec::new(),
        };
        let line = deb_line(&no_arch).unwrap();
        assert!(!line.contains("arch="), "{line}");
        assert!(line.contains("signed-by=/usr/share/keyrings/"), "{line}");
    }

    #[test]
    fn a_good_list_passes() {
        let steps = vec![
            key(),
            repo(),
            PackageStepDef::AptUpdate {
                repo: "claude-desktop.list".into(),
            },
            PackageStepDef::AptInstall {
                package: "claude-desktop".into(),
            },
        ];
        assert_eq!(check_steps(&hosts(), &steps), Ok(()));
        let remove = vec![
            PackageStepDef::AptRemove {
                package: "claude-desktop".into(),
            },
            PackageStepDef::AptForget {
                file: "claude-desktop.list".into(),
                keyring: "claude-desktop-archive-keyring.asc".into(),
            },
        ];
        assert_eq!(check_steps(&hosts(), &remove), Ok(()));
    }

    #[test]
    fn addresses_and_files_are_checked_again() {
        let bad_url = vec![PackageStepDef::AptKey {
            url: "https://evil.example.org/key.asc".into(),
            keyring: "claude-desktop-archive-keyring.asc".into(),
            fingerprint: "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE".into(),
        }];
        assert!(
            check_steps(&hosts(), &bad_url)
                .unwrap_err()
                .contains("isn't on one of the entry's hosts")
        );
        let http = vec![PackageStepDef::AptKey {
            url: "http://downloads.claude.ai/key.asc".into(),
            keyring: "k.asc".into(),
            fingerprint: "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE".into(),
        }];
        assert!(check_steps(&hosts(), &http).is_err());
        for bad in ["../evil.list", "/etc/passwd", "sub/x.list", ".hidden.list"] {
            let steps = vec![PackageStepDef::AptForget {
                file: bad.into(),
                keyring: "k.asc".into(),
            }];
            assert!(check_steps(&hosts(), &steps).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_update_list_uses_the_repository_the_install_wrote() {
        // Nothing writes this file in this list, so it has to be on disk already.
        let update = vec![
            PackageStepDef::AptUpdate {
                repo: "no-such-repository.list".into(),
            },
            PackageStepDef::AptInstall {
                package: "claude-desktop".into(),
            },
        ];
        assert!(
            check_steps(&hosts(), &update)
                .unwrap_err()
                .contains("there is nothing to refresh")
        );
        let alone = vec![PackageStepDef::AptUpdate {
            repo: "no-such-repository.list".into(),
        }];
        assert!(
            check_steps(&hosts(), &alone)
                .unwrap_err()
                .contains("there is nothing to refresh")
        );
        // Refreshing before the step that writes the file is still refused.
        let early = vec![
            PackageStepDef::AptUpdate {
                repo: "claude-desktop.list".into(),
            },
            repo(),
        ];
        assert!(
            check_steps(&hosts(), &early)
                .unwrap_err()
                .contains("isn't written by an earlier repository step")
        );
    }

    #[test]
    fn a_repository_needs_its_key_first() {
        let steps = vec![repo()];
        assert!(
            check_steps(&hosts(), &steps)
                .unwrap_err()
                .contains("isn't written by an earlier step")
        );
    }

    #[test]
    fn packages_must_be_plain_names() {
        for bad in ["--force-yes", "pkg=1.0", "pkg:amd64", "a/b", "Pkg", ""] {
            let steps = vec![PackageStepDef::AptInstall { package: bad.into() }];
            assert!(check_steps(&hosts(), &steps).is_err(), "{bad}");
        }
        let steps = vec![PackageStepDef::AptInstall {
            package: "libstdc++6".into(),
        }];
        assert_eq!(check_steps(&hosts(), &steps), Ok(()));
    }

    #[test]
    fn fingerprints_are_exact_and_upper_case() {
        let lower = vec![PackageStepDef::AptKey {
            url: "https://downloads.claude.ai/key.asc".into(),
            keyring: "k.asc".into(),
            fingerprint: "31ddde24ddfab679f42d7bd2baa929ff1a7ecace".into(),
        }];
        assert!(check_steps(&hosts(), &lower).is_err());
    }

    #[test]
    fn too_many_steps_are_refused() {
        let many: Vec<PackageStepDef> = (0..proto::PACKAGE_MAX_STEPS + 1)
            .map(|_| PackageStepDef::AptRemove { package: "x".into() })
            .collect();
        assert!(check_steps(&hosts(), &many).is_err());
        assert!(check_steps(&hosts(), &[]).is_err());
    }

    #[test]
    fn a_host_name_must_be_listed_correctly() {
        let bad_hosts = vec!["Downloads.claude.ai".to_string()];
        assert!(check_steps(&bad_hosts, &[key()]).is_err());
    }

    #[test]
    fn tail_keeps_the_end() {
        let text: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let t = tail(&text);
        assert!(t.starts_with('…'));
        assert!(t.contains("line 30"));
        assert!(!t.contains("line 5\n"));
    }
}
