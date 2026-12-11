//! `hearth store …`: browse the store, see host checks, install with options.

use crate::changes::{confirm, follow};
use crate::cli::{GlobalArgs, StoreCmd};
use crate::client::Client;
use crate::render;
use hearth_core::model::JobRef;
use hearth_core::{Error, ExitCode};
use serde_json::{Map, Value, json};

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn kv(list: &[String], what: &str) -> Result<Map<String, Value>, Error> {
    let mut m = Map::new();
    for item in list {
        let (k, v) = item
            .split_once('=')
            .ok_or_else(|| Error::Usage(format!("{what} '{item}': use KEY=VALUE")))?;
        m.insert(k.to_string(), json!(v));
    }
    Ok(m)
}

/// A store id from an id, an app name (`jellyfin`) or a display name (`Home Assistant`).
async fn resolve_id(c: &Client, wanted: &str) -> Result<String, Error> {
    let list: Value = c.get("/v1/store").await?;
    let apps = list
        .get("apps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let w = wanted.to_lowercase();
    apps.iter()
        .find(|a| s(a, "id") == wanted)
        .or_else(|| apps.iter().find(|a| s(a, "app_name") == w))
        .or_else(|| apps.iter().find(|a| s(a, "name").to_lowercase() == w))
        .map(|a| s(a, "id").to_string())
        .ok_or_else(|| Error::NotFound {
            what: "store app",
            name: wanted.to_string(),
        })
}

fn mb(v: u64) -> String {
    if v >= 1024 {
        format!("{:.1} GB", v as f64 / 1024.0)
    } else {
        format!("{v} MB")
    }
}

/// `--answer` values as the API's `setup` object.
fn setup_answers(list: &[String]) -> Result<Value, Error> {
    let mut out = Map::new();
    for (k, v) in kv(list, "--answer")? {
        let text = v.as_str().unwrap_or_default();
        match k.as_str() {
            "username" | "password" => {
                out.insert(k, v);
            }
            "libraries" => {
                let mut libs = Vec::new();
                for item in text.split(',').filter(|i| !i.is_empty() && *i != "none") {
                    let (folder, kind) = item.rsplit_once(':').ok_or_else(|| {
                        Error::Usage(format!("--answer libraries: '{item}' should be FOLDER:TYPE"))
                    })?;
                    libs.push(json!({ "folder": folder, "type": kind }));
                }
                out.insert(k, json!(libs));
            }
            "models" => {
                let list: Vec<&str> = text
                    .split(',')
                    .filter(|i| !i.is_empty() && *i != "none")
                    .collect();
                out.insert(k, json!(list));
            }
            other => {
                return Err(Error::Usage(format!(
                    "--answer '{other}': use username, password, libraries or models"
                )));
            }
        }
    }
    Ok(Value::Object(out))
}

fn print_setup(plan: &Value) {
    let Some(setup) = plan.get("setup").filter(|s| s.is_object()) else {
        return;
    };
    if let Some(a) = setup.get("account").filter(|a| a.is_object()) {
        println!(
            "Account:    {} (--answer username=… password=…; no password: one is made up)",
            s(a, "username")
        );
    }
    let libs: Vec<String> = setup["libraries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|l| format!("{}:{}", s(l, "folder"), s(l, "type")))
        .collect();
    if !libs.is_empty() {
        println!("Libraries:  {}", libs.join(", "));
    }
    if let Some(list) = setup["models"].as_array().filter(|l| !l.is_empty()) {
        println!("Models (pick at least one: --answer models=ID,ID):");
        for m in list {
            let mark = if m["selected"].as_bool() == Some(true) {
                "[x]"
            } else {
                "[ ]"
            };
            let good: Vec<&str> = m["good_at"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            println!(
                "  {mark} {:<18} {:<26} {:>9}  needs {:>9}  {}  {}",
                s(m, "id"),
                s(m, "title"),
                mb(m["download_mb"].as_u64().unwrap_or(0)),
                mb(m["ram_mb"].as_u64().unwrap_or(0)),
                s(m, "fit"),
                good.join(", ")
            );
        }
    }
    let steps: Vec<&str> = setup["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !steps.is_empty() {
        println!("Hearth will: {}", steps.join("; "));
    }
}

fn print_checks(plan: &Value) {
    for c in plan.get("checks").and_then(Value::as_array).into_iter().flatten() {
        let mark = match s(c, "level") {
            "ok" => "  ok   ",
            "info" => "  info ",
            "warn" => "  WARN ",
            _ => "  ERROR",
        };
        println!("{mark} {}", s(c, "message"));
    }
}

fn print_plan(plan: &Value) {
    println!("Install as: {}", s(plan, "name"));
    // A program (no Docker): the user or the package, what it contacts and each step.
    let kind = s(plan, "kind");
    if kind == "native" || kind == "package" {
        if kind == "native" {
            println!("User:       {}", s(plan, "user"));
        } else {
            println!("Package:    installed for the whole server, with apt (as root)");
        }
        if let Some(t) = plan.get("integrity").and_then(Value::as_str) {
            println!("Checks:     {t}");
        }
        let steps: Vec<&str> = plan
            .get("steps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for (i, st) in steps.iter().enumerate() {
            println!("Step {:>2}:    {st}", i + 1);
        }
        if let Some(svc) = plan.get("service").filter(|v| !v.is_null()) {
            println!("Service:    {}: {}", s(svc, "title"), s(svc, "description"));
        }
        if let Some(r) = plan.get("remove").and_then(Value::as_array)
            && !r.is_empty()
        {
            let paths: Vec<&str> = r.iter().filter_map(Value::as_str).collect();
            println!("On removal: {}", paths.join(", "));
        }
    }
    if let Some(a) = plan.get("answers").and_then(Value::as_object)
        && !a.is_empty()
    {
        let opts: Vec<String> = a
            .iter()
            .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
            .collect();
        println!("Options:    {}", opts.join("  "));
    }
    let ports: Vec<String> = plan
        .get("ports")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|p| {
            format!(
                "{} {}/{}",
                s(p, "label"),
                p.get("port").and_then(Value::as_u64).unwrap_or(0),
                s(p, "protocol")
            )
        })
        .collect();
    if !ports.is_empty() {
        println!("Ports:      {}", ports.join(", "));
    }
    if plan.get("https").and_then(Value::as_bool) == Some(true) {
        println!("HTTPS:      turned on after installing");
    }
    for a in plan.get("addons").and_then(Value::as_array).into_iter().flatten() {
        if let (Some(false), Some(n)) = (a["selected"].as_bool(), a["provided_by"].as_str()) {
            println!(
                "Add-on:     {}: already provided by '{n}' (built in)",
                s(a, "name")
            );
            continue;
        }
        let how = match (a["selected"].as_bool(), a["existing"].as_str()) {
            (Some(true), Some(n)) => format!("link the running '{n}'"),
            (Some(true), None) => "install".to_string(),
            _ => format!("not selected (--addon {})", s(a, "entry")),
        };
        println!("Add-on:     {}: {how} ({})", s(a, "name"), s(a, "reason"));
    }
    print_setup(plan);
    println!("Checks:");
    print_checks(plan);
}

pub async fn run(c: &Client, g: &GlobalArgs, cmd: &StoreCmd) -> Result<ExitCode, Error> {
    match cmd {
        StoreCmd::List { query, category } => {
            let list: Value = c.get("/v1/store").await?;
            let words: Vec<String> = query.iter().map(|q| q.to_lowercase()).collect();
            let apps: Vec<Value> = list
                .get("apps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|a| category.as_deref().is_none_or(|cat| s(a, "category") == cat))
                .filter(|a| {
                    let text = format!(
                        "{} {} {} {}",
                        s(a, "name"),
                        s(a, "summary"),
                        s(a, "id"),
                        a.get("tags").map(|t| t.to_string()).unwrap_or_default()
                    )
                    .to_lowercase();
                    words.iter().all(|w| text.contains(w))
                })
                .collect();
            if g.json {
                print_json(&json!(apps));
                return Ok(ExitCode::Ok);
            }
            if let Some(e) = list.get("error").and_then(Value::as_str) {
                eprintln!("note: {e}");
            }
            if apps.is_empty() {
                println!("Nothing found.");
                return Ok(ExitCode::Ok);
            }
            let mut rows = vec![vec![
                "NAME".to_string(),
                "ID".into(),
                "CATEGORY".into(),
                "RAM".into(),
                "INSTALLED".into(),
                "SUMMARY".into(),
            ]];
            for a in &apps {
                let installed: Vec<&str> = a
                    .get("installed")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                rows.push(vec![
                    s(a, "name").to_string(),
                    s(a, "id").to_string(),
                    s(a, "category").to_string(),
                    mb(a.pointer("/badges/ram_mb").and_then(Value::as_u64).unwrap_or(0)),
                    installed.join(","),
                    s(a, "summary").chars().take(60).collect(),
                ]);
            }
            render::table(&rows);
            Ok(ExitCode::Ok)
        }
        StoreCmd::Show { app } => {
            let id = resolve_id(c, app).await?;
            let v: Value = c.get(&format!("/v1/store/apps/{}", enc(&id))).await?;
            if g.json {
                print_json(&v);
                return Ok(ExitCode::Ok);
            }
            let e = &v["entry"];
            println!("{} ({id})", s(e, "name"));
            println!("{}", s(e, "summary"));
            println!();
            println!("{}", s(e, "description").trim());
            if let Some(n) = e.get("notice").and_then(Value::as_str) {
                println!("\nNote: {n}");
            }
            println!(
                "\nWebsite: {}",
                e.pointer("/upstream/website")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            );
            let installed = v["installed"].as_array().cloned().unwrap_or_default();
            if !installed.is_empty() {
                let names: Vec<&str> = installed.iter().filter_map(Value::as_str).collect();
                println!("Installed here as: {}", names.join(", "));
            }
            let opts = e
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !opts.is_empty() {
                println!("\nInstall options (--option ID=VALUE):");
                for o in &opts {
                    let id = s(o, "id");
                    let current = v["plan"]["answers"]
                        .get(id)
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    println!("  {id}: {} [{}]", s(o, "label"), current);
                    let unavailable = v["plan"]["options"]
                        .as_array()
                        .and_then(|l| l.iter().find(|x| s(x, "id") == id))
                        .and_then(|x| x.get("unavailable"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    for ch in o.get("choices").and_then(Value::as_array).into_iter().flatten() {
                        let why = unavailable
                            .get(s(ch, "id"))
                            .and_then(Value::as_str)
                            .map(|w| format!("  (not here: {w})"))
                            .unwrap_or_default();
                        println!("      {:<10} {}{why}", s(ch, "id"), s(ch, "label"));
                    }
                    if s(o, "kind") == "switch" {
                        println!("      on | off");
                    }
                }
            }
            println!("\nWith the default options on this server:");
            print_plan(&v["plan"]);
            Ok(ExitCode::Ok)
        }
        StoreCmd::Refresh => {
            let v: Value = c.post("/v1/store/refresh", None).await?;
            if g.json {
                print_json(&v);
            } else {
                println!(
                    "Store catalog: {} apps ({} downloaded).",
                    v["apps"].as_u64().unwrap_or(0),
                    v["downloaded"].as_u64().unwrap_or(0)
                );
            }
            Ok(ExitCode::Ok)
        }
        StoreCmd::Install {
            app,
            name,
            options,
            ports,
            https,
            no_https,
            addons,
            no_addons,
            parent,
            answers,
            user,
            service,
            no_service,
        } => {
            let id = resolve_id(c, app).await?;
            let port_map: Map<String, Value> = kv(ports, "--port")?
                .into_iter()
                .map(|(k, v)| {
                    let n: u16 = v
                        .as_str()
                        .unwrap_or_default()
                        .parse()
                        .map_err(|_| Error::Usage(format!("--port {k}: give a port number")))?;
                    Ok((k, json!(n)))
                })
                .collect::<Result<_, Error>>()?;
            let mut body = json!({
                "options": kv(options, "--option")?,
                "ports": port_map,
                "setup": setup_answers(answers)?,
            });
            if let Some(n) = name {
                body["name"] = json!(n);
            }
            if *https {
                body["https"] = json!(true);
            } else if *no_https {
                body["https"] = json!(false);
            }
            if *no_addons {
                body["addons"] = json!([]);
            } else if !addons.is_empty() {
                let mut ids = Vec::new();
                for a in addons {
                    ids.push(resolve_id(c, a).await?);
                }
                body["addons"] = json!(ids);
            }
            if let Some(p) = parent {
                body["parent"] = json!(p);
            }
            if let Some(u) = user {
                body["user"] = json!(u);
            }
            if *service {
                body["service"] = json!(true);
            } else if *no_service {
                body["service"] = json!(false);
            }
            let path = format!("/v1/store/apps/{}/install", enc(&id));
            let mut dry = body.clone();
            dry["dry_run"] = json!(true);
            let plan: Value = c.post(&path, Some(dry)).await?;
            if g.json && g.dry_run {
                print_json(&plan);
            } else if !g.json {
                print_plan(&plan);
            }
            if g.dry_run {
                return Ok(ExitCode::Ok);
            }
            if plan.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(Error::Usage("the host checks found problems (see above)".into()));
            }
            // Use the planned name and ports, so what's confirmed is what gets installed.
            body["name"] = plan["name"].clone();
            for p in plan.get("ports").and_then(Value::as_array).into_iter().flatten() {
                if let (Some(var), Some(n)) = (p.get("env").and_then(Value::as_str), p.get("port")) {
                    body["ports"][var] = n.clone();
                }
            }
            confirm(g, &format!("Install {} as '{}'", id, s(&plan, "name")))?;
            let r: JobRef = c.post(&path, Some(body)).await?;
            let code = follow(c, g, r).await?;
            if !g.json && code == ExitCode::Ok {
                let app_name = s(&plan, "name");
                let st: Value = c
                    .get(&format!("/v1/apps/{}/store", enc(app_name)))
                    .await
                    .unwrap_or(Value::Null);
                if st.pointer("/setup/state").and_then(Value::as_str) == Some("failed") {
                    println!("The setup didn't finish; try again: hearth store setup {app_name}");
                }
                let checklist = st.pointer("/setup/checklist").and_then(Value::as_array);
                for line in st
                    .get("after_install")
                    .and_then(Value::as_array)
                    .into_iter()
                    .chain(checklist)
                    .flatten()
                {
                    println!("next: {}", line.as_str().unwrap_or_default());
                }
                if st
                    .get("credentials")
                    .and_then(Value::as_array)
                    .is_some_and(|c| !c.is_empty())
                {
                    println!("Sign-in details: hearth store credentials {app_name}");
                }
            }
            Ok(code)
        }
        StoreCmd::Setup { app } => {
            if g.dry_run {
                let v: Value = c.get(&format!("/v1/apps/{}/store", enc(app))).await?;
                if g.json {
                    print_json(&v["setup"]);
                } else {
                    println!("Would run the guided setup of {app} again.");
                }
                return Ok(ExitCode::Ok);
            }
            confirm(g, &format!("Run the guided setup of '{app}' again"))?;
            let r: JobRef = c.post(&format!("/v1/apps/{}/setup", enc(app)), None).await?;
            follow(c, g, r).await
        }
        StoreCmd::Addons { app } => {
            let v: Value = c.get(&format!("/v1/apps/{}/addons", enc(app))).await?;
            if g.json {
                print_json(&v);
                return Ok(ExitCode::Ok);
            }
            if let Some(p) = v.get("parent").and_then(Value::as_str) {
                println!("{app} is an add-on of {p}.");
            }
            let list = v["addons"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("The store offers no add-ons for {app}.");
                return Ok(ExitCode::Ok);
            }
            for a in &list {
                let state = match (a["app"].as_str(), a["existing"].as_str()) {
                    (Some(n), _) => format!("installed as {n}"),
                    (None, Some(n)) => format!("running as {n}; link: hearth store link-addon {app} {n}"),
                    _ => match a["provided_by"].as_str() {
                        Some(n) => format!("already provided by {n} (built in)"),
                        None => format!("add: hearth store install {} --parent {app}", s(a, "entry")),
                    },
                };
                println!("{} ({}): {state}", s(a, "name"), s(a, "reason"));
            }
            Ok(ExitCode::Ok)
        }
        StoreCmd::LinkAddon { app, addon_app } => {
            let v: Value = c
                .post(
                    &format!("/v1/apps/{}/addons", enc(app)),
                    Some(json!({ "app": addon_app })),
                )
                .await?;
            if g.json {
                print_json(&v);
            } else {
                println!("{addon_app} is now an add-on of {app}.");
            }
            Ok(ExitCode::Ok)
        }
        StoreCmd::Link { app, entry } => {
            let id = resolve_id(c, entry).await?;
            let v: Value = c
                .post(
                    &format!("/v1/apps/{}/store", enc(app)),
                    Some(json!({ "entry": id })),
                )
                .await?;
            if g.json {
                print_json(&v);
            } else {
                println!("{app} is linked to {id}.");
            }
            Ok(ExitCode::Ok)
        }
        StoreCmd::Unlink { app } => {
            let v: Value = c
                .post(
                    &format!("/v1/apps/{}/store", enc(app)),
                    Some(json!({ "entry": null })),
                )
                .await?;
            if g.json {
                print_json(&v);
            } else {
                println!("{app} is no longer linked to a store entry.");
            }
            Ok(ExitCode::Ok)
        }
        StoreCmd::Credentials { app } => {
            let v: Value = c.get(&format!("/v1/apps/{}/credentials", enc(app))).await?;
            if g.json {
                print_json(&v);
            } else if v.as_array().is_none_or(|a| a.is_empty()) {
                println!("Hearth didn't generate sign-in details for {app}.");
            } else {
                for cr in v.as_array().into_iter().flatten() {
                    println!("{}: {}", s(cr, "label"), s(cr, "value"));
                }
            }
            Ok(ExitCode::Ok)
        }
    }
}
