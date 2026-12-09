//! Off-box backups: restic runs as root with a fixed program path and a fixed argument list.
//!
//! - Target secrets (`RESTIC_PASSWORD`, B2 keys) live in root-only files under
//!   `<offbox_dir>/secrets`, so the daemon never reads them back.
//! - Backups are streamed into restic with `--stdin`, so the repository never stores host paths.
//! - Every app and file name is validated before it becomes a path, and local archives must stay
//!   inside `<backups_dir>/<app>`.

use crate::helper::{HelperConfig, Out};
use crate::helper_apps::compose_config;
use hearth_core::proto;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const ALLOWED_KEYS: &[&str] = &["RESTIC_PASSWORD", "B2_ACCOUNT_ID", "B2_ACCOUNT_KEY"];
const MAX_VALUE_BYTES: usize = 4096;

fn secrets_dir(cfg: &HelperConfig) -> PathBuf {
    cfg.offbox_dir.join("secrets")
}

fn secret_file(cfg: &HelperConfig, target: &str) -> Result<PathBuf, String> {
    if !proto::is_valid_offbox_target(target) {
        return Err("invalid target id".into());
    }
    Ok(secrets_dir(cfg).join(format!("{target}.env")))
}

fn ensure_dir(path: &Path, mode: u32) -> Result<(), String> {
    if !path.exists() {
        fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// Writes a target's environment file (0600, root). Values never go into logs.
pub fn write_secret(cfg: &HelperConfig, target: &str, values: &[(String, String)]) -> Result<Value, String> {
    let file = secret_file(cfg, target)?;
    ensure_dir(&cfg.offbox_dir, 0o700)?;
    ensure_dir(&secrets_dir(cfg), 0o700)?;
    let mut seen = BTreeMap::new();
    for (k, v) in values {
        if !ALLOWED_KEYS.contains(&k.as_str()) {
            return Err(format!("unknown secret '{k}'"));
        }
        if v.is_empty() || v.len() > MAX_VALUE_BYTES || v.chars().any(|c| c.is_control()) {
            return Err(format!(
                "secret '{k}' is empty, too long or has control characters"
            ));
        }
        seen.insert(k.clone(), v.clone());
    }
    if !seen.contains_key("RESTIC_PASSWORD") {
        return Err("the restic password is missing".into());
    }
    let mut text = String::new();
    for (k, v) in &seen {
        if v.contains('\n') || v.contains('\r') || v.contains('\0') {
            return Err(format!("secret '{k}' has a line break"));
        }
        text.push_str(k);
        text.push('=');
        text.push_str(v);
        text.push('\n');
    }
    let tmp = file.with_extension("env.partial");
    fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, &file).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(json!({ "target": target, "stored": true }))
}

pub fn drop_secret(cfg: &HelperConfig, target: &str) -> Result<Value, String> {
    let file = secret_file(cfg, target)?;
    match fs::remove_file(&file) {
        Ok(()) => Ok(json!({ "removed": true })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({ "removed": false })),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

/// The restic program: a fixed path, owned by root (or the helper user in tests), never
/// writable by group or others, so PATH tricks and swaps by a weaker user are out.
fn restic_path(cfg: &HelperConfig) -> Result<PathBuf, String> {
    let candidates = [cfg.restic_bin.clone(), PathBuf::from("/usr/local/bin/restic")];
    for p in candidates {
        let Ok(meta) = fs::metadata(&p) else { continue };
        if !meta.is_file() || meta.mode() & 0o111 == 0 || meta.mode() & 0o022 != 0 {
            continue;
        }
        return Ok(p);
    }
    Err("restic is not installed (Hearth can install it from the Backups page)".into())
}

fn target_env(cfg: &HelperConfig, target: &str) -> Result<BTreeMap<String, String>, String> {
    let file = secret_file(cfg, target)?;
    let text = fs::read_to_string(&file).map_err(|e| {
        format!(
            "target '{target}' has no stored credentials ({}): {e}",
            file.display()
        )
    })?;
    let mut env = BTreeMap::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if ALLOWED_KEYS.contains(&k) && !v.is_empty() {
            env.insert(k.to_string(), v.to_string());
        }
    }
    if !env.contains_key("RESTIC_PASSWORD") {
        return Err(format!("target '{target}' has no restic password"));
    }
    ensure_dir(&cfg.offbox_dir, 0o700)?;
    ensure_dir(&cfg.offbox_dir.join("cache"), 0o700)?;
    ensure_dir(&cfg.offbox_dir.join("tmp"), 0o700)?;
    env.insert(
        "RESTIC_CACHE_DIR".into(),
        cfg.offbox_dir.join("cache").display().to_string(),
    );
    env.insert("TMPDIR".into(), cfg.offbox_dir.join("tmp").display().to_string());
    env.insert("HOME".into(), cfg.offbox_dir.display().to_string());
    Ok(env)
}

fn restic_command(cfg: &HelperConfig, target: &str, repo: &str, args: &[&str]) -> Result<Command, String> {
    if !proto::is_valid_offbox_repo(repo) {
        return Err("invalid repository".into());
    }
    let bin = restic_path(cfg)?;
    let env = target_env(cfg, target)?;
    let mut cmd = Command::new(bin);
    cmd.args(args);
    cmd.env_clear();
    cmd.env("RESTIC_REPOSITORY", repo);
    for (k, v) in env {
        cmd.env(k, v);
    }
    Ok(cmd)
}

fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(4);
    let t = lines[start..].join(" | ");
    t.chars().take(600).collect()
}

async fn plain(cfg: &HelperConfig, target: &str, repo: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = restic_command(cfg, target, repo, args)?;
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("cannot run restic: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(format!(
            "restic {}: {}",
            args.first().copied().unwrap_or("?"),
            tail(&stderr)
        ));
    }
    Ok(stdout)
}

pub async fn restic_version(cfg: &HelperConfig) -> Result<Value, String> {
    let bin = restic_path(cfg)?;
    let out = Command::new(&bin)
        .arg("version")
        .env_clear()
        .output()
        .await
        .map_err(|e| format!("cannot run restic: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "restic version failed: {}",
            tail(&String::from_utf8_lossy(&out.stderr))
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let version = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("unknown")
        .to_string();
    Ok(json!({ "path": bin.display().to_string(), "version": version }))
}

pub async fn init(cfg: &HelperConfig, target: &str, repo: &str, out: &mut Out<'_>) -> Result<Value, String> {
    out.progress(&format!("checking the repository {repo}")).await;
    match plain(cfg, target, repo, &["init"]).await {
        Ok(_) => Ok(json!({ "created": true })),
        Err(e) => {
            let lower = e.to_lowercase();
            if lower.contains("already initialized") || lower.contains("config file already exists") {
                Ok(json!({ "created": false }))
            } else {
                Err(e)
            }
        }
    }
}

pub async fn snapshots(cfg: &HelperConfig, target: &str, repo: &str) -> Result<Value, String> {
    let text = plain(cfg, target, repo, &["snapshots", "--json"]).await?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("restic snapshots: {e}"))?;
    Ok(v)
}

/// `restic forget <snapshot> --prune`: removes one snapshot and the data only it used.
pub async fn forget(
    cfg: &HelperConfig,
    target: &str,
    repo: &str,
    snapshot: &str,
    out: &mut Out<'_>,
) -> Result<Value, String> {
    if snapshot == "latest" || !proto::is_valid_restic_snapshot(snapshot) {
        return Err("invalid snapshot id".into());
    }
    out.progress(&format!("deleting snapshot {snapshot} and freeing its space"))
        .await;
    plain(cfg, target, repo, &["forget", snapshot, "--prune"]).await?;
    Ok(json!({ "deleted": snapshot }))
}

fn inside_backups(cfg: &HelperConfig, app: &str, file: &str) -> Result<PathBuf, String> {
    if !proto::is_valid_hearth_app_name(app) {
        return Err("invalid app name".into());
    }
    if !proto::is_valid_backup_name(file) {
        return Err("invalid backup file name".into());
    }
    let dir = cfg.backups_dir.join(app);
    let path = dir.join(file);
    let canon = fs::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let root =
        fs::canonicalize(&cfg.backups_dir).map_err(|e| format!("{}: {e}", cfg.backups_dir.display()))?;
    if !canon.starts_with(&root) {
        return Err("backup file is outside the backup folder".into());
    }
    Ok(canon)
}

/// The name an archive gets inside a snapshot. It must be a single path element: restic 0.18 fails
/// with "unable to save snapshot: open /hearth" when `--stdin-filename` contains a `/`, because it
/// then looks up the parent folders on the host.
fn snapshot_name(app: &str, file: &str) -> String {
    format!("hearth-{app}--{file}")
}

/// `restic backup --stdin --stdin-filename hearth-<app>--<file>`, fed from the local archive.
pub async fn backup(
    cfg: &HelperConfig,
    target: &str,
    repo: &str,
    app: &str,
    file: &str,
    out: &mut Out<'_>,
) -> Result<Value, String> {
    let path = inside_backups(cfg, app, file)?;
    let stdin = fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let size = stdin.metadata().map(|m| m.len()).unwrap_or(0);
    out.progress(&format!("uploading {file} ({} MiB)", size / (1024 * 1024)))
        .await;
    let repo_path = snapshot_name(app, file);
    let app_tag = format!("hearth-app:{app}");
    let file_tag = format!("hearth-file:{file}");
    let mut cmd = restic_command(
        cfg,
        target,
        repo,
        &[
            "backup",
            "--stdin",
            "--stdin-filename",
            &repo_path,
            "--tag",
            &app_tag,
            "--tag",
            &file_tag,
            "--json",
        ],
    )?;
    cmd.stdin(Stdio::from(stdin));
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("cannot run restic: {e}"))?;
    let stdout = child.stdout.take().ok_or("cannot read restic output")?;
    let stderr = child.stderr.take().ok_or("cannot read restic errors")?;

    let mut stdout_lines = BufReader::new(stdout).lines();
    let stderr_task = tokio::spawn(async move {
        let mut all = String::new();
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            all.push_str(&l);
            all.push('\n');
            if all.len() > 16_000 {
                all = all.chars().skip(4_000).collect();
            }
        }
        all
    });

    let mut summary = Value::Null;
    let mut last_percent = -5i64;
    while let Ok(Some(line)) = stdout_lines.next_line().await {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match v.get("message_type").and_then(Value::as_str) {
            Some("status") => {
                let pct = v
                    .get("percent_done")
                    .and_then(Value::as_f64)
                    .map(|p| (p * 100.0) as i64)
                    .unwrap_or(0);
                if pct >= 100 {
                    out.progress("upload complete, saving the snapshot").await;
                } else if pct - last_percent >= 5 && pct > 0 {
                    last_percent = pct;
                    out.progress(&format!("{pct}% uploaded")).await;
                }
            }
            Some("summary") => summary = v,
            Some("error") => {
                let msg = v
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("restic reported an error");
                out.progress(&format!("restic: {msg}")).await;
            }
            _ => {}
        }
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    let err_text = stderr_task.await.unwrap_or_default();
    if !status.success() {
        return Err(format!("restic backup failed: {}", tail(&err_text)));
    }
    Ok(json!({
        "snapshot": summary.get("snapshot_id").cloned().unwrap_or(Value::Null),
        "data_added": summary.get("data_added").cloned().unwrap_or(Value::Null),
    }))
}

/// `restic dump <snapshot> /hearth-<app>--<file>` straight into the app's backup folder.
pub async fn restore(
    cfg: &HelperConfig,
    target: &str,
    repo: &str,
    app: &str,
    snapshot: &str,
    file: &str,
    out: &mut Out<'_>,
) -> Result<Value, String> {
    if !proto::is_valid_hearth_app_name(app) {
        return Err("invalid app name".into());
    }
    if !proto::is_valid_backup_name(file) {
        return Err("invalid backup file name".into());
    }
    if !proto::is_valid_restic_snapshot(snapshot) {
        return Err("invalid snapshot id".into());
    }
    let dir = cfg.backups_dir.join(app);
    ensure_dir(&cfg.backups_dir, 0o700)?;
    ensure_dir(&dir, 0o700)?;
    let short = &snapshot[..snapshot.len().min(12)];
    let dest_name = format!("{app}-offbox-{short}.tar.gz");
    if !proto::is_valid_backup_name(&dest_name) {
        return Err("invalid restore file name".into());
    }
    let dest = dir.join(&dest_name);
    let tmp = dir.join(format!(".{dest_name}.partial"));
    out.progress(&format!("restoring {dest_name} from {repo}")).await;
    let stdout = fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    let repo_path = format!("/{}", snapshot_name(app, file));
    let mut cmd = restic_command(cfg, target, repo, &["dump", snapshot, &repo_path])?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::piped());
    let out_res = cmd.output().await;
    let out_res = match out_res {
        Ok(o) => o,
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(format!("cannot run restic: {e}"));
        }
    };
    if !out_res.status.success() {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "restic dump failed: {}",
            tail(&String::from_utf8_lossy(&out_res.stderr))
        ));
    }
    fs::rename(&tmp, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let size = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    out.progress(&format!("restored {dest_name} ({} MiB)", size / (1024 * 1024)))
        .await;
    Ok(json!({ "file": dest_name, "size_bytes": size }))
}

/// What a backup of this app would include (bind mounts only), and what the media rules skip.
pub async fn scan(
    cfg: &HelperConfig,
    app: &str,
    exclude_host_prefixes: &[String],
    out: &mut Out<'_>,
) -> Result<Value, String> {
    if !proto::is_valid_hearth_app_name(app) {
        return Err("invalid app name".into());
    }
    let config = compose_config(cfg, app).await?;
    let mut sources = Vec::new();
    let mut excluded = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(services) = config.get("services").and_then(Value::as_object) {
        for (_svc, s) in services {
            for v in s.get("volumes").and_then(Value::as_array).into_iter().flatten() {
                if v.get("type").and_then(Value::as_str) != Some("bind") {
                    continue;
                }
                let source = v.get("source").and_then(Value::as_str).unwrap_or_default();
                if source.is_empty() || source.starts_with("/proc") || source.starts_with("/sys") {
                    continue;
                }
                if !Path::new(source).exists() || !seen.insert(source.to_string()) {
                    continue;
                }
                if exclude_host_prefixes
                    .iter()
                    .any(|p| source == p || source.starts_with(&format!("{p}/")))
                {
                    excluded.push(source.to_string());
                    continue;
                }
                sources.push(source.to_string());
            }
        }
    }
    let mut bytes = 0u64;
    for source in &sources {
        out.progress(&format!("measuring {source}")).await;
        bytes += dir_bytes(Path::new(source), exclude_host_prefixes);
    }
    out.progress(&format!(
        "about {} MiB, with {} path(s) skipped",
        bytes / (1024 * 1024),
        excluded.len()
    ))
    .await;
    Ok(json!({ "bytes": bytes, "paths": sources, "excluded": excluded }))
}

fn dir_bytes(path: &Path, excluded: &[String]) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        let s = p.display().to_string();
        if excluded
            .iter()
            .any(|e| s == *e || s.starts_with(&format!("{e}/")))
        {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            if let Ok(rd) = fs::read_dir(&p) {
                for entry in rd.flatten() {
                    stack.push(entry.path());
                }
            }
        } else if meta.is_file() {
            total += meta.len();
        }
    }
    total
}
