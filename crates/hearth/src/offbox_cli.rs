//! `hearth offbox …`: off-box backups from the CLI.
//!
//! The CLI never sees a target's restic password: the daemon creates one and shows it once when
//! the target is added. For B2 the application key is read from stdin (`--key-stdin`), so it never
//! lands in the shell history.

use crate::changes::{confirm, follow};
use crate::cli::{GlobalArgs, OffboxCmd};
use crate::client::Client;
use crate::render;
use hearth_core::model::JobRef;
use hearth_core::output::Envelope;
use hearth_core::{Error, ExitCode};
use serde_json::{Value, json};
use std::io::IsTerminal;

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~@".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn print_json<T: serde::Serialize>(data: &T) {
    println!(
        "{}",
        serde_json::to_string(&Envelope::success(data)).unwrap_or_default()
    );
}

fn read_secret_from_stdin() -> Result<String, Error> {
    if std::io::stdin().is_terminal() {
        return Err(Error::Usage(
            "--key-stdin reads the B2 application key from a pipe, e.g. `pass show b2 | hearth offbox target-add … --key-stdin`"
                .into(),
        ));
    }
    let mut s = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
        .map_err(|e| Error::Usage(format!("reading the key: {e}")))?;
    let key = s.trim().to_string();
    if key.is_empty() {
        return Err(Error::Usage("no application key was given on stdin".into()));
    }
    Ok(key)
}

fn bytes(n: u64) -> String {
    render::bytes(n)
}

pub async fn run(c: &Client, g: &GlobalArgs, cmd: &OffboxCmd) -> Result<ExitCode, Error> {
    match cmd {
        OffboxCmd::Status => {
            let v: Value = c.get("/v1/offbox").await?;
            if g.json {
                print_json(&v);
            } else {
                print_status(&v);
            }
            Ok(ExitCode::Ok)
        }
        OffboxCmd::TargetAdd {
            title,
            kind,
            path,
            account_id,
            key_stdin,
        } => {
            let kind = kind.trim().to_lowercase();
            let mut body = json!({ "title": title, "kind": kind, "path": path });
            if kind == "b2" {
                let Some(account_id) = account_id.as_deref() else {
                    return Err(Error::Usage(
                        "a B2 target needs --account-id (and --key-stdin for the application key)".into(),
                    ));
                };
                if !*key_stdin {
                    return Err(Error::Usage(
                        "a B2 target needs --key-stdin so the application key isn't in the shell history"
                            .into(),
                    ));
                }
                if g.dry_run {
                    if !g.json {
                        println!(
                            "Would add the B2 target '{title}' (bucket path {path}). Nothing was changed."
                        );
                    }
                    return Ok(ExitCode::Ok);
                }
                body["account_id"] = json!(account_id);
                body["key"] = json!(read_secret_from_stdin()?);
            } else if g.dry_run {
                if !g.json {
                    println!("Would add the local target '{title}' at {path}. Nothing was changed.");
                }
                return Ok(ExitCode::Ok);
            }
            let v: Value = c.post("/v1/offbox/targets", Some(body)).await?;
            if g.json {
                print_json(&v);
            } else {
                let id = v["target"]["id"].as_str().unwrap_or("?");
                println!("Added target {id} ({title}).");
                println!();
                println!("Save this restic password now, it is shown only once (no way to get it back):");
                println!();
                println!("    {}", v["password"].as_str().unwrap_or("?"));
                println!();
                println!("Next: `hearth offbox test {id}` creates the repository and lists its snapshots.");
            }
            Ok(ExitCode::Ok)
        }
        OffboxCmd::TargetRemove { id } => {
            if g.dry_run {
                if !g.json {
                    println!("Would forget the target {id}. The repository itself is kept.");
                }
                return Ok(ExitCode::Ok);
            }
            confirm(
                g,
                &format!("Forget the target {id} (the repository keeps its data)"),
            )?;
            let v: Value = c.delete(&format!("/v1/offbox/targets/{}", enc(id))).await?;
            if g.json {
                print_json(&v);
            } else {
                println!("Forgot target {id}. The repository was left alone.");
            }
            Ok(ExitCode::Ok)
        }
        OffboxCmd::Test { id } => {
            if g.dry_run {
                if !g.json {
                    println!("Would create (if needed) and check the repository of {id}.");
                }
                return Ok(ExitCode::Ok);
            }
            if !g.json {
                eprintln!("Checking target {id}…");
            }
            let v: Value = c
                .post(&format!("/v1/offbox/targets/{}/test", enc(id)), None)
                .await?;
            if g.json {
                print_json(&v);
            } else {
                let created = v["created"].as_bool().unwrap_or(false);
                println!(
                    "Target {id} works. {} It holds {} snapshot(s).",
                    if created { "Repository created." } else { "" },
                    v["snapshots"].as_u64().unwrap_or(0)
                );
            }
            Ok(ExitCode::Ok)
        }
        OffboxCmd::Run { apps, target } => {
            let mut body = json!({ "apps": apps });
            if let Some(t) = target {
                body["target"] = json!(t);
            }
            if g.dry_run {
                let mut preview = body.clone();
                preview["dry_run"] = json!(true);
                let v: Value = c.post("/v1/offbox/run", Some(preview)).await?;
                if g.json {
                    print_json(&v);
                } else {
                    println!(
                        "Would back up {} app(s) to '{}': {}.",
                        v["apps"].as_array().map(|a| a.len()).unwrap_or(0),
                        v["target"]["title"].as_str().unwrap_or("?"),
                        v["apps"]
                            .as_array()
                            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                            .unwrap_or_default()
                    );
                    println!("Nothing was changed.");
                }
                return Ok(ExitCode::Ok);
            }
            let t = target.as_deref().unwrap_or("the target");
            confirm(
                g,
                &format!("Back up to {t}? Each app stops briefly, is uploaded, then starts again"),
            )?;
            let r: JobRef = c.post("/v1/offbox/run", Some(body)).await?;
            follow(c, g, r).await
        }
        OffboxCmd::Snapshots { target, app } => {
            let path = match target {
                Some(t) => format!("/v1/offbox/snapshots?target={}", enc(t)),
                None => "/v1/offbox/snapshots".to_string(),
            };
            let v: Value = c.get(&path).await?;
            let mut list = v["snapshots"].as_array().cloned().unwrap_or_default();
            if let Some(app) = app {
                list.retain(|s| s["app"].as_str() == Some(app.as_str()));
            }
            if g.json {
                print_json(&json!({ "target": v["target"], "snapshots": list }));
            } else if list.is_empty() {
                println!("No snapshots in that repository.");
            } else {
                let mut rows = vec![vec![
                    "ID".to_string(),
                    "WHEN".to_string(),
                    "APP".to_string(),
                    "FILE".to_string(),
                ]];
                rows.extend(list.iter().map(|s| {
                    vec![
                        s["short_id"].as_str().unwrap_or("-").to_string(),
                        s["time"].as_str().unwrap_or("-").to_string(),
                        s["app"].as_str().unwrap_or("-").to_string(),
                        s["file"].as_str().unwrap_or("-").to_string(),
                    ]
                }));
                render::table(&rows);
            }
            Ok(ExitCode::Ok)
        }
        OffboxCmd::Restore {
            snapshot,
            app,
            target,
        } => {
            let body = json!({ "target": target, "snapshot": snapshot, "app": app });
            if g.dry_run {
                let mut preview = body.clone();
                preview["dry_run"] = json!(true);
                let v: Value = c.post("/v1/offbox/restore", Some(preview)).await?;
                if g.json {
                    print_json(&v);
                } else {
                    println!(
                        "Would restore {app} from snapshot {snapshot} of '{}'. Its current data is moved aside, not deleted.",
                        v["target"]["title"].as_str().unwrap_or("?")
                    );
                }
                return Ok(ExitCode::Ok);
            }
            confirm(
                g,
                &format!(
                    "Restore {app} from snapshot {snapshot} (the app stops and its current data is moved aside)"
                ),
            )?;
            let r: JobRef = c.post("/v1/offbox/restore", Some(body)).await?;
            follow(c, g, r).await
        }
    }
}

fn print_status(v: &Value) {
    let restic = &v["restic"];
    if restic["installed"].as_bool() == Some(true) {
        println!(
            "restic {} ({})",
            restic["version"].as_str().unwrap_or("?"),
            restic["path"].as_str().unwrap_or("?")
        );
    } else {
        println!(
            "restic: not installed (install it from the Backups page or `hearth packages install restic`)"
        );
    }
    let targets = v["targets"].as_array().cloned().unwrap_or_default();
    if targets.is_empty() {
        println!("No backup targets yet.");
    } else {
        println!();
        let mut rows = vec![vec![
            "ID".to_string(),
            "TITLE".to_string(),
            "KIND".to_string(),
            "PATH".to_string(),
        ]];
        rows.extend(targets.iter().map(|t| {
            vec![
                t["id"].as_str().unwrap_or("?").to_string(),
                t["title"].as_str().unwrap_or("-").to_string(),
                t["kind"].as_str().unwrap_or("-").to_string(),
                t["path"].as_str().unwrap_or("-").to_string(),
            ]
        }));
        render::table(&rows);
    }
    let exclude: Vec<String> = v["exclude"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if !exclude.is_empty() {
        println!();
        println!("Left out of off-box backups: {}", exclude.join(", "));
    }
    if let Some(size) = v["estimated_bytes"].as_u64() {
        println!("Estimated from the last scan: {}", bytes(size));
    }
}
