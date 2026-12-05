//! Notifications, batch 1: the Telegram channel (token, chat, "find my chat", "send a test").
//!
//! The bot token is a secret: it lives only in `<state>/notify/telegram.json` (mode 0600, like the
//! DuckDNS token) and is never put in the database, API responses, logs, error texts or messages.
//! Later batches (events, quiet hours, webhook) call [`send`] to deliver messages.
//!
//! `HEARTH_TELEGRAM_API` replaces `https://api.telegram.org`; it exists for the end-to-end tests,
//! which talk to a fake Telegram server and never the real one.

use super::State;
use super::api::ApiError;
use super::auth::Principal;
use axum::extract::State as AxState;
use axum::routing::{get, post};
use axum::{Json, Router};
use hearth_core::Error;
use hearth_core::model::scopes;
use hearth_core::output::Envelope;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

fn ok<T: Serialize>(data: T) -> ApiResult<T> {
    Ok(Json(Envelope::success(data)))
}

pub fn routes() -> Router<State> {
    Router::new()
        .route("/v1/notify", get(show))
        .route(
            "/v1/notify/telegram",
            axum::routing::put(telegram_set).delete(telegram_remove),
        )
        .route("/v1/notify/telegram/find-chat", post(find_chat))
        .route("/v1/notify/test", post(test))
}

// ----- storage -----

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct TelegramConfig {
    token: String,
    chat_id: Option<String>,
    bot_username: Option<String>,
}

/// When and how the channel last worked. Nothing secret in here.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Health {
    last_ok_at: Option<i64>,
    last_error: Option<String>,
    last_error_at: Option<i64>,
}

fn dir(state: &State) -> PathBuf {
    state.state_dir.join("notify")
}

/// True when a bot token is saved (events are only queued then).
pub fn is_configured(state_dir: &Path) -> bool {
    state_dir.join("notify").join("telegram.json").exists()
}

fn load_config(state: &State) -> Option<TelegramConfig> {
    let text = std::fs::read_to_string(dir(state).join("telegram.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_config(state: &State, cfg: &TelegramConfig) -> Result<(), String> {
    std::fs::create_dir_all(dir(state)).map_err(|e| e.to_string())?;
    write_private(
        &dir(state).join("telegram.json"),
        &serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?,
    )
}

fn load_health(state: &State) -> Health {
    std::fs::read_to_string(dir(state).join("health.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn record(state: &State, result: &Result<(), String>) {
    let mut h = load_health(state);
    let now = super::db::now();
    match result {
        Ok(()) => {
            h.last_ok_at = Some(now);
            h.last_error = None;
        }
        Err(e) => {
            h.last_error = Some(e.clone());
            h.last_error_at = Some(now);
        }
    }
    if let Ok(t) = serde_json::to_string(&h) {
        let _ = std::fs::create_dir_all(dir(state));
        let _ = write_private(&dir(state).join("health.json"), &t);
    }
}

fn write_private(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

// ----- validation -----

/// A BotFather token looks like `123456789:AAH…` (digits, a colon, 30+ URL-safe characters).
pub fn valid_token(token: &str) -> Result<String, String> {
    let t = token.trim();
    let ok = t.split_once(':').is_some_and(|(id, secret)| {
        !id.is_empty()
            && id.len() <= 20
            && id.bytes().all(|b| b.is_ascii_digit())
            && secret.len() >= 30
            && secret.len() <= 80
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    if ok {
        Ok(t.to_string())
    } else {
        Err("that doesn't look like a bot token (BotFather gives one like 123456789:AA…)".into())
    }
}

/// A Telegram chat id is a whole number (private chats are positive).
pub fn valid_chat_id(id: &str) -> Result<String, String> {
    let t = id.trim();
    let digits = t.strip_prefix('-').unwrap_or(t);
    if !digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|b| b.is_ascii_digit()) {
        Ok(t.to_string())
    } else {
        Err("a chat ID is a number like 123456789 (use \"Find my chat\" after sending the bot /start)".into())
    }
}

// ----- the Telegram Bot API -----

fn api_base() -> String {
    std::env::var("HEARTH_TELEGRAM_API")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://api.telegram.org".into())
        .trim_end_matches('/')
        .to_string()
}

/// What went wrong with one Bot API call.
#[derive(Debug)]
struct CallError {
    text: String,
    /// Worth trying again (network trouble, 5xx, 429).
    retry: bool,
    /// Seconds Telegram asked us to wait (429).
    retry_after: Option<u64>,
}

/// Calls a Bot API method. Error texts never contain the token or the request URL.
async fn call(token: &str, method: &str, body: Value) -> Result<Value, CallError> {
    call_at(&api_base(), token, method, body).await
}

/// [`call`] against another server (the retry tests use their own).
async fn call_at(base: &str, token: &str, method: &str, body: Value) -> Result<Value, CallError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(concat!("hearth/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| CallError {
            text: "cannot start the HTTP client".into(),
            retry: false,
            retry_after: None,
        })?;
    let url = format!("{base}/bot{token}/{method}");
    let resp = client.post(url).json(&body).send().await.map_err(|e| {
        // `without_url` keeps the token (part of the URL) out of the message.
        let e = e.without_url();
        let why = if e.is_timeout() {
            "timed out"
        } else if e.is_connect() {
            "cannot connect"
        } else {
            "request failed"
        };
        CallError {
            text: scrub(&format!("Telegram is unreachable ({why})"), token),
            retry: true,
            retry_after: None,
        }
    })?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if status.is_success() && v["ok"].as_bool() == Some(true) {
        return Ok(v["result"].clone());
    }
    let desc = v["description"].as_str().unwrap_or("no details");
    let text = match status.as_u16() {
        401 => "Telegram rejected the bot token (revoked or mistyped?)".to_string(),
        404 => "Telegram doesn't know this bot token".to_string(),
        403 => format!("the bot can't write to that chat: {desc} (send the bot /start first)"),
        429 => "Telegram says slow down (rate limit)".to_string(),
        c => format!("Telegram answered {c}: {desc}"),
    };
    Err(CallError {
        text: scrub(&text, token),
        retry: status.as_u16() == 429 || status.is_server_error(),
        retry_after: v["parameters"]["retry_after"].as_u64(),
    })
}

fn scrub(text: &str, token: &str) -> String {
    let mut out = text.to_string();
    if !token.is_empty() {
        out = out.replace(token, "***");
        if let Some((_, secret)) = token.split_once(':') {
            out = out.replace(secret, "***");
        }
    }
    out
}

// ----- messages -----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Failed,
    Warn,
    Info,
}

impl Level {
    fn emoji(self) -> &'static str {
        match self {
            Level::Ok => "✅",
            Level::Failed => "❌",
            Level::Warn => "⚠️",
            Level::Info => "ℹ️",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub level: Level,
    pub title: String,
    /// One to three short lines.
    pub lines: Vec<String>,
    /// Send without a sound or vibration (`disable_notification`).
    pub silent: bool,
    /// A link to the Hearth page to open (only when a public address is set up).
    pub link: Option<String>,
}

const TELEGRAM_LIMIT: usize = 4096;

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Hides IPv4 addresses (messages must not give away the network layout).
fn hide_ips(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let start = rest.find(|c: char| c.is_ascii_digit()).unwrap_or(rest.len());
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        if rest.is_empty() {
            break;
        }
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let chunk = &rest[..end];
        let parts: Vec<&str> = chunk.split('.').collect();
        let is_ip = parts.len() == 4
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u16>().is_ok_and(|n| n <= 255));
        out.push_str(if is_ip { "(address hidden)" } else { chunk });
        rest = &rest[end..];
    }
    out
}

/// Telegram HTML: a bold title with the status emoji, then the lines. At most 4096 characters.
fn render(msg: &Message, token: &str) -> String {
    let clean = |s: &str| escape(&hide_ips(&scrub(s, token)));
    let head = format!("{} <b>{}</b>", msg.level.emoji(), clean(&msg.title));
    let mut body = msg
        .lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    // The link goes last and is never cut: only the plain text above it is shortened.
    let tail = msg
        .link
        .as_deref()
        .filter(|l| l.starts_with("https://") && !l.contains(['"', '<', '>', ' ']))
        .map(|l| format!("\n<a href=\"{l}\">Open in Hearth</a>"))
        .unwrap_or_default();
    loop {
        let text = if body.is_empty() {
            format!("{head}{tail}")
        } else {
            format!("{head}\n{}{tail}", clean(&body))
        };
        if text.chars().count() <= TELEGRAM_LIMIT {
            return text;
        }
        // Too long: cut the plain text (not the escaped HTML, which could split a tag) and retry.
        let keep = (body.chars().count() * 9 / 10).saturating_sub(1);
        body = body.chars().take(keep).collect::<String>() + "…";
        if body.chars().count() <= 1 {
            return head.chars().take(TELEGRAM_LIMIT).collect();
        }
    }
}

/// Sends a message to the configured chat. Tries up to `attempts` times with growing pauses
/// (`delays[i]` before try i+1) when Telegram is unreachable, and records the outcome for Settings.
/// A broken channel returns an error; it never panics and never blocks the caller beyond that.
async fn send_with(state: &State, msg: &Message, attempts: usize, delays: &[Duration]) -> Result<(), String> {
    let result = async {
        let cfg = load_config(state).ok_or("Telegram isn't set up")?;
        let chat = cfg
            .chat_id
            .clone()
            .ok_or("no chat is set yet (use \"Find my chat\")")?;
        let text = render(msg, &cfg.token);
        // Show the problem in Settings now, not after the last retry.
        deliver(
            &api_base(),
            &cfg.token,
            &chat,
            &text,
            msg.silent,
            attempts,
            delays,
            |e| record(state, &Err(e.to_string())),
        )
        .await
    }
    .await;
    record(state, &result);
    result
}

/// The retry loop: `delays[i]` before try i+1, or what Telegram's `retry_after` asks (at most 30 s).
/// `on_error` hears about every failed try.
#[allow(clippy::too_many_arguments)]
async fn deliver(
    base: &str,
    token: &str,
    chat: &str,
    text: &str,
    silent: bool,
    attempts: usize,
    delays: &[Duration],
    mut on_error: impl FnMut(&str),
) -> Result<(), String> {
    let mut last = String::new();
    for i in 0..attempts.max(1) {
        let body = json!({
            "chat_id": chat,
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
            "disable_notification": silent,
        });
        match call_at(base, token, "sendMessage", body).await {
            Ok(_) => return Ok(()),
            Err(e) => {
                last = e.text.clone();
                on_error(&last);
                if !e.retry || i + 1 >= attempts {
                    break;
                }
                let wait = e
                    .retry_after
                    .map(|s| Duration::from_secs(s.min(30)))
                    .or_else(|| delays.get(i).copied())
                    .unwrap_or(Duration::from_secs(30));
                tokio::time::sleep(wait).await;
            }
        }
    }
    Err(last)
}

/// Delivers a message in the background-friendly way: 3 tries, 5 s then 30 s apart.
pub async fn send(state: &State, msg: &Message) -> Result<(), String> {
    send_with(state, msg, 3, &[Duration::from_secs(5), Duration::from_secs(30)]).await
}

// ----- API -----

#[derive(Serialize)]
struct TelegramStatus {
    configured: bool,
    bot_username: Option<String>,
    chat_id: Option<String>,
    last_ok_at: Option<i64>,
    last_error: Option<String>,
    last_error_at: Option<i64>,
}

#[derive(Serialize)]
struct NotifyStatus {
    telegram: TelegramStatus,
}

fn status(state: &State) -> NotifyStatus {
    let cfg = load_config(state);
    let h = load_health(state);
    NotifyStatus {
        telegram: TelegramStatus {
            configured: cfg.is_some(),
            bot_username: cfg.as_ref().and_then(|c| c.bot_username.clone()),
            chat_id: cfg.as_ref().and_then(|c| c.chat_id.clone()),
            last_ok_at: h.last_ok_at,
            last_error: h.last_error,
            last_error_at: h.last_error_at,
        },
    }
}

async fn show(AxState(st): AxState<State>, p: Principal) -> ApiResult<NotifyStatus> {
    p.require(scopes::ADMIN)?;
    ok(status(&st))
}

#[derive(Deserialize)]
struct TelegramBody {
    /// Kept as is when left out (changing only the chat).
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    chat_id: Option<String>,
}

async fn telegram_set(
    AxState(st): AxState<State>,
    p: Principal,
    Json(b): Json<TelegramBody>,
) -> ApiResult<NotifyStatus> {
    p.require(scopes::ADMIN)?;
    let old = load_config(&st);
    let new_token = b
        .token
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(valid_token)
        .transpose()
        .map_err(Error::Usage)?;
    let chat_id = b
        .chat_id
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(valid_chat_id)
        .transpose()
        .map_err(Error::Usage)?;
    let mut cfg = match (&new_token, &old) {
        (Some(t), _) => {
            let me = call(t, "getMe", json!({}))
                .await
                .map_err(|e| Error::Usage(e.text))?;
            TelegramConfig {
                token: t.clone(),
                // Another bot: the old chat doesn't belong to it any more.
                chat_id: old
                    .as_ref()
                    .filter(|o| &o.token == t)
                    .and_then(|o| o.chat_id.clone()),
                bot_username: me["username"].as_str().map(str::to_string),
            }
        }
        (None, Some(o)) => o.clone(),
        (None, None) => return Err(Error::Usage("enter the bot token first".into()).into()),
    };
    if chat_id.is_some() {
        cfg.chat_id = chat_id;
    }
    save_config(&st, &cfg).map_err(Error::Other)?;
    tracing::info!(bot = ?cfg.bot_username, chat_set = cfg.chat_id.is_some(), by = %p.actor(), "telegram channel saved");
    ok(status(&st))
}

async fn telegram_remove(AxState(st): AxState<State>, p: Principal) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    for f in ["telegram.json", "health.json"] {
        let _ = std::fs::remove_file(dir(&st).join(f));
    }
    tracing::info!(by = %p.actor(), "telegram channel removed");
    ok(json!({ "removed": true }))
}

#[derive(Serialize, PartialEq, Debug)]
struct Chat {
    id: String,
    name: String,
}

/// The private chats in a `getUpdates` answer, newest first, without duplicates.
fn private_chats(updates: &Value) -> Vec<Chat> {
    let mut out: Vec<Chat> = Vec::new();
    for u in updates.as_array().into_iter().flatten().rev() {
        let chat = &u["message"]["chat"];
        if chat["type"].as_str() != Some("private") {
            continue;
        }
        let Some(id) = chat["id"].as_i64() else { continue };
        let id = id.to_string();
        if out.iter().any(|c| c.id == id) {
            continue;
        }
        let name = [chat["first_name"].as_str(), chat["last_name"].as_str()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let name = if name.is_empty() {
            chat["username"].as_str().unwrap_or("(no name)").to_string()
        } else {
            name
        };
        out.push(Chat { id, name });
    }
    out
}

async fn find_chat(AxState(st): AxState<State>, p: Principal) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    let cfg = load_config(&st).ok_or_else(|| Error::Usage("enter the bot token first".into()))?;
    let updates = call(&cfg.token, "getUpdates", json!({ "limit": 100, "timeout": 0 }))
        .await
        .map_err(|e| Error::Other(e.text))?;
    let chats = private_chats(&updates);
    ok(json!({ "chats": chats, "bot_username": cfg.bot_username }))
}

async fn test(AxState(st): AxState<State>, p: Principal) -> ApiResult<Value> {
    p.require(scopes::ADMIN)?;
    let msg = Message {
        level: Level::Info,
        title: format!("Hearth test from {}", st.hostname),
        lines: vec!["Notifications work. You can close this message.".into()],
        silent: false,
        link: None,
    };
    // One try: the person is waiting at the button, and the error is shown in Settings.
    send_with(&st, &msg, 1, &[]).await.map_err(Error::Other)?;
    ok(json!({ "sent": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "123456789:AAH-abcdefghijklmnopqrstuvwxyz012345";

    #[test]
    fn tokens_and_chat_ids_are_checked() {
        assert!(valid_token(TOKEN).is_ok());
        assert!(valid_token(&format!("  {TOKEN}\n")).is_ok());
        assert!(valid_token("nope").is_err());
        assert!(valid_token("abc:AAH-abcdefghijklmnopqrstuvwxyz012345").is_err());
        assert!(valid_chat_id("123456789").is_ok());
        assert!(valid_chat_id("-100123").is_ok());
        assert!(valid_chat_id("@name").is_err());
        assert!(valid_chat_id("").is_err());
    }

    #[test]
    fn the_token_never_survives_scrubbing() {
        let leaky = format!("error sending https://api.telegram.org/bot{TOKEN}/sendMessage");
        let clean = scrub(&leaky, TOKEN);
        assert!(!clean.contains("AAH-abcdefghijklmnopqrstuvwxyz012345"));
        assert!(!clean.contains(TOKEN));
    }

    #[test]
    fn messages_are_html_escaped_and_hide_tokens_and_addresses() {
        let m = Message {
            level: Level::Failed,
            title: "Update of <Jellyfin> failed".into(),
            lines: vec![
                format!("token {TOKEN} reached 192.168.1.20:8096"),
                "Open Updates & roll back.".into(),
            ],
            silent: false,
            link: None,
        };
        let t = render(&m, TOKEN);
        assert!(t.starts_with("❌ <b>Update of &lt;Jellyfin&gt; failed</b>\n"));
        assert!(t.contains("&amp;"));
        assert!(!t.contains("AAH-abcdefghijklmnopqrstuvwxyz012345"));
        assert!(!t.contains("192.168"));
        assert!(t.contains("(address hidden):8096"));
    }

    #[test]
    fn version_numbers_are_not_mistaken_for_addresses() {
        assert_eq!(
            hide_ips("update 10.11.2 to 10.12.0.1"),
            "update 10.11.2 to (address hidden)"
        );
        assert_eq!(hide_ips("1.2.3.4.5"), "1.2.3.4.5");
    }

    #[test]
    fn long_messages_are_cut_to_telegrams_limit_without_breaking_html() {
        let m = Message {
            level: Level::Info,
            title: "Big".into(),
            lines: vec!["<&>".repeat(3000)],
            silent: false,
            link: Some("https://home.duckdns.org/system".into()),
        };
        let t = render(&m, TOKEN);
        assert!(t.chars().count() <= TELEGRAM_LIMIT);
        assert!(t.starts_with("ℹ️ <b>Big</b>\n"));
        assert!(t.ends_with("<a href=\"https://home.duckdns.org/system\">Open in Hearth</a>"));
        // No half-cut entity at the end.
        let cut = t.rfind("\n<a href").unwrap_or(t.len());
        let tail = t[..cut].trim_end_matches('…');
        assert!(tail.ends_with(';') || !tail.contains('&') || tail.rfind('&') < tail.rfind(';'));
    }

    #[test]
    fn only_private_chats_are_offered() {
        let updates = json!([
            {"message": {"chat": {"id": -1001, "type": "group", "title": "Family"}}},
            {"message": {"chat": {"id": 42, "type": "private", "first_name": "Sam", "last_name": "Lee"}}},
            {"message": {"chat": {"id": 42, "type": "private", "first_name": "Sam"}}},
            {"message": {"chat": {"id": 7, "type": "private", "username": "kim"}}},
            {"edited_message": {}}
        ]);
        let chats = private_chats(&updates);
        assert_eq!(chats.len(), 2);
        assert_eq!(
            chats[0],
            Chat {
                id: "7".into(),
                name: "kim".into()
            }
        );
        assert_eq!(chats[1].id, "42");
    }

    /// A tiny Bot API that answers each request with the next canned (status, body), and counts them.
    async fn canned_server(
        answers: Vec<(u16, &'static str)>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let n = h.fetch_add(1, Ordering::SeqCst);
                let (status, body) = answers
                    .get(n)
                    .copied()
                    .unwrap_or((200, r#"{"ok":true,"result":{}}"#));
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        (base, hits)
    }

    #[tokio::test]
    async fn telegram_retry_after_is_honoured_before_the_next_try() {
        let (base, hits) = canned_server(vec![(
            429,
            r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":1}}"#,
        )])
        .await;
        let started = std::time::Instant::now();
        // The configured delay is long: only Telegram's "retry after 1 s" can explain a quick second try.
        let r = deliver(
            &base,
            TOKEN,
            "42",
            "hi",
            false,
            3,
            &[Duration::from_secs(20)],
            |_| {},
        )
        .await;
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(950) && took < Duration::from_secs(10),
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn server_errors_use_the_growing_delays_and_stop_after_the_last_try() {
        let five = (500, r#"{"ok":false,"description":"boom"}"#);
        let (base, hits) = canned_server(vec![five, five, five, five]).await;
        let mut errors = 0;
        let started = std::time::Instant::now();
        let r = deliver(
            &base,
            TOKEN,
            "42",
            "hi",
            false,
            3,
            &[Duration::from_millis(200), Duration::from_millis(400)],
            |_| errors += 1,
        )
        .await;
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "exactly 3 tries"
        );
        assert_eq!(errors, 3);
        assert!(started.elapsed() >= Duration::from_millis(600));
        assert!(!r.expect_err("fails").contains("AAH-"));
    }

    #[tokio::test]
    async fn a_refused_chat_is_not_retried() {
        let (base, hits) =
            canned_server(vec![(403, r#"{"ok":false,"description":"blocked by the user"}"#)]).await;
        let r = deliver(
            &base,
            TOKEN,
            "42",
            "hi",
            false,
            3,
            &[Duration::from_millis(10)],
            |_| {},
        )
        .await;
        assert!(r.is_err());
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
