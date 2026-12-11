//! Native store entries: the steps of a `kind: native` entry, run as one Linux user.
//!
//! The store's CI checks the entry, but the helper does not trust it: every address, file name,
//! fingerprint and program is checked again here. Nothing runs as root, no shell is involved
//! (a step is an argument list), and everything happens in a scratch folder the helper makes,
//! owns, gives to the user and deletes afterwards.

use crate::helper::HelperConfig;
use hearth_core::proto::{self, NativeStep};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Longest one step may take (a big download, an installer).
const STEP_TIMEOUT: Duration = Duration::from_secs(900);
/// The version command: it must answer quickly.
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
/// Total wall time for one entry's steps.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(3600);
/// Most output kept from one step.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Most output lines shown in the job log for one step.
const SHOWN_LINES: usize = 20;

/// A Linux user a native entry may install for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub shell: String,
}

impl Person {
    /// `runuser -u <name> --` runs as the user with its groups and a clean environment.
    fn runuser() -> Option<PathBuf> {
        ["/usr/sbin/runuser", "/usr/bin/runuser", "/sbin/runuser"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
    }
}

/// Real people on this host: uid 1000 and up, not `nobody`, with a home folder.
pub fn people() -> Vec<Person> {
    let text = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    parse_people(&text)
        .into_iter()
        .filter(|p| Path::new(&p.home).is_dir())
        .collect()
}

fn parse_people(text: &str) -> Vec<Person> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            if f.len() < 7 {
                return None;
            }
            let uid: u32 = f[2].parse().ok()?;
            if !(1000..65534).contains(&uid) || f[0] == "nobody" {
                return None;
            }
            Some(Person {
                name: f[0].to_string(),
                uid,
                gid: f[3].parse().unwrap_or(uid),
                home: PathBuf::from(f[5]),
                shell: f[6].to_string(),
            })
        })
        .collect()
}

/// One person by name, checked to be a real, non-root account with a home folder.
pub fn person(name: &str) -> Result<Person, String> {
    if !proto::is_valid_user_name(name) {
        return Err(format!("'{name}' isn't a valid user name"));
    }
    let text = std::fs::read_to_string("/etc/passwd").map_err(|e| format!("/etc/passwd: {e}"))?;
    let p = parse_people(&text)
        .into_iter()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("'{name}' isn't a person's account on this server (uid 1000 and up)"))?;
    let home = &p.home;
    if !home.is_absolute() {
        return Err(format!("{name}'s home folder isn't a full path"));
    }
    match std::fs::metadata(home) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("{} isn't a folder", home.display())),
        Err(e) => return Err(format!("{}: {e}", home.display())),
    }
    if Person::runuser().is_none() {
        return Err("runuser (util-linux) is missing, so Hearth can't run a step as a user".into());
    }
    Ok(p)
}

// ----- a small matcher for the `fetch_text` pattern -----

#[derive(Debug, Clone, PartialEq, Eq)]
enum Atom {
    Lit(char),
    Any,
    Class { neg: bool, items: Vec<(char, char)> },
}

impl Atom {
    fn eat<'a>(&self, text: &'a [char]) -> Option<&'a [char]> {
        let first = *text.first()?;
        let ok = match self {
            Atom::Lit(c) => *c == first,
            Atom::Any => true,
            Atom::Class { neg, items } => {
                let inside = items.iter().any(|(a, b)| (*a..=*b).contains(&first));
                inside != *neg
            }
        };
        ok.then(|| &text[1..])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quant {
    One,
    Star,
    Plus,
    Opt,
}

/// Parses an anchored pattern (`^…$`): literals, `.`, `\d` `\w` `\.`, classes `[…]` and the
/// quantifiers `*` `+` `?`. Anything else is refused, so a pattern can never surprise the run.
fn parse_pattern(pattern: &str) -> Result<Vec<(Atom, Quant)>, String> {
    let inner = pattern
        .strip_prefix('^')
        .and_then(|p| p.strip_suffix('$'))
        .ok_or_else(|| format!("pattern '{pattern}' must start with ^ and end with $"))?;
    if inner.len() > 200 {
        return Err("the version pattern is too long".into());
    }
    let chars: Vec<char> = inner.chars().collect();
    let mut out: Vec<(Atom, Quant)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let atom = match chars[i] {
            '.' => Atom::Any,
            '\\' => {
                i += 1;
                match chars.get(i) {
                    Some('d') => Atom::Class {
                        neg: false,
                        items: vec![('0', '9')],
                    },
                    Some('w') => Atom::Class {
                        neg: false,
                        items: vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')],
                    },
                    Some(c) if "\\.-+*?^$()[]{}|/".contains(*c) => Atom::Lit(*c),
                    _ => return Err(format!("pattern '{pattern}' has an unknown escape")),
                }
            }
            '[' => {
                let mut j = i + 1;
                let neg = chars.get(j) == Some(&'^');
                if neg {
                    j += 1;
                }
                let mut items = Vec::new();
                loop {
                    let c = *chars
                        .get(j)
                        .ok_or_else(|| format!("pattern '{pattern}' has an unclosed ["))?;
                    if c == ']' {
                        break;
                    }
                    let c = if c == '\\' {
                        j += 1;
                        *chars
                            .get(j)
                            .ok_or_else(|| format!("pattern '{pattern}' has an unknown escape"))?
                    } else {
                        c
                    };
                    if chars.get(j + 1) == Some(&'-') && chars.get(j + 2) != Some(&']') {
                        let hi = *chars
                            .get(j + 2)
                            .ok_or_else(|| format!("pattern '{pattern}' has an open range"))?;
                        if hi < c {
                            return Err(format!("pattern '{pattern}' has a backwards range"));
                        }
                        items.push((c, hi));
                        j += 3;
                    } else {
                        items.push((c, c));
                        j += 1;
                    }
                }
                i = j;
                Atom::Class { neg, items }
            }
            '*' | '+' | '?' => {
                return Err(format!(
                    "pattern '{pattern}' has a quantifier without anything before it"
                ));
            }
            c => Atom::Lit(c),
        };
        i += 1;
        let quant = match chars.get(i) {
            Some('*') => {
                i += 1;
                Quant::Star
            }
            Some('+') => {
                i += 1;
                Quant::Plus
            }
            Some('?') => {
                i += 1;
                Quant::Opt
            }
            _ => Quant::One,
        };
        out.push((atom, quant));
        if out.len() > 60 {
            return Err("the version pattern is too long".into());
        }
    }
    Ok(out)
}

/// Does the whole (trimmed) text match the pattern?
pub fn pattern_matches(pattern: &str, text: &str) -> Result<bool, String> {
    let toks = parse_pattern(pattern)?;
    let text: Vec<char> = text.trim().chars().collect();
    // A version number is short; a longer answer is not what the entry expects.
    if text.is_empty() || text.len() > 120 {
        return Ok(false);
    }
    let mut fuel: u32 = 200_000;
    Ok(match_at(&toks, &text, &mut fuel))
}

fn match_at(toks: &[(Atom, Quant)], text: &[char], fuel: &mut u32) -> bool {
    if *fuel == 0 {
        return false;
    }
    *fuel -= 1;
    let Some(((atom, quant), rest)) = toks.split_first() else {
        return text.is_empty();
    };
    match quant {
        Quant::One => atom.eat(text).is_some_and(|t| match_at(rest, t, fuel)),
        Quant::Opt => match_at(rest, text, fuel) || atom.eat(text).is_some_and(|t| match_at(rest, t, fuel)),
        Quant::Star => more(atom, rest, text, fuel, true),
        Quant::Plus => more(atom, rest, text, fuel, false),
    }
}

/// `*` (may match nothing) and `+` (must match once).
fn more(atom: &Atom, rest: &[(Atom, Quant)], text: &[char], fuel: &mut u32, empty_ok: bool) -> bool {
    if empty_ok && match_at(rest, text, fuel) {
        return true;
    }
    match atom.eat(text) {
        Some(t) if t.len() < text.len() => match_at(rest, t, fuel) || more(atom, rest, t, fuel, true),
        _ => false,
    }
}

// ----- running a program as the user -----

struct Cmd<'a> {
    person: &'a Person,
    scratch: &'a Path,
}

impl Cmd<'_> {
    /// A command that runs as the person, in the scratch folder, with a small environment.
    fn command(&self, argv: &[String]) -> Result<Command, String> {
        let runuser = Person::runuser().ok_or("runuser (util-linux) is missing")?;
        let mut c = Command::new(runuser);
        c.arg("-u")
            .arg(&self.person.name)
            .arg("--")
            .args(argv)
            .current_dir(self.scratch)
            .env_clear()
            .env("HOME", &self.person.home)
            .env("USER", &self.person.name)
            .env("LOGNAME", &self.person.name)
            .env("SHELL", &self.person.shell)
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("TMPDIR", self.scratch)
            .env("HEARTH", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Ok(c)
    }

    async fn output(&self, argv: &[String], timeout: Duration) -> Result<(bool, String), String> {
        let mut c = self.command(argv)?;
        let child = c.spawn().map_err(|e| format!("cannot run {}: {e}", argv[0]))?;
        let out = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| format!("{} didn't finish within {} s", argv[0], timeout.as_secs()))?
            .map_err(|e| format!("{}: {e}", argv[0]))?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        if !err.trim().is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&err);
        }
        if text.len() > MAX_OUTPUT_BYTES {
            let cut = text.len() - MAX_OUTPUT_BYTES;
            text = text.chars().skip(cut).collect();
        }
        Ok((out.status.success(), text))
    }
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

/// Fills `{home}`, `{user}`, `{scratch}`, `{os}`, `{arch}` and the entry's own variables in.
fn expand(text: &str, vars: &[(String, String)]) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let j = after
            .find('}')
            .ok_or_else(|| format!("'{text}' has an unclosed brace"))?;
        let name = &after[..j];
        let value = vars
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .ok_or_else(|| format!("'{text}' uses {{{name}}}, which doesn't exist"))?;
        out.push_str(&value);
        rest = &after[j + 1..];
    }
    if rest.contains('}') {
        return Err(format!("'{text}' has a stray brace"));
    }
    out.push_str(rest);
    Ok(out)
}

fn check_address(url: &str, hosts: &[String]) -> Result<(), String> {
    let host = proto::https_host(url)
        .ok_or_else(|| format!("'{url}' isn't an https:// address with a plain host"))?;
    if !hosts.iter().any(|h| h == host) {
        return Err(format!("'{url}' isn't on one of the entry's hosts"));
    }
    Ok(())
}

/// Reads a file below the scratch folder, refusing symlinks and anything too large.
fn read_in_scratch(scratch: &Path, name: &str, max: u64) -> Result<Vec<u8>, String> {
    let path = scratch.join(name);
    let meta = std::fs::symlink_metadata(&path).map_err(|e| format!("{name}: {e}"))?;
    if !meta.is_file() || meta.len() > max {
        return Err(format!("{name} isn't a regular file of at most {max} bytes"));
    }
    std::fs::read(&path).map_err(|e| format!("{name}: {e}"))
}

/// A plain name inside the scratch folder, or a path inside the user's home or the scratch
/// folder (a checksum step may hash a file the installer just wrote, e.g. `{home}/.local/bin/x`).
fn file_path(cmd: &Cmd<'_>, name: &str) -> Result<PathBuf, String> {
    let path = if name.starts_with('/') {
        let p = PathBuf::from(name);
        if !p.starts_with(cmd.scratch) && !p.starts_with(&cmd.person.home) {
            return Err(format!("'{name}' is outside the home folder"));
        }
        if name.contains("..") {
            return Err(format!("'{name}' isn't a plain path"));
        }
        p
    } else {
        if !proto::is_valid_native_file_name(name) {
            return Err(format!("'{name}' isn't a plain file name"));
        }
        cmd.scratch.join(name)
    };
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => Ok(path),
        Ok(_) => Err(format!("{name} isn't a regular file")),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

/// SHA-256 of a file, in chunks.
fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// The value at a dotted path in a JSON document (`checks.0.sha256`, `files.x.sha`).
fn json_at<'a>(doc: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = doc;
    for part in path.split('.') {
        if part.is_empty() || part.len() > 100 {
            return None;
        }
        cur = match cur {
            Value::Object(m) => m.get(part)?,
            Value::Array(a) => a.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// Runs one entry's steps as the person and answers what happened.
pub async fn install(
    cfg: &HelperConfig,
    app: &str,
    user: &str,
    hosts: &[String],
    steps: &[NativeStep],
    out: &mut crate::helper::Out<'_>,
) -> Result<Value, String> {
    if !proto::is_valid_hearth_app_name(app) {
        return Err(format!("invalid app name '{app}'"));
    }
    if steps.is_empty() || steps.len() > proto::NATIVE_MAX_STEPS {
        return Err(format!(
            "a native entry needs 1 to {} steps",
            proto::NATIVE_MAX_STEPS
        ));
    }
    if hosts.is_empty() || hosts.len() > proto::NATIVE_MAX_HOSTS {
        return Err(format!(
            "a native entry lists 1 to {} hosts",
            proto::NATIVE_MAX_HOSTS
        ));
    }
    for h in hosts {
        if !proto::is_valid_native_host(h) {
            return Err(format!("'{h}' isn't a host name"));
        }
    }
    let person = person(user)?;
    check_steps(steps, &person)?;

    let scratch = make_scratch(cfg, app, &person)?;
    let cmd = Cmd {
        person: &person,
        scratch: &scratch,
    };
    let mut vars: Vec<(String, String)> = vec![
        ("home".into(), person.home.to_string_lossy().into_owned()),
        ("user".into(), person.name.clone()),
        ("scratch".into(), scratch.to_string_lossy().into_owned()),
        ("os".into(), "linux".into()),
        ("arch".into(), arch_name()),
    ];
    let total = tokio::time::Instant::now();
    let mut last_output = String::new();
    let result = run_steps(&cmd, steps, hosts, &mut vars, &mut last_output, out, total).await;
    // The scratch folder goes away even when a step fails: nothing is left in the user's home
    // except what the entry's own steps wrote there.
    let cleaned = std::fs::remove_dir_all(&scratch);
    if let Err(e) = result {
        return Err(match cleaned {
            Ok(()) => e,
            Err(e2) => format!("{e} (and {} couldn't be removed: {e2})", scratch.display()),
        });
    }
    Ok(json!({
        "app": app,
        "user": person.name,
        "steps": steps.len(),
        "last_output": tail(&last_output),
    }))
}

async fn run_steps(
    cmd: &Cmd<'_>,
    steps: &[NativeStep],
    hosts: &[String],
    vars: &mut Vec<(String, String)>,
    last_output: &mut String,
    out: &mut crate::helper::Out<'_>,
    total: tokio::time::Instant,
) -> Result<(), String> {
    for (i, step) in steps.iter().enumerate() {
        if total.elapsed() > TOTAL_TIMEOUT {
            return Err("the install took too long and Hearth stopped it".into());
        }
        let n = i + 1;
        match step {
            NativeStep::FetchText { url, var, pattern } => {
                let url = expand(url, vars)?;
                check_address(&url, hosts)?;
                out.progress(&format!("{n}/{}: reading {url}", steps.len())).await;
                let name = "fetched.txt";
                download(
                    cmd,
                    &url,
                    name,
                    proto::NATIVE_MAX_TEXT_BYTES as u64,
                    "text",
                    hosts,
                )
                .await?;
                let bytes = read_in_scratch(cmd.scratch, name, proto::NATIVE_MAX_TEXT_BYTES as u64)?;
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if !pattern_matches(pattern, &text)? {
                    return Err(format!(
                        "{url} didn't answer the expected text (pattern {pattern})"
                    ));
                }
                vars.retain(|(k, _)| k != var);
                vars.push((var.clone(), text.trim().to_string()));
            }
            NativeStep::Fetch { url, name } => {
                let url = expand(url, vars)?;
                check_address(&url, hosts)?;
                if !proto::is_valid_native_file_name(name) {
                    return Err(format!("'{name}' isn't a plain file name"));
                }
                out.progress(&format!("{n}/{}: downloading {name}", steps.len()))
                    .await;
                download(cmd, &url, name, proto::NATIVE_MAX_FETCH_BYTES, "file", hosts).await?;
            }
            NativeStep::GpgVerify {
                key,
                fingerprint,
                file,
                sig,
            } => {
                if !proto::is_valid_fingerprint(fingerprint) {
                    return Err(format!("'{fingerprint}' isn't a key fingerprint"));
                }
                out.progress(&format!("{n}/{}: checking the signature of {file}", steps.len()))
                    .await;
                let (key_path, file_path, sig_path) =
                    (file_path(cmd, key)?, file_path(cmd, file)?, file_path(cmd, sig)?);
                verify_signature(cmd, &key_path, &file_path, &sig_path, fingerprint).await?;
            }
            NativeStep::Sha256Json { manifest, path, file } => {
                out.progress(&format!("{n}/{}: checking the checksum of {file}", steps.len()))
                    .await;
                let manifest_path = file_path(cmd, manifest)?;
                let target = file_path(cmd, file)?;
                let bytes = std::fs::read(&manifest_path).map_err(|e| format!("{manifest}: {e}"))?;
                if bytes.len() > 4 * 1024 * 1024 {
                    return Err(format!("{manifest} is too large"));
                }
                let doc: Value =
                    serde_json::from_slice(&bytes).map_err(|e| format!("{manifest} isn't JSON: {e}"))?;
                let want = json_at(&doc, path)
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("{manifest} has no text at '{path}'"))?
                    .to_ascii_lowercase();
                if want.len() != 64 || !want.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(format!("{manifest} has no SHA-256 at '{path}'"));
                }
                let got = sha256_file(&target)?;
                if got != want {
                    return Err(format!(
                        "{file} doesn't match the checksum in {manifest} (expected {want}, got {got})"
                    ));
                }
            }
            NativeStep::Run { argv } => {
                let argv: Vec<String> = argv.iter().map(|a| expand(a, vars)).collect::<Result<_, _>>()?;
                let prog = argv.first().ok_or("a run step has no program")?;
                let prog = prog.as_str();
                let allowed = proto::is_allowed_native_program(prog)
                    || proto::is_native_program_path(
                        prog,
                        &cmd.person.home.to_string_lossy(),
                        &cmd.scratch.to_string_lossy(),
                    );
                if !allowed {
                    return Err(format!("Hearth refuses to run '{prog}'"));
                }
                if argv.len() > 40
                    || argv
                        .iter()
                        .any(|a| a.len() > 4096 || a.contains('\0') || a.contains('\n') || a.contains('\r'))
                {
                    return Err("a run step has an argument Hearth refuses".into());
                }
                out.progress(&format!(
                    "{n}/{}: running {}{}",
                    steps.len(),
                    prog,
                    argv.iter().skip(1).map(|a| format!(" {a}")).collect::<String>()
                ))
                .await;
                let (ok, text) = cmd.output(&argv, STEP_TIMEOUT).await?;
                *last_output = text.clone();
                if !ok {
                    let t = tail(&text);
                    return Err(if t.is_empty() {
                        format!("{prog} failed")
                    } else {
                        format!("{prog} failed:\n{t}")
                    });
                }
                if !text.trim().is_empty() {
                    out.progress(&tail(&text)).await;
                }
            }
        }
    }
    Ok(())
}

/// `curl` as the user, with the address re-checked: https only, no other host, a size limit.
async fn download(
    cmd: &Cmd<'_>,
    url: &str,
    name: &str,
    max: u64,
    kind: &str,
    hosts: &[String],
) -> Result<(), String> {
    let path = cmd.scratch.join(name);
    let argv: Vec<String> = vec![
        "curl".into(),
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
        "600".into(),
        "--max-filesize".into(),
        max.to_string(),
        "--output".into(),
        path.to_string_lossy().into_owned(),
        "--write-out".into(),
        "\nEFFECTIVE:%{url_effective}".into(),
        "--url".into(),
        url.to_string(),
    ];
    let (ok, out) = cmd.output(&argv, STEP_TIMEOUT).await?;
    if !ok {
        return Err(format!("downloading the {kind} failed: {}", tail(&out)));
    }
    // Redirects are allowed, but not to an unlisted host (curl's own allow-list only checks
    // the scheme): the address it ended on is checked here too.
    if let Some(end) = out.lines().rev().find_map(|l| l.strip_prefix("EFFECTIVE:")) {
        check_address(end.trim(), hosts)?;
    }
    let meta = std::fs::symlink_metadata(&path).map_err(|e| format!("{name}: {e}"))?;
    if !meta.is_file() || meta.len() > max {
        return Err(format!("{kind} is not a regular file of at most {max} bytes"));
    }
    Ok(())
}

/// Imports the key, checks its fingerprint, then checks the signature against it.
async fn verify_signature(
    cmd: &Cmd<'_>,
    key: &Path,
    file: &Path,
    sig: &Path,
    fingerprint: &str,
) -> Result<(), String> {
    let home = cmd.scratch.join("gnupg");
    std::fs::create_dir_all(&home).map_err(|e| format!("{}: {e}", home.display()))?;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", home.display()))?;
    // gpg runs as the user: it must be able to write its keyring into this folder.
    rustix::fs::chown(
        &home,
        Some(rustix::fs::Uid::from_raw(cmd.person.uid)),
        Some(rustix::fs::Gid::from_raw(cmd.person.gid)),
    )
    .map_err(|e| format!("{}: {e}", home.display()))?;
    let home_s = home.to_string_lossy().into_owned();
    // A keyring of its own, so the user's own keys never take part.
    let import = vec![
        "gpg".to_string(),
        "--batch".into(),
        "--no-tty".into(),
        "--homedir".into(),
        home_s.clone(),
        "--import".into(),
        key.to_string_lossy().into_owned(),
    ];
    let (ok, out) = cmd.output(&import, STEP_TIMEOUT).await?;
    if !ok {
        return Err(format!("the signing key couldn't be imported: {}", tail(&out)));
    }
    // Exactly the expected key (a keyring with the wrong key is refused).
    let fpr_argv = vec![
        "gpg".to_string(),
        "--batch".into(),
        "--no-tty".into(),
        "--with-colons".into(),
        "--fingerprint".into(),
        "--homedir".into(),
        home_s.clone(),
        "--list-keys".into(),
    ];
    let (ok, listing) = cmd.output(&fpr_argv, VERSION_TIMEOUT).await?;
    if !ok {
        return Err(format!("the imported key couldn't be read: {}", tail(&listing)));
    }
    let fingerprints: Vec<String> = listing
        .lines()
        .filter_map(|l| l.strip_prefix("fpr:"))
        .filter_map(|rest| rest.split(':').nth(8).map(str::to_string))
        .filter(|f| proto::is_valid_fingerprint(f))
        .collect();
    if fingerprints != [fingerprint.to_string()] {
        return Err(format!(
            "the key has fingerprint {} instead of {fingerprint}, so Hearth stopped",
            if fingerprints.is_empty() {
                "none".to_string()
            } else {
                fingerprints.join(", ")
            }
        ));
    }
    let verify = vec![
        "gpg".to_string(),
        "--batch".into(),
        "--no-tty".into(),
        "--homedir".into(),
        home_s,
        "--verify".into(),
        sig.to_string_lossy().into_owned(),
        file.to_string_lossy().into_owned(),
    ];
    let (ok, out) = cmd.output(&verify, STEP_TIMEOUT).await?;
    if !ok {
        return Err(format!(
            "the signature doesn't match the downloaded file: {}",
            tail(&out)
        ));
    }
    Ok(())
}

fn arch_name() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x64".into(),
        "aarch64" => "arm64".into(),
        other => other.into(),
    }
}

/// Which `{name}` placeholders a text uses, complained about when one isn't known yet.
fn check_text(at: &str, t: &str, vars: &[String]) -> Result<(), String> {
    let mut rest = t;
    while let Some(k) = rest.find('{') {
        let after = &rest[k + 1..];
        let j = after
            .find('}')
            .ok_or_else(|| format!("{at}: '{t}' has an unclosed brace"))?;
        let name = &after[..j];
        if !vars.iter().any(|v| v == name) {
            return Err(format!("{at}: '{t}' uses {{{name}}} before it exists"));
        }
        rest = &after[j + 1..];
    }
    Ok(())
}

/// Checks the whole step list before anything runs, so a bad entry fails with a clear message.
fn check_steps(steps: &[NativeStep], _person: &Person) -> Result<(), String> {
    let mut vars: Vec<String> = vec![
        "home".into(),
        "user".into(),
        "scratch".into(),
        "os".into(),
        "arch".into(),
    ];
    let mut files: Vec<String> = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let at = format!("step {}", i + 1);
        match step {
            NativeStep::FetchText { url, var, pattern } => {
                check_text(&at, url, &vars)?;
                if !proto::is_valid_native_var(var) {
                    return Err(format!("{at}: '{var}' isn't a variable name"));
                }
                pattern_matches(pattern, "").map_err(|e| format!("{at}: {e}"))?;
                vars.push(var.clone());
            }
            NativeStep::Fetch { url, name } => {
                check_text(&at, url, &vars)?;
                if !proto::is_valid_native_file_name(name) {
                    return Err(format!("{at}: '{name}' isn't a plain file name"));
                }
                files.push(name.clone());
            }
            NativeStep::GpgVerify {
                key,
                fingerprint,
                file,
                sig,
            } => {
                for f in [key, file, sig] {
                    if !files.iter().any(|x| x == f) {
                        return Err(format!("{at}: '{f}' isn't downloaded by an earlier step"));
                    }
                }
                if !proto::is_valid_fingerprint(fingerprint) {
                    return Err(format!("{at}: '{fingerprint}' isn't a key fingerprint"));
                }
            }
            NativeStep::Sha256Json { manifest, path, file } => {
                for f in [manifest, file] {
                    if !files.iter().any(|x| x == f) {
                        return Err(format!("{at}: '{f}' isn't downloaded by an earlier step"));
                    }
                }
                if path.is_empty() || path.len() > 200 {
                    return Err(format!("{at}: '{path}' isn't a path in the manifest"));
                }
            }
            NativeStep::Run { argv } => {
                let prog = argv
                    .first()
                    .ok_or_else(|| format!("{at}: a run step has no program"))?;
                check_text(&at, prog, &vars)?;
                // A path in the home folder or the scratch folder is filled in at run time;
                // anything else must be one of the known programs.
                if !prog.starts_with("{home}/")
                    && !prog.starts_with("{scratch}/")
                    && !vars.iter().any(|v| format!("{{{v}}}") == *prog)
                    && !proto::NATIVE_RUN_PROGRAMS.contains(&prog.as_str())
                {
                    return Err(format!("{at}: Hearth won't run '{prog}'"));
                }
                for a in argv {
                    check_text(&at, a, &vars)?;
                    if a.contains('\0') || a.contains('\n') || a.contains('\r') {
                        return Err(format!("{at}: a run argument has a line break or a NUL"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// A person's version command output, for the app page.
pub async fn version(user: &str, argv: &[String]) -> Result<Value, String> {
    let person = person(user)?;
    let prog = argv.first().ok_or("no version command")?;
    let allowed = proto::is_allowed_native_program(prog)
        || proto::is_native_program_path(prog, &person.home.to_string_lossy(), "");
    if !allowed {
        return Err(format!("Hearth refuses to run '{prog}'"));
    }
    let cmd = Cmd {
        person: &person,
        scratch: &person.home,
    };
    let (ok, out) = cmd.output(argv, VERSION_TIMEOUT).await?;
    let first = out.lines().find(|l| !l.trim().is_empty());
    Ok(json!({
        "ok": ok,
        "version": first.map(|l| l.trim().chars().take(120).collect::<String>()),
    }))
}

/// Which of `commands` this person can run (`runuser sh -c 'command -v …'` would be a shell, so
/// each one is looked up in the fixed PATH instead, plus the two program folders most tools use).
pub fn check_tools(user: &str, commands: &[String]) -> Result<Value, String> {
    let person = person(user)?;
    let mut found = serde_json::Map::new();
    for c in commands.iter().take(20) {
        if !proto::NATIVE_NEEDS.contains(&c.as_str()) {
            return Err(format!("'{c}' isn't a command a native entry may need"));
        }
        let mut paths: Vec<PathBuf> = vec![
            PathBuf::from("/usr/local/bin").join(c),
            PathBuf::from("/usr/bin").join(c),
            PathBuf::from("/bin").join(c),
            PathBuf::from("/usr/sbin").join(c),
            PathBuf::from("/sbin").join(c),
        ];
        paths.push(person.home.join(".local/bin").join(c));
        let hit = paths.into_iter().find(|p| is_executable(p));
        found.insert(c.clone(), json!(hit.map(|p| p.to_string_lossy().into_owned())));
    }
    Ok(json!({ "tools": found }))
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Removes the entry's `remove` paths from the person's home (nothing above `.local/`).
pub fn remove_paths(user: &str, paths: &[String]) -> Result<Value, String> {
    let person = person(user)?;
    if paths.len() > 20 {
        return Err("too many paths to remove".into());
    }
    let mut removed: Vec<String> = Vec::new();
    for p in paths {
        if !proto::is_valid_native_remove_path(p) {
            return Err(format!("'{p}' isn't a path Hearth removes"));
        }
        let full = person.home.join(p);
        // Belt and braces: the result must stay below the home folder.
        if !full.starts_with(&person.home) || !full.starts_with(person.home.join(".local")) {
            return Err(format!("'{p}' is outside the home folder's .local"));
        }
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{p}: {e}")),
        };
        let r = if meta.is_dir() {
            std::fs::remove_dir_all(&full)
        } else {
            std::fs::remove_file(&full)
        };
        r.map_err(|e| format!("{p}: {e}"))?;
        removed.push(p.clone());
    }
    Ok(json!({ "user": person.name, "removed": removed }))
}

/// Does the permission mode of a folder (`0o755` and so on) let this person enter it?
fn may_enter(mode: u32, owner: u32, group: u32, person: &Person) -> bool {
    const X: u32 = 0o1;
    if person.uid == 0 {
        return true;
    }
    if owner == person.uid {
        mode & (X << 6) != 0
    } else if group == person.gid {
        mode & (X << 3) != 0
    } else {
        mode & X != 0
    }
}

/// The steps run as the person with the scratch folder as their working folder, so every folder
/// above it must let them in. A data folder such as `/var/lib/hearth` (0750 hearth:hearth) does not,
/// and curl then fails with "Failure writing output to destination" — say it plainly instead.
fn check_reachable(dir: &Path, person: &Person) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    for a in dir.ancestors() {
        let meta = std::fs::metadata(a).map_err(|e| format!("{}: {e}", a.display()))?;
        if !may_enter(meta.mode() & 0o777, meta.uid(), meta.gid(), person) {
            return Err(format!(
                "{} can't enter {}: the scratch folder must be reachable by that user",
                person.name,
                a.display()
            ));
        }
    }
    Ok(())
}

/// A scratch folder for this install, owned by the person and empty.
fn make_scratch(cfg: &HelperConfig, app: &str, person: &Person) -> Result<PathBuf, String> {
    std::fs::create_dir_all(&cfg.native_scratch_dir)
        .map_err(|e| format!("{}: {e}", cfg.native_scratch_dir.display()))?;
    std::fs::set_permissions(&cfg.native_scratch_dir, std::fs::Permissions::from_mode(0o711))
        .map_err(|e| format!("{}: {e}", cfg.native_scratch_dir.display()))?;
    check_reachable(&cfg.native_scratch_dir, person)?;
    let mut buf = [0u8; 6];
    getrandom::fill(&mut buf).map_err(|e| e.to_string())?;
    let dir = cfg.native_scratch_dir.join(format!("{app}-{}", hex::encode(buf)));
    std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    rustix::fs::chown(
        &dir,
        Some(rustix::fs::Uid::from_raw(person.uid)),
        Some(rustix::fs::Gid::from_raw(person.gid)),
    )
    .map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_enterable_when_the_person_is_covered() {
        let p = Person {
            name: "u".into(),
            uid: 1000,
            gid: 1000,
            home: "/home/u".into(),
            shell: "/bin/bash".into(),
        };
        // Owner, group and other, each with and without the execute bit.
        assert!(may_enter(0o700, 1000, 1000, &p));
        assert!(!may_enter(0o600, 1000, 1000, &p));
        assert!(may_enter(0o050, 0, 1000, &p));
        assert!(!may_enter(0o040, 0, 1000, &p));
        assert!(may_enter(0o011, 0, 0, &p));
        assert!(!may_enter(0o010, 0, 0, &p));
        // The owner's bit does not count for somebody else.
        assert!(!may_enter(0o700, 1001, 1000, &p));
        // root enters anything.
        let root = Person { uid: 0, ..p };
        assert!(may_enter(0o000, 0, 0, &root));
    }

    #[test]
    fn patterns_match_version_text() {
        assert_eq!(pattern_matches("^[0-9]+\\.[0-9]+\\.[0-9]+$", "2.0.14"), Ok(true));
        assert_eq!(
            pattern_matches("^[0-9]+\\.[0-9]+\\.[0-9]+$", "2.0.14-beta"),
            Ok(false)
        );
        assert_eq!(
            pattern_matches("^[0-9]+\\.[0-9]+\\.[0-9]+$", " 2.0.14\n"),
            Ok(true)
        );
        assert_eq!(pattern_matches("^v[0-9]+$", "v12"), Ok(true));
        assert_eq!(pattern_matches("^v[0-9]+$", "V12"), Ok(false));
        assert_eq!(pattern_matches("^[a-z0-9._-]+$", "claude-2.0.14_x"), Ok(true));
        assert_eq!(pattern_matches("^\\d+\\.\\d+$", "3.4"), Ok(true));
        assert_eq!(pattern_matches("^[^0-9]+$", "abc"), Ok(true));
        assert_eq!(pattern_matches("^[^0-9]+$", "a1c"), Ok(false));
        assert_eq!(pattern_matches("^a?b$", "b"), Ok(true));
        assert_eq!(pattern_matches("^a?b$", "ab"), Ok(true));
        assert_eq!(pattern_matches("^a*b$", "aaab"), Ok(true));
        assert_eq!(pattern_matches("^a*b$", "b"), Ok(true));
    }

    #[test]
    fn patterns_are_anchored_and_small() {
        assert!(pattern_matches("v[0-9]+", "v1").is_err());
        assert!(pattern_matches("^[0-9+$", "1").is_err());
        assert!(pattern_matches("^*$", "x").is_err());
        assert!(pattern_matches("^a$", &"9".repeat(200)).is_ok());
        assert_eq!(pattern_matches("^a$", &"9".repeat(200)), Ok(false));
        // No runaway backtracking: a hostile pattern still answers quickly.
        assert!(pattern_matches("^[0-9]*[0-9]*[0-9]*$", &"1".repeat(110)).is_ok());
    }

    #[test]
    fn people_skip_system_accounts() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\n\
                      hearth:x:998:998::/var/lib/hearth:/usr/sbin/nologin\n\
                      nobody:x:65534:65534::/nonexistent:/usr/sbin/nologin\n\
                      jarvis:x:1000:1000::/home/jarvis:/bin/bash\n\
                      guest:x:1001:1001::/home/guest:/bin/sh\n";
        let p = parse_people(passwd);
        let names: Vec<&str> = p.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, vec!["jarvis", "guest"]);
        assert_eq!(p[0].uid, 1000);
        assert_eq!(p[0].gid, 1000);
        assert_eq!(p[0].home, PathBuf::from("/home/jarvis"));
    }

    #[test]
    fn steps_are_checked_before_anything_runs() {
        let person = Person {
            name: "jarvis".into(),
            uid: 1000,
            gid: 1000,
            home: PathBuf::from("/home/jarvis"),
            shell: "/bin/bash".into(),
        };
        let ok = vec![
            NativeStep::Fetch {
                url: "https://a.com/install.sh".into(),
                name: "install.sh".into(),
            },
            NativeStep::Run {
                argv: vec!["bash".into(), "install.sh".into()],
            },
        ];
        assert_eq!(check_steps(&ok, &person), Ok(()));

        let unknown_program = vec![NativeStep::Run {
            argv: vec!["curl".into()],
        }];
        assert!(check_steps(&unknown_program, &person).is_err());

        let missing_file = vec![NativeStep::GpgVerify {
            key: "key.asc".into(),
            fingerprint: "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE".into(),
            file: "manifest.json".into(),
            sig: "manifest.json.sig".into(),
        }];
        assert!(check_steps(&missing_file, &person).is_err());

        let bad_var = vec![NativeStep::FetchText {
            url: "https://a.com/latest".into(),
            var: "version".into(),
            pattern: "latest".into(),
        }];
        assert!(check_steps(&bad_var, &person).is_err());

        let uses_var_early = vec![NativeStep::Fetch {
            url: "https://a.com/{version}/x".into(),
            name: "x.sh".into(),
        }];
        assert!(check_steps(&uses_var_early, &person).is_err());
    }

    #[test]
    fn addresses_must_be_on_the_entry_hosts() {
        let hosts = vec!["downloads.claude.ai".to_string()];
        assert_eq!(check_address("https://downloads.claude.ai/x", &hosts), Ok(()));
        assert!(check_address("https://evil.com/x", &hosts).is_err());
        assert!(check_address("http://downloads.claude.ai/x", &hosts).is_err());
        assert!(check_address("https://downloads.claude.ai:8443/x", &hosts).is_err());
    }

    #[test]
    fn json_paths_walk_objects_and_arrays() {
        let doc: Value = serde_json::json!({"checks": [{"sha256": "abc"}], "v": "1.2.3"});
        assert_eq!(json_at(&doc, "v"), Some(&Value::String("1.2.3".into())));
        assert_eq!(
            json_at(&doc, "checks.0.sha256"),
            Some(&Value::String("abc".into()))
        );
        assert_eq!(json_at(&doc, "checks.9.sha256"), None);
        assert_eq!(json_at(&doc, "v.x"), None);
    }

    #[test]
    fn scratch_names_are_plain() {
        let person = Person {
            name: "jarvis".into(),
            uid: 1000,
            gid: 1000,
            home: PathBuf::from("/home/jarvis"),
            shell: "/bin/bash".into(),
        };
        let cmd = Cmd {
            person: &person,
            scratch: Path::new("/nonexistent"),
        };
        assert!(file_path(&cmd, "a.sh").is_err());
        assert!(file_path(&cmd, "../a.sh").is_err());
        assert!(file_path(&cmd, "a/b").is_err());
        // A path in the home folder or the scratch folder, never anywhere else.
        assert!(file_path(&cmd, "/etc/passwd").is_err());
        assert!(file_path(&cmd, "/home/jarvis/.local/bin/../x").is_err());
    }

    #[test]
    fn tail_keeps_the_end() {
        let text: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let t = tail(&text);
        assert!(t.starts_with('…'));
        assert!(t.contains("line 30"));
        assert!(!t.contains("line 5\n"));
    }

    /// The store linter and the helper must accept the same commands. When they drift, an entry
    /// that passes `hearth-store lint` makes the helper refuse the check for every need, and the
    /// person is told to install tools that are already there.
    #[test]
    fn store_and_helper_accept_the_same_needs() {
        use std::collections::BTreeSet;
        let helper: BTreeSet<&str> = hearth_core::proto::NATIVE_NEEDS.iter().copied().collect();
        let store: BTreeSet<&str> = hearth_store::lint_native::NEEDS_ALLOWED.iter().copied().collect();
        assert_eq!(
            helper, store,
            "NATIVE_NEEDS and NEEDS_ALLOWED must list the same commands"
        );
    }
}
