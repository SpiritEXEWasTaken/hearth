//! Lint rules for `kind: native` entries (a program installed into a person's home).
//!
//! Everything a native entry runs is a typed step, so these checks can say exactly what an entry
//! may contact and start: every address is https on a listed host, every variable exists before
//! it is used, programs come from a short list or from the user's own folders, and `remove`
//! can only name paths deep inside `.local/`.

use crate::catalog::Source;
use crate::model::{EntryKind, Fetch, FetchText, GpgVerify, IntegrityMethod, Run, Sha256Json, Step};
use std::collections::BTreeSet;

/// Programs a `run` step may start by bare name. Anything else must be a path under `{home}`
/// or `{scratch}`.
pub const RUN_ALLOWED: &[&str] = &["bash", "sh", "tar", "unzip", "uv", "pipx", "python3", "npm"];
/// Commands a native entry may say the host needs.
pub const NEEDS_ALLOWED: &[&str] = &[
    "curl", "gpg", "bash", "tar", "unzip", "python3", "git", "tmux", "npm", "bzip2",
];
/// Variables every step can use.
pub const BASE_VARS: &[&str] = &["home", "user", "scratch", "os", "arch"];

/// The host of an `https://` address; `None` for anything else (a port, user info, no host).
pub fn host_of(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty() && !host.contains('@') && !host.contains(':')).then_some(host)
}

/// The `{name}` placeholders in a string; `None` when a brace is left open or stray.
pub fn placeholders(text: &str) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find('{') {
        let after = &rest[i + 1..];
        let j = after.find('}')?;
        if after[..j].contains('{') {
            return None;
        }
        out.push(&after[..j]);
        rest = &after[j + 1..];
    }
    if rest.contains('}') { None } else { Some(out) }
}

struct Ctx<'a> {
    hosts: &'a [String],
}

impl Ctx<'_> {
    fn text(&self, which: &str, what: &str, t: &str, vars: &BTreeSet<String>, p: &mut dyn FnMut(String)) {
        match placeholders(t) {
            None => p(format!(
                "native.{which}: {what} has an unclosed or stray brace: {t}"
            )),
            Some(l) => {
                for v in l {
                    if !vars.contains(v) {
                        p(format!("native.{which}: {what} uses {{{v}}} before it exists"));
                    }
                }
            }
        }
    }

    fn url(&self, which: &str, url: &str, vars: &BTreeSet<String>, p: &mut dyn FnMut(String)) {
        self.text(which, "url", url, vars, p);
        if !host_of(url).is_some_and(|h| self.hosts.iter().any(|x| x == h)) {
            p(format!(
                "native.{which}: '{url}' is not https:// on one of native.hosts"
            ));
        }
    }
}

pub fn lint_native(s: &Source, p: &mut dyn FnMut(String)) {
    let e = &s.entry;
    if !s.compose.trim().is_empty() || !s.variants.is_empty() {
        p("a native entry has no compose.yaml or variants".into());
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
            p(format!("{field}: not used by native entries yet"));
        }
    }
    if e.notice.is_none() {
        p(
            "a native entry needs a notice: it installs a program on the server (say what it can do there)"
                .into(),
        );
    }
    if e.requirements
        .architectures
        .iter()
        .any(|a| a != "amd64" && a != "arm64")
    {
        p("native entries support amd64 and arm64 only".into());
    }
    debug_assert_eq!(e.kind, EntryKind::Native);
    let Some(n) = &e.native else {
        p("kind: native needs a native: section".into());
        return;
    };
    if n.hosts.is_empty() {
        p("native.hosts is empty".into());
    }
    for h in &n.hosts {
        if h.is_empty() || h.contains('/') || h.contains(':') || h.to_lowercase() != *h {
            p(format!("native.hosts: '{h}' must be a lowercase host name"));
        }
    }
    let ctx = Ctx { hosts: &n.hosts };
    if !host_of(&n.check_url).is_some_and(|h| n.hosts.iter().any(|x| x == h)) || n.check_url.contains('{') {
        p(format!(
            "native.check_url '{}' must be a plain https:// address on one of native.hosts",
            n.check_url
        ));
    }
    if n.integrity.text.trim().len() < 20 {
        p("native.integrity.text must say what is checked, against what (20+ characters)".into());
    }
    for c in &n.needs {
        if !NEEDS_ALLOWED.contains(&c.as_str()) {
            p(format!(
                "native.needs: '{c}' (allowed: {})",
                NEEDS_ALLOWED.join(", ")
            ));
        }
    }

    let mut verifies = false;
    for (which, steps) in [("install", &n.install), ("update", &n.update)] {
        if steps.is_empty() {
            p(format!("native.{which} has no steps"));
        }
        let mut vars: BTreeSet<String> = BASE_VARS.iter().map(|s| s.to_string()).collect();
        let mut fetched: BTreeSet<String> = BTreeSet::new();
        for (i, st) in steps.iter().enumerate() {
            let at = format!("{which}[{i}]");
            match st {
                Step::FetchText {
                    fetch_text: FetchText { url, var, pattern },
                } => {
                    ctx.url(&at, url, &vars, p);
                    if var.is_empty() || !var.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                        p(format!(
                            "native.{at}: var '{var}' must be lowercase letters and '_'"
                        ));
                    }
                    if BASE_VARS.contains(&var.as_str()) {
                        p(format!("native.{at}: var '{var}' is already a built-in variable"));
                    }
                    if pattern.len() < 4 || !pattern.starts_with('^') || !pattern.ends_with('$') {
                        p(format!(
                            "native.{at}: pattern must be anchored (^...$) and say what the text looks like"
                        ));
                    } else if regex_lite_is_open(pattern) {
                        p(format!(
                            "native.{at}: pattern '{pattern}' accepts anything (.* or .+); say what it looks like"
                        ));
                    }
                    vars.insert(var.clone());
                }
                Step::Fetch {
                    fetch: Fetch { url, name },
                } => {
                    ctx.url(&at, url, &vars, p);
                    if name.is_empty() || name.contains('/') || name.starts_with('.') {
                        p(format!("native.{at}: name '{name}' must be a plain file name"));
                    }
                    fetched.insert(name.clone());
                }
                Step::GpgVerify {
                    gpg_verify:
                        GpgVerify {
                            key,
                            fingerprint,
                            file,
                            sig,
                        },
                } => {
                    verifies = true;
                    if fingerprint.len() != 40
                        || !fingerprint
                            .chars()
                            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
                    {
                        p(format!(
                            "native.{at}: fingerprint must be 40 upper-case hex digits"
                        ));
                    }
                    for f in [key, file, sig] {
                        if !fetched.contains(f) {
                            p(format!(
                                "native.{at}: '{f}' isn't downloaded by an earlier fetch step"
                            ));
                        }
                    }
                }
                Step::Sha256Json {
                    sha256_json: Sha256Json { manifest, path, file },
                } => {
                    verifies = true;
                    if !fetched.contains(manifest) {
                        p(format!(
                            "native.{at}: '{manifest}' isn't downloaded by an earlier fetch step"
                        ));
                    }
                    ctx.text(&at, "path", path, &vars, p);
                    ctx.text(&at, "file", file, &vars, p);
                    if !(file.starts_with("{home}/") || file.starts_with("{scratch}/")) || file.contains("..")
                    {
                        p(format!("native.{at}: file must be under {{home}} or {{scratch}}"));
                    }
                }
                Step::Run { run: Run { argv } } => {
                    let Some(first) = argv.first() else {
                        p(format!("native.{at}: run needs a program"));
                        continue;
                    };
                    for a in argv {
                        ctx.text(&at, "argument", a, &vars, p);
                    }
                    let under = first.starts_with("{home}/") || first.starts_with("{scratch}/");
                    if !under && !RUN_ALLOWED.contains(&first.as_str()) {
                        p(format!(
                            "native.{at}: '{first}' isn't allowed (a path under {{home}} or {{scratch}}, or one of: {})",
                            RUN_ALLOWED.join(", ")
                        ));
                    }
                    if first.contains("..") {
                        p(format!("native.{at}: '..' in the program path"));
                    }
                }
            }
        }
    }
    let signs = n.install.iter().any(|x| matches!(x, Step::GpgVerify { .. }));
    if n.integrity.method != IntegrityMethod::Checksum && !verifies {
        p(
            "native.integrity names a signature, but no gpg_verify or sha256_json step checks anything"
                .into(),
        );
    }
    if n.integrity.method != IntegrityMethod::Checksum && !signs {
        p("native.integrity.method signature (or both) needs a gpg_verify step in install".into());
    }
    if n.version.is_empty()
        || !n.version[0].starts_with("{home}/")
        || n.version.iter().any(|a| a.contains(".."))
    {
        p("native.version: a command whose first word starts with {home}/".into());
    }
    if n.remove.is_empty() {
        p("native.remove is empty (list what the install put under .local/)".into());
    }
    for r in &n.remove {
        let bad = r.starts_with('/')
            || r.contains("..")
            || r.contains('{')
            || !r.starts_with(".local/")
            || r.trim_end_matches('/').matches('/').count() < 2;
        if bad {
            p(format!(
                "native.remove: '{r}' must be at least two parts deep under .local/ (like .local/share/claude), relative to the home folder"
            ));
        }
    }
    if let Some(sv) = &n.service {
        if sv.exec.is_empty()
            || !sv.exec[0].starts_with("{home}/")
            || sv.exec.iter().any(|a| a.contains(".."))
        {
            p("native.service.exec: first word must start with {home}/".into());
        }
        if sv.title.trim().is_empty() || sv.description.trim().is_empty() {
            p("native.service needs a title and a description".into());
        }
    }
}

/// A pattern that would accept any text.
fn regex_lite_is_open(p: &str) -> bool {
    let inner = p.trim_start_matches('^').trim_end_matches('$');
    matches!(inner, ".*" | ".+" | "(.*)" | "(.+)" | "[^]*")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert_eq!(
            host_of("https://downloads.claude.ai/x/y"),
            Some("downloads.claude.ai")
        );
        assert_eq!(host_of("http://a.b/x"), None);
        assert_eq!(host_of("https://a.b@evil.org/x"), None);
        assert_eq!(host_of("https://a.b:8080/x"), None);
        assert_eq!(host_of("https:///x"), None);
    }

    #[test]
    fn braces() {
        assert_eq!(placeholders("a{b}c{d}"), Some(vec!["b", "d"]));
        assert_eq!(placeholders("a{b"), None);
        assert_eq!(placeholders("a}b"), None);
        assert_eq!(placeholders("a{b{c}}"), None);
        assert_eq!(placeholders("plain"), Some(vec![]));
    }

    const GOOD: &str = r#"
id: com.anthropic.claude-code
name: Claude Code
summary: s
description: d
category: development
upstream: {website: "https://claude.com", source: "https://github.com/anthropics/claude-code"}
license: LicenseRef-Proprietary
icon: icon.svg
app_name: claude-code
kind: native
requirements: {ram_mb: 2048, data_mb: 500, architectures: [amd64, arm64]}
notice: "Installs the claude program for one Linux user. It can run commands and edit files as that user."
native:
  hosts: [downloads.claude.ai, claude.ai]
  check_url: https://downloads.claude.ai/claude-code-releases/latest
  integrity:
    method: both
    text: SHA-256 of the program from a manifest signed with Anthropic's release key
  needs: [curl, gpg, bash]
  install:
    - fetch_text: {url: "https://downloads.claude.ai/claude-code-releases/latest", var: version, pattern: '^[0-9]+\.[0-9]+\.[0-9]+$'}
    - fetch: {url: "https://downloads.claude.ai/keys/claude-code.asc", name: key.asc}
    - fetch: {url: "https://downloads.claude.ai/claude-code-releases/{version}/manifest.json", name: manifest.json}
    - fetch: {url: "https://downloads.claude.ai/claude-code-releases/{version}/manifest.json.sig", name: manifest.json.sig}
    - gpg_verify: {key: key.asc, fingerprint: 31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE, file: manifest.json, sig: manifest.json.sig}
    - fetch: {url: "https://claude.ai/install.sh", name: install.sh}
    - run: {argv: [bash, "{scratch}/install.sh", "{version}"]}
    - sha256_json: {manifest: manifest.json, path: "platforms.{os}-{arch}.checksum", file: "{home}/.local/share/claude/versions/{version}"}
  update:
    - run: {argv: ["{home}/.local/bin/claude", update]}
  version: ["{home}/.local/bin/claude", --version]
  remove: [.local/bin/claude, .local/share/claude]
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
        lint_native(&source(yaml), &mut |m| out.push(m));
        out
    }

    #[test]
    fn the_claude_code_shape_passes() {
        assert_eq!(problems(GOOD), Vec::<String>::new());
    }

    #[test]
    fn rejects_an_address_off_the_host_list() {
        let bad = GOOD.replace(
            "https://claude.ai/install.sh",
            "https://evil.example.org/install.sh",
        );
        let p = problems(&bad);
        assert!(
            p.iter()
                .any(|m| m.contains("not https:// on one of native.hosts")),
            "{p:?}"
        );
    }

    #[test]
    fn rejects_http_and_user_info_addresses() {
        let p = problems(&GOOD.replace("https://claude.ai/install.sh", "http://claude.ai/install.sh"));
        assert!(p.iter().any(|m| m.contains("not https://")), "{p:?}");
        let p = problems(&GOOD.replace(
            "https://claude.ai/install.sh",
            "https://claude.ai@evil.org/install.sh",
        ));
        assert!(p.iter().any(|m| m.contains("not https://")), "{p:?}");
    }

    #[test]
    fn a_variable_must_exist_before_use() {
        let bad = GOOD.replace("var: version", "var: ver");
        let p = problems(&bad);
        assert!(
            p.iter().any(|m| m.contains("{version} before it exists")),
            "{p:?}"
        );
    }

    #[test]
    fn update_steps_can_not_use_install_variables() {
        let bad = GOOD.replace(
            "- run: {argv: [\"{home}/.local/bin/claude\", update]}",
            "- run: {argv: [\"{home}/.local/bin/claude\", \"{version}\"]}",
        );
        let p = problems(&bad);
        assert!(
            p.iter()
                .any(|m| m.contains("update[0]") && m.contains("{version}")),
            "{p:?}"
        );
    }

    #[test]
    fn rejects_a_program_that_is_not_allowed() {
        let p = problems(&GOOD.replace("argv: [bash, ", "argv: [curl, "));
        assert!(p.iter().any(|m| m.contains("'curl' isn't allowed")), "{p:?}");
        let p = problems(&GOOD.replace("argv: [bash, ", "argv: [/bin/rm, "));
        assert!(p.iter().any(|m| m.contains("'/bin/rm' isn't allowed")), "{p:?}");
    }

    #[test]
    fn gpg_needs_files_it_downloaded_and_a_full_upper_case_fingerprint() {
        let p = problems(&GOOD.replace("key: key.asc,", "key: other.asc,"));
        assert!(
            p.iter().any(|m| m.contains("'other.asc' isn't downloaded")),
            "{p:?}"
        );
        let p = problems(&GOOD.replace("31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE", "31DDDE24"));
        assert!(p.iter().any(|m| m.contains("40 upper-case hex")), "{p:?}");
        let p = problems(&GOOD.replace(
            "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE",
            "31ddde24ddfab679f42d7bd2baa929ff1a7ecace",
        ));
        assert!(p.iter().any(|m| m.contains("40 upper-case hex")), "{p:?}");
    }

    #[test]
    fn a_signature_claim_needs_a_signature_step() {
        let bad = GOOD
            .replace("    - gpg_verify: {key: key.asc, fingerprint: 31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE, file: manifest.json, sig: manifest.json.sig}\n", "");
        let p = problems(&bad);
        assert!(p.iter().any(|m| m.contains("needs a gpg_verify step")), "{p:?}");
    }

    #[test]
    fn remove_stays_deep_inside_local() {
        for bad in [
            "/usr/bin/claude",
            ".claude",
            ".local",
            ".local/share",
            ".local/../.ssh",
            ".config/claude",
            "~/x",
            ".local/{user}/x",
        ] {
            let p = problems(&GOOD.replace(
                "remove: [.local/bin/claude, .local/share/claude]",
                &format!("remove: ['{bad}']"),
            ));
            assert!(p.iter().any(|m| m.contains("native.remove")), "{bad}: {p:?}");
        }
    }

    #[test]
    fn needs_a_notice_and_no_docker_fields() {
        let p = problems(&GOOD.replace("notice: \"Installs", "x_notice: \"Installs"));
        assert!(p.iter().any(|m| m.contains("needs a notice")), "{p:?}");
        let p = problems(&GOOD.replace(
            "kind: native\n",
            "kind: native\nports: [{env: P, port: 1, label: x}]\n",
        ));
        assert!(p.iter().any(|m| m.contains("ports: not used")), "{p:?}");
    }

    #[test]
    fn an_open_pattern_is_refused() {
        let p = problems(&GOOD.replace(r"'^[0-9]+\.[0-9]+\.[0-9]+$'", "'^.*$'"));
        assert!(p.iter().any(|m| m.contains("accepts anything")), "{p:?}");
    }

    #[test]
    fn service_exec_stays_in_the_home_folder() {
        let with = format!(
            "{GOOD}  service: {{title: Remote control, description: d, exec: [\"{{home}}/.local/bin/claude\", remote-control]}}\n"
        );
        assert_eq!(problems(&with), Vec::<String>::new());
        let bad = with.replace(
            "exec: [\"{home}/.local/bin/claude\"",
            "exec: [\"/usr/bin/claude\"",
        );
        assert!(problems(&bad).iter().any(|m| m.contains("native.service.exec")));
    }
}
