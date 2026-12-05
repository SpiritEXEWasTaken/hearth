//! `hearth doctor …`: the checks, and the safe Docker cleanup.

use crate::changes::{confirm, follow};
use crate::cli::{DoctorCmd, GlobalArgs as Global};
use crate::client::Client;
use crate::render;
use hearth_core::model::JobRef;
use hearth_core::output::Envelope;
use hearth_core::{Error, ExitCode};
use serde_json::{Value, json};

fn out(json: bool, v: &Value, human: impl FnOnce(&Value)) {
    if json {
        crate::print_json(&Envelope::success(v));
    } else {
        human(v);
    }
}

fn print_report(v: &Value) {
    for c in v["checks"].as_array().into_iter().flatten() {
        let mark = match c["status"].as_str() {
            Some("ok") => "ok     ",
            Some("warn") => "WARN   ",
            Some("problem") => "PROBLEM",
            _ => "unknown",
        };
        println!(
            "{mark}  {}: {}",
            c["title"].as_str().unwrap_or(""),
            c["summary"].as_str().unwrap_or("")
        );
        if let Some(h) = c["hint"].as_str() {
            println!("         {h}");
        }
        for i in c["items"].as_array().into_iter().flatten() {
            println!(
                "           - {} (id {})",
                i["text"].as_str().unwrap_or(""),
                i["id"].as_str().unwrap_or("")
            );
        }
    }
    let n = v["cleanup"]["items"].as_array().map(Vec::len).unwrap_or(0);
    if n == 0 {
        println!("\nDocker cleanup: nothing to remove.");
    } else {
        println!(
            "\nDocker cleanup: {n} image(s) could go, freeing about {}. Run `hearth doctor cleanup --dry-run` to see them.",
            render::bytes(v["cleanup"]["total_bytes"].as_u64().unwrap_or(0))
        );
    }
    print_schedule(&v["schedule"]);
}

fn print_schedule(s: &Value) {
    if s["enabled"].as_bool() == Some(true) {
        println!(
            "Weekly cleanup: on, {} at {} (server time). Next: {}{}",
            s["day"].as_str().unwrap_or(""),
            s["time"].as_str().unwrap_or(""),
            s["next_local"].as_str().unwrap_or("-"),
            if s["unused"].as_bool() == Some(true) {
                ", including unused images"
            } else {
                ""
            }
        );
    } else {
        println!(
            "Weekly cleanup: off ({} at {} when on)",
            s["day"].as_str().unwrap_or(""),
            s["time"].as_str().unwrap_or("")
        );
    }
    if let Some(l) = s["last_run"].as_object() {
        println!(
            "  last run: removed {}, freed about {}",
            l.get("removed").and_then(Value::as_u64).unwrap_or(0),
            render::bytes(l.get("freed_bytes").and_then(Value::as_u64).unwrap_or(0))
        );
    }
}

pub async fn run(cmd: Option<&DoctorCmd>, g: &Global) -> Result<ExitCode, Error> {
    let c = Client::new(&g.socket);
    let json = g.json;
    match cmd {
        None => {
            let v: Value = c.get("/v1/doctor").await?;
            out(json, &v, print_report);
        }
        Some(DoctorCmd::Fixed { ids, all }) => {
            if ids.is_empty() && !*all {
                return Err(Error::Usage("give job ids (see `hearth doctor`) or --all".into()));
            }
            if g.dry_run {
                out(json, &json!({ "would_mark": ids, "all": all }), |_| {
                    println!(
                        "Would mark as fixed: {}",
                        if *all {
                            "every failure showing".to_string()
                        } else {
                            ids.join(", ")
                        }
                    )
                });
                return Ok(ExitCode::Ok);
            }
            let v: Value = c
                .post("/v1/doctor/fixed", Some(json!({ "ids": ids, "all": all })))
                .await?;
            out(json, &v, |v| {
                println!("Marked {} failure(s) as fixed.", v["marked"])
            });
        }
        Some(DoctorCmd::Cleanup { unused }) => {
            let preview: Value = c
                .post(
                    "/v1/doctor/cleanup",
                    Some(json!({ "unused": unused, "dry_run": true })),
                )
                .await?;
            let items = preview["would_remove"].as_array().cloned().unwrap_or_default();
            if g.dry_run || items.is_empty() {
                out(json, &preview, |v| {
                    if items.is_empty() {
                        println!("Nothing to remove.");
                    }
                    for i in v["would_remove"].as_array().into_iter().flatten() {
                        println!(
                            "would remove {} ({})",
                            i["description"].as_str().unwrap_or(""),
                            render::bytes(i["bytes"].as_u64().unwrap_or(0))
                        );
                    }
                    if !items.is_empty() {
                        println!(
                            "About {} would be freed.",
                            render::bytes(v["total_bytes"].as_u64().unwrap_or(0))
                        );
                    }
                });
                return Ok(ExitCode::Ok);
            }
            for i in &items {
                eprintln!("will remove {}", i["description"].as_str().unwrap_or(""));
            }
            confirm(
                g,
                &format!(
                    "Remove {} image(s), freeing about {}",
                    items.len(),
                    render::bytes(preview["total_bytes"].as_u64().unwrap_or(0))
                ),
            )?;
            let r: JobRef = c
                .post("/v1/doctor/cleanup", Some(json!({ "unused": unused })))
                .await?;
            return follow(&c, g, r).await;
        }
        Some(DoctorCmd::Schedule {
            on,
            off,
            day,
            time,
            unused,
            keep_unused,
        }) => {
            let mut body = serde_json::Map::new();
            if *on || *off {
                body.insert("enabled".into(), json!(*on));
            }
            if let Some(d) = day {
                body.insert("day".into(), json!(d));
            }
            if let Some(t) = time {
                body.insert("time".into(), json!(t));
            }
            if *unused || *keep_unused {
                body.insert("unused".into(), json!(*unused));
            }
            if body.is_empty() {
                let v: Value = c.get("/v1/doctor/schedule").await?;
                out(json, &v, print_schedule);
            } else if g.dry_run {
                out(json, &json!({ "would_set": body }), |_| {
                    println!("Would change the weekly cleanup: {}", Value::Object(body.clone()))
                });
            } else {
                let v: Value = c.call_put("/v1/doctor/schedule", Value::Object(body)).await?;
                out(json, &v, print_schedule);
            }
        }
    }
    Ok(ExitCode::Ok)
}
