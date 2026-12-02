//! Keeps the embedded web UI in step with the UI source.
//!
//! The daemon embeds `ui/build` into the binary when it is compiled, and it
//! allows that folder to be missing. So a stale or missing UI build would ship
//! an old UI with no error. This script fails the build in that case and tells
//! cargo to re-embed whenever the UI changes.

use std::fs;
use std::path::Path;
use std::time::SystemTime;

/// The newest modification time of any file under `dir` (None if there are none).
fn newest(dir: &Path) -> Option<SystemTime> {
    let mut latest: Option<SystemTime> = None;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let time = if path.is_dir() {
            newest(&path)
        } else {
            entry.metadata().and_then(|m| m.modified()).ok()
        };
        if let Some(time) = time {
            latest = Some(latest.map_or(time, |l| l.max(time)));
        }
    }
    latest
}

fn main() {
    let ui = Path::new("../../ui");
    for dir in ["build", "src", "static"] {
        println!("cargo:rerun-if-changed=../../ui/{dir}");
    }

    let built = match fs::metadata(ui.join("build/index.html")).and_then(|m| m.modified()) {
        Ok(time) => time,
        Err(_) => panic!(
            "ui/build is missing, so the web UI would be left out of the binary. \
             Run ci/build-release.sh (or `npm ci && npm run build` in ui/) first."
        ),
    };

    let source = ["src", "static"]
        .iter()
        .filter_map(|dir| newest(&ui.join(dir)))
        .max();
    if let Some(source) = source {
        if source > built {
            panic!(
                "ui/build is older than ui/src, so the binary would ship an old web UI. \
                 Run ci/build-release.sh (or `npm run build` in ui/) first."
            );
        }
    }
}
