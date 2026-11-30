//! Runs an entry's first-run steps against the app's own web port on this machine.
//!
//! The account's password goes only into request bodies: never into job logs or error messages.

use super::jobs::JobHandle;
use hearth_store::setup::{Library, Needed, Setup, Step, fill, fill_json};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// How long an app may take to start answering its setup API.
const READY_TIMEOUT: Duration = Duration::from_secs(120);
const RETRY_EVERY: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// The app was set up before (kept data); nothing was changed.
    AlreadySetUp,
}

pub struct Account<'a> {
    pub username: &'a str,
    pub password: &'a str,
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())
}

fn url(port: u16, path: &str) -> String {
    format!("http://127.0.0.1:{port}/{}", path.trim_start_matches('/'))
}

/// Whether the app still needs its first-run setup; waits while it's starting.
async fn is_needed(client: &reqwest::Client, port: u16, n: &Needed) -> Result<bool, String> {
    let start = Instant::now();
    loop {
        let why = match client.get(url(port, &n.path)).send().await {
            Ok(r) if r.status().is_server_error() => format!("it answered {}", r.status().as_u16()),
            Ok(r) => match (&n.pointer, &n.equals) {
                (Some(pointer), Some(equals)) if r.status().is_success() => match r.json::<Value>().await {
                    // Without the value it isn't the app's real API yet: Jellyfin's loading server
                    // answers with differently spelled names.
                    Ok(v) => match v.pointer(pointer).filter(|x| !x.is_null()) {
                        Some(found) => return Ok(found == equals),
                        None => "it's still starting".to_string(),
                    },
                    Err(_) => "its answer wasn't readable".to_string(),
                },
                (Some(_), Some(_)) => format!("it answered {}", r.status().as_u16()),
                _ => return Ok(r.status().is_success()),
            },
            Err(_) => "it isn't answering".to_string(),
        };
        if start.elapsed() > READY_TIMEOUT {
            return Err(format!("the app didn't get ready for setup: {why}"));
        }
        tokio::time::sleep(RETRY_EVERY).await;
    }
}

async fn send(
    client: &reqwest::Client,
    port: u16,
    step: &Step,
    vars: &BTreeMap<&str, String>,
) -> Result<(), String> {
    let method = match step.method.as_str() {
        "GET" => reqwest::Method::GET,
        "POST" => reqwest::Method::POST,
        other => return Err(format!("unsupported method '{other}'")),
    };
    let query: Vec<(&String, String)> = step.query.iter().map(|(k, v)| (k, fill(v, vars))).collect();
    let mut req = client.request(method, url(port, &step.path)).query(&query);
    req = match &step.body {
        Some(body) => req.json(&fill_json(body, vars)),
        None => req,
    };
    let status = req
        .send()
        .await
        .map_err(|e| format!("the app didn't answer ({})", e.without_url()))?
        .status();
    // The body isn't shown: apps may repeat what was sent, password included.
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("the app answered {}", status.as_u16()))
    }
}

pub async fn run(
    job: &JobHandle,
    setup: &Setup,
    port: u16,
    account: Option<Account<'_>>,
    libraries: &[Library],
) -> Result<Outcome, String> {
    let client = client()?;
    if let Some(n) = &setup.needed
        && !is_needed(&client, port, n).await?
    {
        return Ok(Outcome::AlreadySetUp);
    }
    let mut vars = BTreeMap::new();
    if let Some(a) = account {
        vars.insert("username", a.username.to_string());
        vars.insert("password", a.password.to_string());
    }
    let mount = setup
        .libraries
        .as_ref()
        .map(|l| l.mount.trim_end_matches('/').to_string())
        .unwrap_or_default();
    for step in &setup.steps {
        if step.each_library {
            for l in libraries {
                job.log(format!("setup: {} ({})", step.name, l.folder));
                let mut v = vars.clone();
                v.insert("library.name", l.folder.clone());
                v.insert("library.type", l.kind.clone());
                v.insert("library.path", format!("{mount}/{}", l.folder));
                send(&client, port, step, &v)
                    .await
                    .map_err(|e| format!("{} ({}): {e}", step.name, l.folder))?;
            }
        } else {
            job.log(format!("setup: {}", step.name));
            send(&client, port, step, &vars)
                .await
                .map_err(|e| format!("{}: {e}", step.name))?;
        }
    }
    Ok(Outcome::Done)
}

/// This server's address on the home network (no traffic is sent to find it).
pub fn lan_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

pub fn checklist(setup: &Setup, web_port: Option<u16>) -> Vec<String> {
    let vars = BTreeMap::from([
        (
            "server_ip",
            lan_ip().unwrap_or_else(|| "this server's address".into()),
        ),
        ("web_port", web_port.map(|p| p.to_string()).unwrap_or_default()),
    ]);
    setup.checklist.iter().map(|l| fill(l, &vars)).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn a_loading_server_is_waited_for_not_taken_as_set_up() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for body in [
                r#"{"startupWizardCompleted":false}"#,
                r#"{"StartupWizardCompleted":false}"#,
            ] {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await.unwrap();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let needed = Needed {
            path: "/System/Info/Public".into(),
            pointer: Some("/StartupWizardCompleted".into()),
            equals: Some(Value::Bool(false)),
        };
        assert_eq!(is_needed(&client().unwrap(), port, &needed).await, Ok(true));
    }
}
