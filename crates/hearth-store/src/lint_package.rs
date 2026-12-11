//! Lint rules for `kind: package` entries (a program from the system package manager).
//!
//! A package entry runs as root, so these checks are strict: every address is https on a listed
//! host, every file it writes is a plain name in a fixed folder, the key and repository it uses
//! are written before they are used, and only the declared package is installed or removed.

use crate::catalog::Source;
use crate::lint_native::{host_of, placeholders};
use crate::model::{EntryKind, PackageSpec, PackageStep};
use std::collections::BTreeSet;

/// The systems a package entry may name, by `ID` in `/etc/os-release`, and the backends Hearth
/// can install with today.
pub const PACKAGE_DISTROS: &[&str] = &[
    "debian",
    "ubuntu",
    "linuxmint",
    "pop",
    "raspbian",
    "devuan",
    "kali",
    "elementary",
    "zorin",
    "mx",
    "neon",
];
/// Programs a `version` command may start. They only read the package database.
pub const VERSION_PROGRAMS: &[&str] = &["dpkg-query", "dpkg"];

/// A plain package name: lowercase letters, digits and `. + -`, starting with a letter or digit.
pub fn valid_package_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 100
        && n.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || ".+-".contains(c))
}

/// A plain file name in `/etc/apt/sources.list.d` or `/usr/share/keyrings`: no folder, no `..`.
pub fn plain_file(n: &str) -> bool {
    !n.is_empty()
        && !n.contains('/')
        && !n.contains('\\')
        && !n.contains("..")
        && !n.starts_with('.')
        && n.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
}

/// A `{name}` placeholder for Hearth to fill in. `dpkg-query`'s own fields (`${Version}`) start
/// with `$` and are left alone: the helper runs the version command as written.
fn hearth_var(arg: &str) -> bool {
    let chars: Vec<char> = arg.chars().collect();
    chars
        .iter()
        .enumerate()
        .any(|(i, c)| *c == '{' && (i == 0 || chars[i - 1] != '$'))
}

fn name_with_ending(what: &str, n: &str, endings: &[&str], p: &mut dyn FnMut(String)) {
    if !plain_file(n) {
        p(format!("{what}: '{n}' must be a plain file name (no folder)"));
    } else if !endings.iter().any(|e| n.ends_with(e)) {
        p(format!("{what}: '{n}' must end with {}", endings.join(" or ")));
    }
}

fn url_on_hosts(what: &str, url: &str, hosts: &[String], p: &mut dyn FnMut(String)) {
    if placeholders(url).is_none() {
        p(format!("{what}: '{url}' has an unclosed or stray brace"));
    } else if !host_of(url).is_some_and(|h| hosts.iter().any(|x| x == h)) {
        p(format!("{what}: '{url}' is not https:// on one of package.hosts"));
    }
}

fn word(what: &str, v: &str, p: &mut dyn FnMut(String)) {
    let ok = !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.+~".contains(c));
    if !ok {
        p(format!("{what}: '{v}' must be letters, digits and - _ . + ~"));
    }
}

pub fn lint_package(s: &Source, p: &mut dyn FnMut(String)) {
    let e = &s.entry;
    if !s.compose.trim().is_empty() || !s.variants.is_empty() {
        p("a package entry has no compose.yaml or variants".into());
    }
    for (field, used) in [
        ("ports", !e.ports.is_empty()),
        ("env", !e.env.is_empty()),
        ("options", !e.options.is_empty()),
        ("data_dirs", !e.data_dirs.is_empty()),
        ("addons", !e.addons.is_empty()),
        ("setup", e.setup.is_some()),
        ("pin_reasons", !e.pin_reasons.is_empty()),
        ("also_images", !e.also_images.is_empty()),
        ("backup_exclude", !e.backup_exclude.is_empty()),
        ("web", e.web.is_some()),
    ] {
        if used {
            p(format!("{field}: not used by package entries yet"));
        }
    }
    if e.native.is_some() {
        p("native: only for entries with kind: native (this entry is kind: package)".into());
    }
    if e.notice.is_none() {
        p(
            "a package entry needs a notice: Hearth installs it as root, for the whole server (say what that means)"
                .into(),
        );
    }
    debug_assert_eq!(e.kind, EntryKind::Package);
    let Some(k) = &e.package else {
        p("kind: package needs a package: section".into());
        return;
    };
    lint_spec(k, &e.requirements.architectures, p);
}

fn lint_spec(k: &PackageSpec, entry_archs: &[String], p: &mut dyn FnMut(String)) {
    if !valid_package_name(&k.name) {
        p(format!(
            "package.name '{}' must be a package name (lowercase letters, digits and . + -)",
            k.name
        ));
    }
    if k.hosts.is_empty() {
        p("package.hosts is empty".into());
    }
    for h in &k.hosts {
        if h.is_empty() || h.contains('/') || h.contains(':') || h.to_lowercase() != *h {
            p(format!("package.hosts: '{h}' must be a lowercase host name"));
        }
    }
    if k.check_url.contains('{') || !host_of(&k.check_url).is_some_and(|h| k.hosts.iter().any(|x| x == h)) {
        p(format!(
            "package.check_url '{}' must be a plain https:// address on one of package.hosts",
            k.check_url
        ));
    }
    if k.integrity.text.trim().len() < 20 {
        p("package.integrity.text must say what is checked, against what (20+ characters)".into());
    }
    for a in entry_archs {
        if a != "amd64" && a != "arm64" {
            p("package entries support amd64 and arm64 only".into());
        }
    }
    let mut seen = BTreeSet::new();
    for d in &k.distros {
        if !PACKAGE_DISTROS.contains(&d.id.as_str()) {
            p(format!(
                "package.distros: '{}' isn't a Debian-based system Hearth knows (use one of: {})",
                d.id,
                PACKAGE_DISTROS.join(", ")
            ));
        }
        if d.min_version.is_empty() || !d.min_version.chars().all(|c| c.is_ascii_digit() || c == '.') {
            p(format!(
                "package.distros: {} needs min_version as digits and dots (like 12 or 22.04)",
                d.id
            ));
        }
        if !seen.insert(d.id.clone()) {
            p(format!("package.distros: {} is listed twice", d.id));
        }
    }

    // What the install writes, so the other steps can be checked against it.
    let (mut keys, mut repos) = (BTreeSet::new(), BTreeSet::new());
    let mut refreshed = BTreeSet::new();
    for (i, st) in k.install.iter().enumerate() {
        let at = format!("install[{i}]");
        match st {
            PackageStep::AptKey { apt_key: a } => {
                url_on_hosts(&format!("package.{at}"), &a.url, &k.hosts, p);
                name_with_ending(&format!("package.{at}.keyring"), &a.keyring, &[".asc", ".gpg"], p);
                if a.fingerprint.len() != 40
                    || !a
                        .fingerprint
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
                {
                    p(format!(
                        "package.{at}: fingerprint must be 40 upper-case hex digits"
                    ));
                }
                keys.insert(a.keyring.clone());
            }
            PackageStep::AptRepo { apt_repo: a } => {
                name_with_ending(&format!("package.{at}.file"), &a.file, &[".list"], p);
                url_on_hosts(&format!("package.{at}"), &a.url, &k.hosts, p);
                word(&format!("package.{at}.suite"), &a.suite, p);
                if a.components.is_empty() {
                    p(format!("package.{at}: components is empty (usually [main])"));
                }
                for c in &a.components {
                    word(&format!("package.{at}.components"), c, p);
                }
                for arch in &a.architectures {
                    if arch != "amd64" && arch != "arm64" {
                        p(format!(
                            "package.{at}: architecture '{arch}' isn't amd64 or arm64"
                        ));
                    } else if !entry_archs.iter().any(|x| x == arch) {
                        p(format!(
                            "package.{at}: '{arch}' isn't in requirements.architectures"
                        ));
                    }
                }
                if !keys.contains(&a.keyring) {
                    p(format!(
                        "package.{at}: keyring '{}' isn't written by an earlier apt_key step",
                        a.keyring
                    ));
                }
                repos.insert(a.file.clone());
            }
            PackageStep::AptUpdate { apt_update: a } => {
                name_with_ending(&format!("package.{at}.repo"), &a.repo, &[".list"], p);
                if !repos.contains(&a.repo) {
                    p(format!(
                        "package.{at}: '{}' isn't written by an earlier apt_repo step",
                        a.repo
                    ));
                }
                refreshed.insert(a.repo.clone());
            }
            PackageStep::AptInstall { apt_install: a } => {
                if a.package != k.name {
                    p(format!(
                        "package.{at}: installs '{}' but package.name is '{}'",
                        a.package, k.name
                    ));
                }
            }
            PackageStep::AptRemove { apt_remove: a } => {
                p(format!("package.{at}: apt_remove belongs in remove, not install"));
                let _ = a;
            }
            PackageStep::AptForget { apt_forget: a } => {
                name_with_ending(&format!("package.{at}.file"), &a.file, &[".list"], p);
                name_with_ending(&format!("package.{at}.keyring"), &a.keyring, &[".asc", ".gpg"], p);
            }
        }
    }

    // Install must end by installing the package, and after a refresh when a repository is used.
    if k.install.is_empty() {
        p("package.install has no steps".into());
    }
    let installs = k
        .install
        .iter()
        .filter(|x| matches!(x, PackageStep::AptInstall { .. }))
        .count();
    if installs != 1 {
        p("package.install needs exactly one apt_install step (the package itself)".into());
    }
    if !repos.is_empty() {
        for r in &repos {
            if !refreshed.contains(r) {
                p(format!(
                    "package.install writes the repository '{r}' but never runs apt_update for it, so apt can't find the package"
                ));
            }
        }
    }
    let last_install = k
        .install
        .iter()
        .rposition(|x| matches!(x, PackageStep::AptInstall { .. }));
    if let Some(i) = last_install
        && k.install[i + 1..]
            .iter()
            .any(|x| matches!(x, PackageStep::AptUpdate { .. }))
    {
        p("package.install: apt_update after apt_install has no effect; refresh first".into());
    }

    if k.update.is_empty() {
        p("package.update has no steps (usually apt_update, then apt_install again)".into());
    }
    for (i, st) in k.update.iter().enumerate() {
        let at = format!("update[{i}]");
        match st {
            PackageStep::AptInstall { apt_install: a } => {
                if a.package != k.name {
                    p(format!(
                        "package.{at}: installs '{}' but package.name is '{}'",
                        a.package, k.name
                    ));
                }
            }
            PackageStep::AptUpdate { apt_update: a } => {
                if !repos.contains(&a.repo) {
                    p(format!(
                        "package.{at}: '{}' isn't written by an install step (an update step can't use install-only values)",
                        a.repo
                    ));
                }
            }
            PackageStep::AptKey { .. } | PackageStep::AptRepo { .. } => {
                p(format!(
                    "package.{at}: the repository and key are written by install, not by update"
                ));
            }
            PackageStep::AptRemove { .. } | PackageStep::AptForget { .. } => {
                p(format!("package.{at}: removing belongs in remove"));
            }
        }
    }

    // Uninstall: the package goes, and the repository this entry added goes with it.
    if k.remove.is_empty() {
        p("package.remove has no steps".into());
    }
    let removes: Vec<&str> = k
        .remove
        .iter()
        .filter_map(|x| match x {
            PackageStep::AptRemove { apt_remove: a } => Some(a.package.as_str()),
            _ => None,
        })
        .collect();
    if removes.len() != 1 || removes[0] != k.name {
        p(format!(
            "package.remove needs exactly one apt_remove step for '{}'",
            k.name
        ));
    }
    for (i, st) in k.remove.iter().enumerate() {
        let at = format!("remove[{i}]");
        match st {
            PackageStep::AptRemove { .. } => {}
            PackageStep::AptForget { apt_forget: a } => {
                if !repos.contains(&a.file) {
                    p(format!(
                        "package.{at}: '{}' isn't a repository this entry wrote",
                        a.file
                    ));
                }
                if !keys.contains(&a.keyring) {
                    p(format!(
                        "package.{at}: keyring '{}' isn't a key this entry wrote",
                        a.keyring
                    ));
                }
            }
            _ => p(format!(
                "package.{at}: only apt_remove and apt_forget belong in remove"
            )),
        }
    }

    // The version command only reads the package database.
    let Some(first) = k.version.first() else {
        p("package.version: a command whose first word is dpkg-query".into());
        return;
    };
    if !VERSION_PROGRAMS.contains(&first.as_str()) && !first.starts_with("/usr/bin/") {
        p(format!(
            "package.version: '{first}' isn't allowed (dpkg-query, dpkg, or a path under /usr/bin)"
        ));
    }
    if k.version.iter().any(|a| hearth_var(a) || a.contains("..")) {
        p("package.version: no {variables} and no '..' in the command".into());
    }
    if !k.version.iter().any(|a| a == &k.name) {
        p(format!("package.version must name the package '{}'", k.name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
id: com.anthropic.claude-desktop
name: Claude Desktop
summary: s
description: d
category: ai
upstream: {website: "https://claude.com/download", source: "https://claude.com/download"}
license: LicenseRef-Proprietary
icon: icon.svg
app_name: claude-desktop
kind: package
requirements: {ram_mb: 4096, data_mb: 500, architectures: [amd64, arm64]}
notice: "Hearth installs this with apt as root, for every user on this server."
package:
  name: claude-desktop
  hosts: [downloads.claude.ai]
  check_url: https://downloads.claude.ai/claude-desktop/apt/stable/dists/stable/Release
  distros:
    - {id: ubuntu, min_version: "22.04"}
    - {id: debian, min_version: "12"}
  integrity:
    method: signature
    text: apt checks the package against Anthropic's key, whose fingerprint Hearth pins in the entry
  install:
    - apt_key:
        url: https://downloads.claude.ai/claude-desktop/key.asc
        keyring: claude-desktop-archive-keyring.asc
        fingerprint: 31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE
    - apt_repo:
        file: claude-desktop.list
        url: https://downloads.claude.ai/claude-desktop/apt/stable
        suite: stable
        components: [main]
        keyring: claude-desktop-archive-keyring.asc
        architectures: [amd64, arm64]
    - apt_update: {repo: claude-desktop.list}
    - apt_install: {package: claude-desktop}
  update:
    - apt_update: {repo: claude-desktop.list}
    - apt_install: {package: claude-desktop}
  remove:
    - apt_remove: {package: claude-desktop}
    - apt_forget: {file: claude-desktop.list, keyring: claude-desktop-archive-keyring.asc}
  version: [dpkg-query, -W, "-f=${Version}", claude-desktop]
"#;

    fn source(yaml: &str) -> Source {
        Source {
            dir: std::path::PathBuf::from("/nonexistent"),
            entry: serde_yaml_ng::from_str(yaml).expect("test entry parses"),
            compose: String::new(),
            variants: Default::default(),
        }
    }

    fn problems(yaml: &str) -> Vec<String> {
        let mut out = Vec::new();
        lint_package(&source(yaml), &mut |m| out.push(m));
        out
    }

    #[test]
    fn the_claude_desktop_shape_passes() {
        assert_eq!(problems(GOOD), Vec::<String>::new());
    }

    #[test]
    fn rejects_an_address_off_the_host_list() {
        let p = problems(&GOOD.replace(
            "https://downloads.claude.ai/claude-desktop/key.asc",
            "https://evil.example.org/key.asc",
        ));
        assert!(
            p.iter()
                .any(|m| m.contains("not https:// on one of package.hosts")),
            "{p:?}"
        );
        let p = problems(&GOOD.replace(
            "url: https://downloads.claude.ai/claude-desktop/apt/stable",
            "url: http://downloads.claude.ai/claude-desktop/apt/stable",
        ));
        assert!(p.iter().any(|m| m.contains("not https://")), "{p:?}");
    }

    #[test]
    fn a_repository_needs_its_key_and_a_refresh() {
        let p = problems(&GOOD.replace(
            "keyring: claude-desktop-archive-keyring.asc\n        fingerprint",
            "keyring: other.asc\n        fingerprint",
        ));
        assert!(
            p.iter()
                .any(|m| m.contains("isn't written by an earlier apt_key")),
            "{p:?}"
        );
        let p = problems(&GOOD.replace("    - apt_update: {repo: claude-desktop.list}\n    - apt_install: {package: claude-desktop}\n  update:", "    - apt_install: {package: claude-desktop}\n  update:"));
        assert!(p.iter().any(|m| m.contains("never runs apt_update")), "{p:?}");
    }

    #[test]
    fn only_the_declared_package_is_installed() {
        let p = problems(&GOOD.replace(
            "- apt_install: {package: claude-desktop}",
            "- apt_install: {package: other-package}",
        ));
        assert!(p.iter().any(|m| m.contains("but package.name is")), "{p:?}");
    }

    #[test]
    fn one_install_step_and_one_remove_step() {
        let p = problems(&GOOD.replace(
            "    - apt_install: {package: claude-desktop}\n  update:",
            "  update:",
        ));
        assert!(p.iter().any(|m| m.contains("exactly one apt_install")), "{p:?}");
        let p = problems(&GOOD.replace(
            "  remove:\n    - apt_remove: {package: claude-desktop}",
            "  remove:\n    - apt_remove: {package: claude-desktop}\n    - apt_remove: {package: claude-desktop}",
        ));
        assert!(p.iter().any(|m| m.contains("exactly one apt_remove")), "{p:?}");
    }

    #[test]
    fn files_stay_in_their_folders() {
        for bad in ["../evil.list", "/etc/passwd", "sub/x.list", ".hidden.list"] {
            let p = problems(&GOOD.replace("file: claude-desktop.list", &format!("file: '{bad}'")));
            assert!(p.iter().any(|m| m.contains("plain file name")), "{bad}: {p:?}");
        }
        let p = problems(&GOOD.replace(
            "keyring: claude-desktop-archive-keyring.asc\n        fingerprint",
            "keyring: claude-desktop-archive-keyring.txt\n        fingerprint",
        ));
        assert!(p.iter().any(|m| m.contains("must end with .asc")), "{p:?}");
    }

    #[test]
    fn fingerprints_are_pinned_and_upper_case() {
        let p = problems(&GOOD.replace(
            "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE",
            "31ddde24ddfab679f42d7bd2baa929ff1a7ecace",
        ));
        assert!(p.iter().any(|m| m.contains("40 upper-case hex")), "{p:?}");
    }

    #[test]
    fn unsupported_systems_and_versions_are_named() {
        let p = problems(&GOOD.replace(
            "{id: debian, min_version: \"12\"}",
            "{id: fedora, min_version: \"41\"}",
        ));
        assert!(
            p.iter().any(|m| m.contains("isn't a Debian-based system")),
            "{p:?}"
        );
        let p = problems(&GOOD.replace("min_version: \"22.04\"", "min_version: \"jammy\""));
        assert!(p.iter().any(|m| m.contains("digits and dots")), "{p:?}");
    }

    #[test]
    fn the_version_command_names_the_package() {
        let p = problems(&GOOD.replace("dpkg-query, -W", "bash, -W"));
        assert!(p.iter().any(|m| m.contains("isn't allowed")), "{p:?}");
        let p = problems(&GOOD.replace(", claude-desktop]", ", other]"));
        assert!(p.iter().any(|m| m.contains("must name the package")), "{p:?}");
    }

    #[test]
    fn needs_a_notice_and_no_docker_fields() {
        let p = problems(&GOOD.replace("notice: \"Hearth installs", "x_notice: \"Hearth installs"));
        assert!(p.iter().any(|m| m.contains("needs a notice")), "{p:?}");
        let p = problems(&GOOD.replace(
            "kind: package\n",
            "kind: package\nports: [{env: P, port: 1, label: x}]\n",
        ));
        assert!(p.iter().any(|m| m.contains("ports: not used")), "{p:?}");
    }

    #[test]
    fn an_update_can_not_write_the_repository() {
        let bad = GOOD.replace(
            "    - apt_update: {repo: claude-desktop.list}\n    - apt_install: {package: claude-desktop}\n  remove:",
            "    - apt_repo:\n        file: claude-desktop.list\n        url: https://downloads.claude.ai/claude-desktop/apt/stable\n        suite: stable\n        components: [main]\n        keyring: claude-desktop-archive-keyring.asc\n        architectures: [amd64]\n  remove:",
        );
        let p = problems(&bad);
        assert!(
            p.iter().any(|m| m.contains("written by install, not by update")),
            "{p:?}"
        );
    }
}
