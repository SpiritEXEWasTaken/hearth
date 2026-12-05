//! `hearth notify …`: the Telegram channel. The bot token comes from stdin or a file, never an argument
//! (arguments show up in `ps` and shell history).

use crate::cli::{EventsCmd, GlobalArgs as Global, NotifyCmd};
use crate::client::Client;
use hearth_core::output::Envelope;
use hearth_core::{Error, ExitCode};
use serde_json::{Value, json};
use std::io::Read;

fn out(json: bool, v: &Value, human: impl FnOnce(&Value)) {
    if json {
        crate::print_json(&Envelope::success(v));
    } else {
        human(v);
    }
}

fn read_token(file: Option<&std::path::Path>, stdin: bool) -> Result<Option<String>, Error> {
    let text = match (file, stdin) {
        (Some(f), _) => {
            std::fs::read_to_string(f).map_err(|e| Error::Usage(format!("{}: {e}", f.display())))?
        }
        (None, true) => {
            let mut s = String::new();
            std::io::stdin()
                .take(4096)
                .read_to_string(&mut s)
                .map_err(|e| Error::Other(e.to_string()))?;
            s
        }
        (None, false) => return Ok(None),
    };
    let token = text.lines().next().unwrap_or("").trim().to_string();
    if token.is_empty() {
        return Err(Error::Usage("the token is empty".into()));
    }
    Ok(Some(token))
}

fn ago(ts: i64) -> String {
    let secs = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(ts)
        - ts)
        .max(0);
    match secs {
        0..=89 => "just now".into(),
        90..=5399 => format!("{} min ago", secs / 60),
        5400..=129_599 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    }
}

fn print_status(v: &Value) {
    let t = &v["telegram"];
    if t["configured"].as_bool() != Some(true) {
        println!("Telegram: not set up. Create a bot with @BotFather, then:");
        println!("  hearth notify set-telegram --token-stdin    (paste the token)");
        println!("  send the bot /start, then: hearth notify find-chat --save");
        return;
    }
    let bot = t["bot_username"]
        .as_str()
        .map(|b| format!("@{b}"))
        .unwrap_or("(bot)".into());
    println!("Telegram: bot {bot}");
    match t["chat_id"].as_str() {
        Some(c) => println!("  chat: {c}"),
        None => println!("  chat: not set (send the bot /start, then `hearth notify find-chat --save`)"),
    }
    match t["last_ok_at"].as_i64() {
        Some(ts) => println!("  last message sent: {}", ago(ts)),
        None => println!("  last message sent: never"),
    }
    if let Some(e) = t["last_error"].as_str() {
        let when = t["last_error_at"].as_i64().map(ago).unwrap_or_default();
        println!("  last error: {e} ({when})");
    }
}

fn print_quiet(v: &Value) {
    let q = &v["quiet"];
    let on = q["enabled"].as_bool() == Some(true);
    println!(
        "Quiet hours: {} ({} to {}, server time {}, {})",
        if on { "on" } else { "off" },
        q["from"].as_str().unwrap_or(""),
        q["to"].as_str().unwrap_or(""),
        v["now_local"].as_str().unwrap_or(""),
        v["timezone"].as_str().unwrap_or("")
    );
    if on {
        println!(
            "  quiet right now: {}; {} message(s) held",
            if q["active"].as_bool() == Some(true) {
                "yes"
            } else {
                "no"
            },
            q["held"]
        );
    }
    let urgent: Vec<&str> = q["urgent_events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e.as_str())
        .collect();
    println!(
        "  urgent (always sent{}): {}",
        if q["silent_urgent"].as_bool() == Some(true) {
            ", without sound"
        } else {
            ""
        },
        urgent.join(", ")
    );
}

fn print_digest(v: &Value) {
    let d = &v["digest"];
    if d["enabled"].as_bool() == Some(true) {
        println!(
            "Weekly digest: on, {} at {} (server time). Next: {}",
            d["day"].as_str().unwrap_or(""),
            d["time"].as_str().unwrap_or(""),
            d["next_local"].as_str().unwrap_or("-")
        );
    } else {
        println!(
            "Weekly digest: off ({} at {} when on)",
            d["day"].as_str().unwrap_or(""),
            d["time"].as_str().unwrap_or("")
        );
    }
    if let Some(ts) = d["last_sent_at"].as_i64() {
        println!("  last sent: {}", ago(ts));
    }
}

pub async fn run(cmd: &NotifyCmd, g: &Global) -> Result<ExitCode, Error> {
    let c = Client::new(&g.socket);
    let json = g.json;
    match cmd {
        NotifyCmd::Status => {
            let v: Value = c.get("/v1/notify").await?;
            out(json, &v, print_status);
        }
        NotifyCmd::Test => {
            if g.dry_run {
                out(json, &json!({"would_send_test": true}), |_| {
                    println!("Would send a test message to the Telegram chat.")
                });
                return Ok(ExitCode::Ok);
            }
            let v: Value = c.post("/v1/notify/test", None).await?;
            out(json, &v, |_| println!("Test message sent. Check Telegram."));
        }
        NotifyCmd::SetTelegram {
            token_file,
            token_stdin,
            chat_id,
        } => {
            if g.dry_run {
                out(
                    json,
                    &json!({"would_set_token": token_file.is_some() || *token_stdin, "would_set_chat": chat_id.is_some()}),
                    |_| println!("Would save the Telegram settings (nothing is sent or changed)."),
                );
                return Ok(ExitCode::Ok);
            }
            let token = read_token(token_file.as_deref(), *token_stdin)?;
            if token.is_none() && chat_id.is_none() {
                return Err(Error::Usage(
                    "give --token-stdin or --token-file (and/or --chat-id)".into(),
                ));
            }
            let v: Value = c
                .call_put("/v1/notify/telegram", json!({"token": token, "chat_id": chat_id}))
                .await?;
            out(json, &v, print_status);
        }
        NotifyCmd::FindChat { save } => {
            if g.dry_run {
                out(json, &json!({"would_look_for_chats": true}), |_| {
                    println!("Would ask Telegram which private chats wrote to the bot.")
                });
                return Ok(ExitCode::Ok);
            }
            let v: Value = c.post("/v1/notify/telegram/find-chat", None).await?;
            let chats = v["chats"].as_array().cloned().unwrap_or_default();
            let saved = if *save && chats.len() == 1 {
                let id = chats[0]["id"].as_str().unwrap_or_default();
                let _: Value = c
                    .call_put("/v1/notify/telegram", json!({ "chat_id": id }))
                    .await?;
                true
            } else {
                false
            };
            let v = json!({ "chats": chats, "saved": saved });
            out(json, &v, |v| {
                let list = v["chats"].as_array().cloned().unwrap_or_default();
                if list.is_empty() {
                    println!(
                        "No chat found. Open your bot in Telegram, press Start (or send /start), and try again."
                    );
                }
                for ch in &list {
                    println!(
                        "{}  {}",
                        ch["id"].as_str().unwrap_or(""),
                        ch["name"].as_str().unwrap_or("")
                    );
                }
                if v["saved"].as_bool() == Some(true) {
                    println!("Saved. Try `hearth notify test`.");
                } else if list.len() > 1 {
                    println!("More than one chat: pick one with `hearth notify set-telegram --chat-id ID`.");
                } else if list.len() == 1 {
                    println!("Save it with `hearth notify find-chat --save`.");
                }
            });
        }
        NotifyCmd::Events(cmd) => return events(cmd, &c, g).await,
        NotifyCmd::QuietHours {
            on,
            off,
            from,
            to,
            silent_urgent,
            loud_urgent,
        } => {
            let mut body = serde_json::Map::new();
            if *on || *off {
                body.insert("enabled".into(), json!(*on));
            }
            if let Some(f) = from {
                body.insert("from".into(), json!(f));
            }
            if let Some(t) = to {
                body.insert("to".into(), json!(t));
            }
            if *silent_urgent || *loud_urgent {
                body.insert("silent_urgent".into(), json!(*silent_urgent));
            }
            if body.is_empty() {
                let v: Value = c.get("/v1/notify/schedule").await?;
                out(json, &v, print_quiet);
            } else if g.dry_run {
                out(json, &json!({ "would_set": body }), |_| {
                    println!("Would change quiet hours: {}", Value::Object(body.clone()))
                });
            } else {
                let v: Value = c.call_put("/v1/notify/quiet-hours", Value::Object(body)).await?;
                out(json, &v, print_quiet);
            }
        }
        NotifyCmd::Digest {
            on,
            off,
            day,
            time,
            now,
        } => {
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
            if g.dry_run {
                out(json, &json!({ "would_set": body, "would_send_now": now }), |_| {
                    println!(
                        "Would change the digest: {}{}",
                        Value::Object(body.clone()),
                        if *now { " and send one now" } else { "" }
                    )
                });
                return Ok(ExitCode::Ok);
            }
            if !body.is_empty() {
                let v: Value = c.call_put("/v1/notify/digest", Value::Object(body)).await?;
                if !(json && *now) {
                    out(json, &v, print_digest);
                }
            }
            if *now {
                let v: Value = c.post("/v1/notify/digest/send", None).await?;
                out(json, &v, |v| {
                    println!("Digest queued; it arrives within {} s.", v["sent_within_secs"])
                });
            } else if !*on && !*off && day.is_none() && time.is_none() {
                let v: Value = c.get("/v1/notify/schedule").await?;
                out(json, &v, print_digest);
            }
        }
        NotifyCmd::RemoveTelegram => {
            if g.dry_run {
                out(json, &json!({"would_remove": true}), |_| {
                    println!("Would forget the Telegram token and chat.")
                });
                return Ok(ExitCode::Ok);
            }
            let v: Value = c.delete("/v1/notify/telegram").await?;
            out(json, &v, |_| println!("Telegram token and chat forgotten."));
        }
    }
    Ok(ExitCode::Ok)
}

fn print_events(v: &Value) {
    for e in v.as_array().into_iter().flatten() {
        let on = e["enabled"].as_bool() == Some(true);
        println!(
            "{:<18} {:<4} {}",
            e["id"].as_str().unwrap_or(""),
            if on { "on" } else { "off" },
            e["label"].as_str().unwrap_or("")
        );
    }
}

async fn events(cmd: &EventsCmd, c: &Client, g: &Global) -> Result<ExitCode, Error> {
    let json = g.json;
    match cmd {
        EventsCmd::List => {
            let v: Value = c.get("/v1/notify/events").await?;
            out(json, &v, print_events);
        }
        EventsCmd::Enable { id } | EventsCmd::Disable { id } => {
            let on = matches!(cmd, EventsCmd::Enable { .. });
            if g.dry_run {
                out(json, &json!({"would_set": id, "enabled": on}), |_| {
                    println!("Would switch '{id}' {}.", if on { "on" } else { "off" })
                });
                return Ok(ExitCode::Ok);
            }
            let v: Value = c
                .call_put(&format!("/v1/notify/events/{id}"), json!({"enabled": on}))
                .await?;
            out(json, &v, print_events);
        }
        EventsCmd::Sample { ids } => {
            if g.dry_run {
                out(json, &json!({"would_send_samples": ids}), |_| {
                    println!("Would send sample messages for: {}.", ids.join(", "))
                });
                return Ok(ExitCode::Ok);
            }
            let v: Value = c
                .post("/v1/notify/events/sample", Some(json!({"ids": ids})))
                .await?;
            out(json, &v, |v| {
                println!(
                    "Queued {} sample(s); they arrive within {} s, together in one message.",
                    v["queued"], v["sent_within_secs"]
                )
            });
        }
    }
    Ok(ExitCode::Ok)
}
