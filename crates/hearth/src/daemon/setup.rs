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
/// A streamed download may take as long as it likes, but not stop sending for this long.
const STALL_TIMEOUT: Duration = Duration::from_secs(300);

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

/// For streamed steps: no overall time limit (a model can be gigabytes), but a connect limit.
fn streaming_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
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
    job: &JobHandle,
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
    let mut resp = req
        .send()
        .await
        .map_err(|e| format!("the app didn't answer ({})", e.without_url()))?;
    let status = resp.status();
    // The body isn't shown: apps may repeat what was sent, password included.
    if !status.is_success() {
        return Err(format!("the app answered {}", status.as_u16()));
    }
    if step.progress {
        return follow_progress(job, &mut resp).await;
    }
    Ok(())
}

/// Reads a streamed answer made of JSON lines (Ollama's pull), logging progress every 10% of each
/// file. A line with `error` fails the step.
async fn follow_progress(job: &JobHandle, resp: &mut reqwest::Response) -> Result<(), String> {
    let mut pending: Vec<u8> = Vec::new();
    let mut last_status = String::new();
    let mut last_decile: BTreeMap<String, u64> = BTreeMap::new();
    loop {
        let chunk = tokio::time::timeout(STALL_TIMEOUT, resp.chunk())
            .await
            .map_err(|_| "the download stopped moving for 5 minutes".to_string())?
            .map_err(|e| format!("the download was interrupted ({})", e.without_url()))?;
        let Some(chunk) = chunk else { break };
        pending.extend_from_slice(&chunk);
        while let Some(at) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=at).collect();
            let Ok(v) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if let Some(err) = v.get("error").and_then(Value::as_str) {
                return Err(format!("the app reported: {err}"));
            }
            let status = v.get("status").and_then(Value::as_str).unwrap_or_default();
            match (
                v.get("total").and_then(Value::as_u64).filter(|t| *t > 0),
                v.get("completed").and_then(Value::as_u64),
            ) {
                (Some(total), Some(done)) => {
                    let digest = v
                        .get("digest")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let decile = done * 10 / total;
                    let seen = last_decile.entry(digest).or_insert(u64::MAX);
                    if *seen == u64::MAX || decile > *seen {
                        *seen = decile;
                        job.log(format!("  {status}: {}%", done * 100 / total));
                    }
                }
                _ if !status.is_empty() && status != last_status => {
                    job.log(format!("  {status}"));
                    last_status = status.to_string();
                }
                _ => {}
            }
        }
    }
    Ok(())
}

pub async fn run(
    job: &JobHandle,
    setup: &Setup,
    port: u16,
    account: Option<Account<'_>>,
    libraries: &[Library],
    models: &[String],
) -> Result<Outcome, String> {
    let client = client()?;
    let stream_client = streaming_client()?;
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
        let http = if step.progress { &stream_client } else { &client };
        if step.each_library {
            for l in libraries {
                job.log(format!("setup: {} ({})", step.name, l.folder));
                let mut v = vars.clone();
                v.insert("library.name", l.folder.clone());
                v.insert("library.type", l.kind.clone());
                v.insert("library.path", format!("{mount}/{}", l.folder));
                send(job, http, port, step, &v)
                    .await
                    .map_err(|e| format!("{} ({}): {e}", step.name, l.folder))?;
            }
        } else if step.each_model {
            for m in models {
                job.log(format!("setup: {} ({m})", step.name));
                let mut v = vars.clone();
                v.insert("model", m.clone());
                send(job, http, port, step, &v)
                    .await
                    .map_err(|e| format!("{} ({m}): {e}", step.name))?;
            }
        } else {
            job.log(format!("setup: {}", step.name));
            send(job, http, port, step, &vars)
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
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves one answer whose body ends when the connection closes (a streamed answer).
    async fn serve_stream(body: &'static str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = s.read(&mut buf).await.unwrap();
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n";
            s.write_all(head.as_bytes()).await.unwrap();
            s.write_all(body.as_bytes()).await.unwrap();
            s.shutdown().await.unwrap();
        });
        port
    }

    fn pull_step() -> Step {
        Step {
            name: "Downloading the models you picked".into(),
            method: "POST".into(),
            path: "/api/pull".into(),
            query: BTreeMap::new(),
            body: Some(json!({"model": "${model}", "stream": true})),
            each_library: false,
            each_model: true,
            progress: true,
        }
    }

    #[tokio::test]
    async fn a_streamed_pull_logs_progress_and_fails_on_an_error_line() {
        let body = "{\"status\":\"pulling manifest\"}\n\
            {\"status\":\"downloading abc\",\"digest\":\"sha256:1\",\"total\":1000,\"completed\":100}\n\
            {\"status\":\"downloading abc\",\"digest\":\"sha256:1\",\"total\":1000,\"completed\":550}\n\
            {\"status\":\"success\"}\n";
        let port = serve_stream(body).await;
        let (job, log) = JobHandle::for_test();
        let vars = BTreeMap::from([("model", "qwen3:4b".to_string())]);
        send(&job, &streaming_client().unwrap(), port, &pull_step(), &vars)
            .await
            .unwrap();
        let events = log.lock().unwrap().events.clone();
        assert!(events.contains(&"  pulling manifest".to_string()), "{events:?}");
        assert!(
            events.contains(&"  downloading abc: 10%".to_string()),
            "{events:?}"
        );
        assert!(
            events.contains(&"  downloading abc: 55%".to_string()),
            "{events:?}"
        );
        assert!(events.contains(&"  success".to_string()), "{events:?}");

        let port = serve_stream(
            "{\"status\":\"pulling manifest\"}\n{\"error\":\"pull model manifest: file does not exist\"}\n",
        )
        .await;
        let (job, _) = JobHandle::for_test();
        let err = send(&job, &streaming_client().unwrap(), port, &pull_step(), &vars)
            .await
            .unwrap_err();
        assert!(err.contains("file does not exist"), "{err}");
    }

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
