//! Release notes for an app's waiting updates, so breaking changes are seen before updating.
//!
//! The image's `org.opencontainers.image.source` label names its source repo. For GitHub repos the
//! releases newer than the running version are fetched (public API, no token, 60 calls an hour per
//! IP) and any that mention "breaking" are flagged. Other hosts get only a link.

use super::State;
use super::api::{ApiError, find_app};
use super::auth::Principal;
use axum::extract::{Path, State as AxState};
use axum::routing::get;
use axum::{Json, Router};
use hearth_core::model::scopes;
use hearth_core::output::Envelope;
use hearth_registry::{ImageRef, Platform};
use serde::{Deserialize, Serialize};

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

const MAX_RELEASES: usize = 10;
const MAX_BODY: usize = 6000;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Release {
    pub tag: String,
    pub name: String,
    pub url: String,
    pub published_at: Option<String>,
    pub body: String,
    pub breaking: bool,
}

#[derive(Debug, Serialize)]
pub struct ServiceNotes {
    pub service: String,
    pub reference: String,
    pub running_version: Option<String>,
    pub latest_version: Option<String>,
    /// The source repo link, when the image names one.
    pub source: Option<String>,
    /// Where to read all releases (GitHub releases page, else the source link).
    pub releases_url: Option<String>,
    pub releases: Vec<Release>,
    pub breaking: bool,
    /// Why there are no notes, in a sentence.
    pub note: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    name: Option<String>,
    html_url: String,
    published_at: Option<String>,
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// `owner/repo` from a GitHub URL (https, git@, with or without .git or extra path).
pub fn github_repo(source: &str) -> Option<String> {
    let rest = source
        .trim()
        .trim_start_matches("git+")
        .strip_prefix("https://github.com/")
        .or_else(|| source.strip_prefix("http://github.com/"))
        .or_else(|| source.strip_prefix("git@github.com:"))?;
    let mut parts = rest.split('/').filter(|p| !p.is_empty());
    let owner = parts.next()?;
    let repo = parts.next()?.trim_end_matches(".git");
    (!repo.is_empty()).then(|| format!("{owner}/{repo}"))
}

fn norm(v: &str) -> String {
    v.trim().trim_start_matches(['v', 'V']).to_ascii_lowercase()
}

/// Whether a release tag is the running version (tags and image versions differ in a leading "v",
/// and linuxserver-style versions carry a build suffix such as `-ls62`).
fn is_version(tag: &str, version: &str) -> bool {
    let (t, v) = (norm(tag), norm(version));
    !t.is_empty() && (t == v || v.starts_with(&format!("{t}-")) || t.starts_with(&format!("{v}-")))
}

fn is_breaking(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("breaking") || t.contains("backwards incompatible") || t.contains("backward incompatible")
}

/// The releases (newest first) after the running version. If the running version isn't in the list,
/// the newest few are returned and `found` is false.
fn newer_than(list: Vec<GhRelease>, running: Option<&str>) -> (Vec<Release>, bool) {
    let mut out = Vec::new();
    let mut found = false;
    for r in list.into_iter().filter(|r| !r.draft && !r.prerelease) {
        if running.is_some_and(|v| is_version(&r.tag_name, v)) {
            found = true;
            break;
        }
        if out.len() == MAX_RELEASES {
            continue;
        }
        let body = r.body.unwrap_or_default();
        let name = r
            .name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| r.tag_name.clone());
        let breaking = is_breaking(&body) || is_breaking(&name);
        let body = if body.len() > MAX_BODY {
            let cut = (0..=MAX_BODY)
                .rev()
                .find(|i| body.is_char_boundary(*i))
                .unwrap_or(0);
            format!("{}\n…", &body[..cut])
        } else {
            body
        };
        out.push(Release {
            tag: r.tag_name,
            name,
            url: r.html_url,
            published_at: r.published_at,
            body,
            breaking,
        });
    }
    (out, found)
}

pub fn routes() -> Router<State> {
    Router::new().route("/v1/apps/{id}/release-notes", get(notes))
}

async fn notes(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Vec<ServiceNotes>> {
    p.require(scopes::READ)?;
    let app = find_app(&st, &id).await?;
    let http = reqwest::Client::builder()
        .user_agent(concat!("hearth/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .ok();
    let mut out = Vec::new();
    for img in app.summary.images {
        let latest_version = img.latest.as_ref().and_then(|l| l.version.clone());
        let mut n = ServiceNotes {
            service: img.service,
            reference: img.reference.clone(),
            running_version: img.running_version.clone(),
            latest_version,
            source: None,
            releases_url: None,
            releases: Vec::new(),
            breaking: false,
            note: None,
        };
        let source = match ImageRef::parse(&img.reference) {
            Ok(r) => st
                .registry
                .describe(&r, &Platform::host())
                .await
                .ok()
                .and_then(|d| d.source),
            Err(_) => None,
        };
        n.source = source.clone();
        match source.as_deref().and_then(github_repo) {
            None if source.is_some() => {
                n.releases_url = source;
                n.note = Some("The source isn't on GitHub, so Hearth can only link to it.".into());
            }
            None => n.note = Some("The image doesn't say where its source is.".into()),
            Some(repo) => {
                n.releases_url = Some(format!("https://github.com/{repo}/releases"));
                let url = format!("https://api.github.com/repos/{repo}/releases?per_page=30");
                let res = match &http {
                    Some(h) => h
                        .get(&url)
                        .header("Accept", "application/vnd.github+json")
                        .send()
                        .await
                        .and_then(reqwest::Response::error_for_status),
                    None => {
                        n.note = Some("Couldn't make a web client.".into());
                        out.push(n);
                        continue;
                    }
                };
                match res {
                    Ok(resp) => match resp.json::<Vec<GhRelease>>().await {
                        Ok(list) if list.is_empty() => {
                            n.note = Some("The project doesn't publish GitHub releases.".into());
                        }
                        Ok(list) => {
                            let (rels, found) = newer_than(list, img.running_version.as_deref());
                            if !found {
                                n.note = Some(
                                    "Couldn't match the running version to a release, so these are the newest ones."
                                        .into(),
                                );
                            } else if rels.is_empty() {
                                n.note = Some("No newer releases than the running version.".into());
                            }
                            n.breaking = rels.iter().any(|r| r.breaking);
                            n.releases = rels;
                        }
                        Err(e) => n.note = Some(format!("GitHub's answer couldn't be read: {e}")),
                    },
                    Err(e) => {
                        n.note = Some(
                            if e.status().is_some_and(|s| s.as_u16() == 403 || s.as_u16() == 429) {
                                "GitHub's hourly limit is used up; try again later.".into()
                            } else {
                                format!("Couldn't reach GitHub: {e}")
                            },
                        );
                    }
                }
            }
        }
        out.push(n);
    }
    Ok(Json(Envelope::success(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gh(tag: &str, body: &str) -> GhRelease {
        GhRelease {
            tag_name: tag.into(),
            name: None,
            html_url: format!("https://x/{tag}"),
            published_at: None,
            body: Some(body.into()),
            draft: false,
            prerelease: false,
        }
    }

    #[test]
    fn repo_from_source() {
        assert_eq!(
            github_repo("https://github.com/immich-app/immich").as_deref(),
            Some("immich-app/immich")
        );
        assert_eq!(github_repo("https://github.com/a/b.git").as_deref(), Some("a/b"));
        assert_eq!(github_repo("git@github.com:a/b.git").as_deref(), Some("a/b"));
        assert_eq!(
            github_repo("https://github.com/a/b/tree/main/x").as_deref(),
            Some("a/b")
        );
        assert_eq!(github_repo("https://gitlab.com/a/b"), None);
        assert_eq!(github_repo("https://github.com/a"), None);
    }

    #[test]
    fn versions_match() {
        assert!(is_version("v2.3.1", "2.3.1"));
        assert!(is_version("12.4", "12.4-ls62"));
        assert!(!is_version("2.3", "2.3.1"));
    }

    #[test]
    fn picks_newer_and_flags_breaking() {
        let list = vec![
            gh("v3.0.0", "## Breaking changes\nx"),
            gh("v2.1.0", "fixes"),
            gh("v2.0.0", "old"),
        ];
        let (r, found) = newer_than(list, Some("2.0.0"));
        assert!(found);
        assert_eq!(
            r.iter().map(|r| r.tag.as_str()).collect::<Vec<_>>(),
            ["v3.0.0", "v2.1.0"]
        );
        assert!(r[0].breaking && !r[1].breaking);
    }

    #[test]
    fn unknown_running_version_gives_newest() {
        let (r, found) = newer_than(vec![gh("v1", ""), gh("v0", "")], Some("9"));
        assert!(!found);
        assert_eq!(r.len(), 2);
    }
}
