#!/usr/bin/env bash
# Builds the web UI first, then the release binary. Always use this instead of
# a bare `cargo build`: the daemon embeds ui/build, so the UI must be rebuilt
# before the binary, or the binary ships an old UI.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
(cd "$root/ui" && npm install --legacy-peer-deps && npm run build)
cd "$root" && cargo build --release -p hearth
