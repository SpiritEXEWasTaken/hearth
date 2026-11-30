//! Guided setup: the questions an entry asks at install and the first-run steps Hearth then does
//! through the app's own web API.
//!
//! Steps are data, never scripts: each is one HTTP request to the app's web port, with a few
//! `${…}` placeholders filled in from the answers.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Setup {
    /// Ask for an admin account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<Account>,
    /// Make a library for each recognised subfolder of a folder option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub libraries: Option<Libraries>,
    /// Asked before the steps: they only run when the app still needs its first-run setup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needed: Option<Needed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    /// What Hearth can't do itself, in words. `${server_ip}` and `${web_port}` are filled in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checklist: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Account {
    #[serde(default = "admin")]
    pub default_user: String,
    #[serde(default = "eight")]
    pub min_password: usize,
    /// `.env` variables the compose file takes the account from, for apps that create it
    /// themselves at the first start. Otherwise the steps create it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
}

fn admin() -> String {
    "admin".into()
}
fn eight() -> usize {
    8
}

/// Where the username and password are kept in `.env` when the entry names no variables.
pub const USER_ENV: &str = "HEARTH_ADMIN_USER";
pub const PASSWORD_ENV: &str = "HEARTH_ADMIN_PASSWORD";

impl Account {
    pub fn user_var(&self) -> &str {
        self.user_env.as_deref().unwrap_or(USER_ENV)
    }
    pub fn password_var(&self) -> &str {
        self.password_env.as_deref().unwrap_or(PASSWORD_ENV)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Libraries {
    /// The folder option whose subfolders become libraries.
    pub option: String,
    /// Where that folder is inside the app (`/media`).
    pub mount: String,
    /// Library type → folder names (lowercase) that suggest it.
    pub types: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Library {
    /// Subfolder name, also the library's name.
    pub folder: String,
    /// One of the entry's library types.
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Needed {
    pub path: String,
    /// With `pointer` and `equals`: setup is needed when that JSON value matches. Without: setup is
    /// needed when the request succeeds at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equals: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Step {
    /// Shown while it runs ("Creating your account").
    pub name: String,
    /// `GET` or `POST`.
    #[serde(default = "post")]
    pub method: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query: BTreeMap<String, String>,
    /// JSON body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    /// Run once for each library.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub each_library: bool,
}

fn post() -> String {
    "POST".into()
}

/// Placeholders usable in steps, and those only for `each_library` steps.
pub const STEP_VARS: &[&str] = &["username", "password"];
pub const LIBRARY_VARS: &[&str] = &["library.name", "library.type", "library.path"];
pub const CHECKLIST_VARS: &[&str] = &["server_ip", "web_port"];

/// Replaces each `${name}` found in `vars`, in one pass (values are never expanded again).
/// Unknown names stay as they are.
pub fn fill(text: &str, vars: &BTreeMap<&str, String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after
            .find('}')
            .and_then(|end| vars.get(&after[..end]).map(|v| (end, v)))
        {
            Some((end, v)) => {
                out.push_str(v);
                rest = &after[end + 1..];
            }
            None => {
                out.push_str("${");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// [`fill`] on every string of a JSON body.
pub fn fill_json(v: &Value, vars: &BTreeMap<&str, String>) -> Value {
    match v {
        Value::String(s) => Value::String(fill(s, vars)),
        Value::Array(a) => Value::Array(a.iter().map(|x| fill_json(x, vars)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), fill_json(x, vars))).collect()),
        other => other.clone(),
    }
}

/// The names used as `${name}` in a text.
pub fn placeholders(text: &str) -> Vec<&str> {
    text.split("${")
        .skip(1)
        .filter_map(|p| p.split_once('}').map(|(n, _)| n))
        .collect()
}

/// Libraries suggested by the folder names.
pub fn detect(spec: &Libraries, folders: &[String]) -> Vec<Library> {
    folders
        .iter()
        .filter_map(|f| {
            let low = f.to_lowercase();
            let (kind, _) = spec.types.iter().find(|(_, names)| names.contains(&low))?;
            Some(Library {
                folder: f.clone(),
                kind: kind.clone(),
            })
        })
        .collect()
}

/// Problems with chosen libraries.
pub fn check_libraries(spec: &Libraries, chosen: &[Library]) -> Vec<String> {
    let mut out = Vec::new();
    for l in chosen {
        if l.folder.is_empty() || l.folder.starts_with('.') || l.folder.contains(['/', '\n']) {
            out.push(format!("'{}' isn't a folder name", l.folder));
        }
        if !spec.types.contains_key(&l.kind) {
            out.push(format!(
                "'{}' isn't a library type; use one of: {}",
                l.kind,
                spec.types.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    out
}

/// Problems with the chosen account. An empty password means "make one up".
pub fn check_account(spec: &Account, user: &str, password: &str) -> Vec<String> {
    let mut out = Vec::new();
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    if user.is_empty() || user.len() > 32 || !user.chars().all(plain) {
        out.push("Username: use 1 to 32 letters, digits, '.', '_' or '-'".into());
    }
    if !password.is_empty() {
        let n = password.chars().count();
        if n < spec.min_password || n > 128 {
            out.push(format!(
                "Password: use {} to 128 characters, or leave it empty to get one made up",
                spec.min_password
            ));
        }
        if password.contains('\'') || password.chars().any(char::is_control) {
            out.push("Password: single quotes and line breaks can't be used".into());
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fill_is_one_pass_and_keeps_unknown_names() {
        let vars = BTreeMap::from([
            ("username", "${password}".to_string()),
            ("password", "pw".to_string()),
        ]);
        assert_eq!(
            fill("a ${username} ${other} ${", &vars),
            "a ${password} ${other} ${"
        );
        let body = serde_json::json!({"Name": "${password}", "n": 3, "l": ["${password}"]});
        assert_eq!(
            fill_json(&body, &vars),
            serde_json::json!({"Name": "pw", "n": 3, "l": ["pw"]})
        );
        assert_eq!(placeholders("${a}/x/${b.c}"), vec!["a", "b.c"]);
    }

    #[test]
    fn libraries_come_from_folder_names() {
        let spec = Libraries {
            option: "media".into(),
            mount: "/media".into(),
            types: BTreeMap::from([
                ("movies".to_string(), vec!["movies".to_string()]),
                ("tvshows".to_string(), vec!["shows".to_string(), "tv".to_string()]),
            ]),
        };
        let got = detect(&spec, &["Movies".into(), "TV".into(), "Backups".into()]);
        assert_eq!(got.len(), 2);
        assert_eq!(
            (got[0].folder.as_str(), got[0].kind.as_str()),
            ("Movies", "movies")
        );
        assert_eq!(got[1].kind, "tvshows");
        let bad = Library {
            folder: "../x".into(),
            kind: "games".into(),
        };
        assert_eq!(check_libraries(&spec, &[bad]).len(), 2);
    }

    #[test]
    fn account_rules() {
        let a: Account = serde_json::from_str("{}").unwrap();
        assert_eq!(a.default_user, "admin");
        assert_eq!(a.user_var(), USER_ENV);
        assert!(check_account(&a, "admin", "").is_empty());
        assert!(check_account(&a, "luna.b", "long enough $ \"x\"").is_empty());
        assert_eq!(check_account(&a, "a b", "short").len(), 2);
        assert_eq!(check_account(&a, "admin", "it's long enough").len(), 1);
    }
}
