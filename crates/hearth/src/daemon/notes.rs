//! Per-app notes: known fixes and gotchas, shown on the app's page. Plain text in
//! `<state>/notes/<app>.md`. Anyone who can see the app can read them; only admins can change them.

use super::State;
use super::api::{ApiError, find_app};
use super::api_changes::can_write;
use super::auth::Principal;
use axum::extract::{Path, State as AxState};
use axum::routing::get;
use axum::{Json, Router};
use hearth_core::Error;
use hearth_core::model::scopes;
use hearth_core::output::Envelope;
use serde::{Deserialize, Serialize};

type ApiResult<T> = Result<Json<Envelope<T>>, ApiError>;

const MAX_LEN: usize = 20_000;

#[derive(Serialize, Deserialize)]
pub struct Notes {
    pub text: String,
}

/// App ids are already safe names, but never let one walk out of the notes folder.
fn safe(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
}

fn path(st: &State, id: &str) -> std::path::PathBuf {
    st.state_dir.join("notes").join(format!("{id}.md"))
}

pub fn routes() -> Router<State> {
    Router::new().route("/v1/apps/{id}/notes", get(show).put(set))
}

async fn show(AxState(st): AxState<State>, p: Principal, Path(id): Path<String>) -> ApiResult<Notes> {
    p.require(scopes::READ)?;
    find_app(&st, &id).await?;
    let text = if safe(&id) {
        std::fs::read_to_string(path(&st, &id)).unwrap_or_default()
    } else {
        String::new()
    };
    Ok(Json(Envelope::success(Notes { text })))
}

async fn set(
    AxState(st): AxState<State>,
    p: Principal,
    Path(id): Path<String>,
    Json(n): Json<Notes>,
) -> ApiResult<Notes> {
    p.require(scopes::READ)?;
    can_write(&p)?;
    find_app(&st, &id).await?;
    if !safe(&id) {
        return Err(Error::Usage(format!("can't keep notes for '{id}'")).into());
    }
    if n.text.len() > MAX_LEN {
        return Err(Error::Usage(format!("notes are limited to {MAX_LEN} characters")).into());
    }
    let file = path(&st, &id);
    let res = if n.text.trim().is_empty() {
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        std::fs::create_dir_all(file.parent().unwrap_or(&st.state_dir)).and_then(|()| {
            let tmp = file.with_extension("md.tmp");
            std::fs::write(&tmp, &n.text).and_then(|()| std::fs::rename(&tmp, &file))
        })
    };
    res.map_err(|e| Error::Other(format!("can't save the notes: {e}")))?;
    Ok(Json(Envelope::success(n)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn safe_ids() {
        assert!(super::safe("music-assistant"));
        assert!(!super::safe("../etc"));
        assert!(!super::safe(".hidden"));
        assert!(!super::safe("a/b"));
    }
}
