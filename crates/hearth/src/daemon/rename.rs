//! Renaming a compose app: the containers are removed, the app's folders move, and it starts under
//! the new name. Named volumes keep their names, so no data is copied. A failed health check puts
//! everything back.

use super::State;
use super::db::Desired;
use super::engine::{self, read_files, write_files};
use super::health;
use super::jobs::{JobError, JobHandle};
use hearth_core::proto::{self, ComposeAction, Request};
use serde::Serialize;
use serde_yaml_ng::Value as Yaml;

const DATA_ROOT: &str = "/var/lib/hearth/data";

#[derive(Debug, Serialize)]
pub struct RenamePlan {
    pub from: String,
    pub to: String,
    pub title: Option<String>,
    /// What will happen, in words.
    pub steps: Vec<String>,
    #[serde(skip)]
    pub compose: String,
    #[serde(skip)]
    pub env: String,
}

/// The compose file and `.env` as they'll be under the new name.
fn rewrite(compose: &str, env: &str, from: &str, to: &str) -> Result<(String, String, Vec<String>), String> {
    let mut steps = Vec::new();
    let (old_data, new_data) = (format!("{DATA_ROOT}/{from}"), format!("{DATA_ROOT}/{to}"));
    // Only whole path components: `data/app` must not match `data/app-2`.
    let moved = |text: &str| -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(i) = rest.find(&old_data) {
            let after = &rest[i + old_data.len()..];
            let whole =
                !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
            out.push_str(&rest[..i]);
            out.push_str(if whole { &new_data } else { &old_data });
            rest = after;
        }
        out.push_str(rest);
        out
    };
    let mut doc: Yaml = serde_yaml_ng::from_str(&moved(compose)).map_err(|e| e.to_string())?;
    let root = doc.as_mapping_mut().ok_or("the compose file isn't a mapping")?;
    root.insert("name".into(), to.into());
    // Named volumes are called <project>_<key> unless they say otherwise: pin the old name.
    if let Some(volumes) = root.get_mut("volumes").and_then(Yaml::as_mapping_mut) {
        for (key, spec) in volumes.iter_mut() {
            let key = key.as_str().unwrap_or_default().to_string();
            if spec.is_null() {
                *spec = Yaml::Mapping(Default::default());
            }
            let Some(spec) = spec.as_mapping_mut() else {
                continue;
            };
            if spec.get("external").is_some() || spec.get("name").is_some() {
                continue;
            }
            let name = format!("{from}_{key}");
            steps.push(format!("keep using the volume {name}"));
            spec.insert("name".into(), name.into());
        }
    }
    // Networks hold no data: the default one just follows the new name.
    if let Some(networks) = root.get_mut("networks").and_then(Yaml::as_mapping_mut) {
        for (_, spec) in networks.iter_mut() {
            if let Some(m) = spec.as_mapping_mut()
                && m.get("external").is_none()
                && let Some(rest) = m
                    .get("name")
                    .and_then(Yaml::as_str)
                    .and_then(|n| n.strip_prefix(&format!("{from}_")))
            {
                let name = format!("{to}_{rest}");
                m.insert("name".into(), name.into());
            }
        }
    }
    let compose = serde_yaml_ng::to_string(&doc).map_err(|e| e.to_string())?;
    let env = moved(env);
    Ok((compose, env, steps))
}

pub async fn plan(st: &State, from: &str, to: &str) -> Result<RenamePlan, String> {
    if !proto::is_valid_hearth_app_name(to) {
        return Err(format!(
            "'{to}' can't be an app name: use lowercase letters, digits, '-' and '_'"
        ));
    }
    let hearth = engine::hearth_apps(st).await?;
    let (all, _) = super::apps::list(st).await;
    if hearth.iter().any(|a| a == to) || all.iter().any(|a| a.summary.id == to) {
        return Err(format!("an app named '{to}' already exists"));
    }
    if !hearth.iter().any(|a| a == from) || super::kinds::find(st, from).await.is_some() {
        return Err(format!(
            "only compose apps managed by Hearth can be renamed, and '{from}' isn't one"
        ));
    }
    let (compose, env) = read_files(st, from).await?;
    let (new_compose, new_env, extra) = rewrite(&compose, &env, from, to)?;
    let mut steps = vec![
        format!("stop {from} and remove its containers (data stays)"),
        format!("move its files, history and backups to '{to}'"),
    ];
    if new_env != env || new_compose.contains(&format!("{DATA_ROOT}/{to}")) {
        steps.push(format!("move its data folder to {DATA_ROOT}/{to}"));
    }
    steps.extend(extra);
    steps.push("start it again and check its health (undone if that fails)".into());
    let title = serde_yaml_ng::from_str::<Yaml>(&compose)
        .ok()
        .and_then(|d| d.get("x-hearth")?.get("title")?.as_str().map(str::to_string));
    Ok(RenamePlan {
        from: from.to_string(),
        to: to.to_string(),
        title,
        steps,
        compose: new_compose,
        env: new_env,
    })
}

/// Writes `compose` and `env` for `app`, brings it up and (when it should run) checks health.
async fn bring_up(
    st: &State,
    job: &JobHandle,
    app: &str,
    files: (&str, &str),
    message: &str,
    actor: &str,
    run: bool,
) -> Result<(), String> {
    write_files(st, app, files.0, files.1, message, actor).await?;
    engine::compose(
        st,
        job,
        app,
        ComposeAction::Up {
            no_start: !run,
            no_deps: false,
            force_recreate: false,
        },
        &[],
    )
    .await?;
    if run {
        let config = engine::compose_config(st, app).await?;
        let spec = engine::gate_spec(st, app, engine::service_names(&config), files.0);
        health::wait_healthy(st, job, &spec).await?;
    }
    Ok(())
}

async fn move_folders(st: &State, from: &str, to: &str) -> Result<(), String> {
    st.helper
        .call(&Request::RenameApp {
            from: from.to_string(),
            to: to.to_string(),
        })
        .await
        .map(|_| ())
}

pub async fn rename(
    st: &State,
    job: &JobHandle,
    from: &str,
    to: &str,
    actor: &str,
) -> Result<serde_json::Value, JobError> {
    let p = plan(st, from, to).await?;
    let (old_compose, old_env) = read_files(st, from).await?;
    let run = engine::desired(st, from) == Desired::Running;
    job.log(format!("removing {from}'s containers"));
    engine::compose(st, job, from, ComposeAction::Down { volumes: false }, &[]).await?;

    let attempt = async {
        job.log(format!("moving the app's folders to '{to}'"));
        move_folders(st, from, to).await?;
        let result = bring_up(
            st,
            job,
            to,
            (&p.compose, &p.env),
            &format!("renamed from {from}"),
            actor,
            run,
        )
        .await;
        if result.is_err() {
            job.log("undoing the rename");
            let _ = engine::compose(st, job, to, ComposeAction::Down { volumes: false }, &[]).await;
            move_folders(st, to, from).await?;
        }
        result
    }
    .await;

    if let Err(e) = attempt {
        job.log(format!("the rename failed: {e}"));
        job.log(format!("starting {from} again"));
        let back = bring_up(
            st,
            job,
            from,
            (&old_compose, &old_env),
            "rename undone",
            "hearth",
            run,
        )
        .await;
        return match back {
            Ok(()) => Err(JobError::rolled_back(format!(
                "{e}\nThe app is back under '{from}'."
            ))),
            Err(re) => Err(JobError::rollback_failed(format!(
                "{e}\nRollback also failed: {re}"
            ))),
        };
    }

    st.with_db(|db| db.rename_app(from, to))
        .map_err(|e| format!("renamed, but Hearth's records couldn't be updated: {e}"))?;
    if let Some(problem) = st.proxies.sync(st).remove(to) {
        job.log(format!("warning: HTTPS: {problem}"));
    }
    job.log(format!("{from} is now '{to}'"));
    Ok(serde_json::json!({ "app": to, "from": from }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn volumes_keep_their_names_and_data_paths_move() {
        let compose = "name: old\nservices:\n  a:\n    image: x\n    volumes:\n      - db:/db\n      - /var/lib/hearth/data/old/c:/c\n      - /var/lib/hearth/data/old-2:/d\nvolumes:\n  db:\n  other:\n    name: fixed\nnetworks:\n  default:\n    name: old_default\n";
        let (new, env, steps) =
            rewrite(compose, "APP_DATA=/var/lib/hearth/data/old\n", "old", "new").unwrap();
        let doc: Yaml = serde_yaml_ng::from_str(&new).unwrap();
        assert_eq!(doc["name"].as_str(), Some("new"));
        assert_eq!(doc["volumes"]["db"]["name"].as_str(), Some("old_db"));
        assert_eq!(doc["volumes"]["other"]["name"].as_str(), Some("fixed"));
        assert_eq!(doc["networks"]["default"]["name"].as_str(), Some("new_default"));
        assert!(new.contains("/var/lib/hearth/data/new/c:/c"), "{new}");
        assert!(new.contains("/var/lib/hearth/data/old-2:/d"), "{new}");
        assert_eq!(env, "APP_DATA=/var/lib/hearth/data/new\n");
        assert_eq!(steps, vec!["keep using the volume old_db"]);
    }
}
