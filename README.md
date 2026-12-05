# Hearth

[![CI](https://img.shields.io/github/actions/workflow/status/SpiritEXEWasTaken/hearth/ci.yml?branch=main&label=CI&logo=github)](https://github.com/SpiritEXEWasTaken/hearth/actions/workflows/ci.yml)
[![Licence](https://img.shields.io/badge/licence-Apache--2.0_OR_MIT-blue)](#licence)
![Rust](https://img.shields.io/badge/rust-1.90%2B-orange?logo=rust)
![Status](https://img.shields.io/badge/status-early_development-yellow)
![Last commit](https://img.shields.io/github/last-commit/SpiritEXEWasTaken/hearth)
![AI-assisted](https://img.shields.io/badge/AI--assisted-Claude-D97757?logo=claude&logoColor=white)

> [!WARNING]
> **AI-assisted.** This project was written with an AI assistant, Claude, Anthropic's AI model. The owner decides what it should do; Claude
> wrote most of the code, tests and docs. Don't assume a human has reviewed it line by line, and it has had no
> security audit. Hearth includes a helper that runs as root and changes apps and system packages, so read
> the code before you trust it with a server, and keep backups. It comes with no warranty.

A lightweight home-server manager: Docker Compose apps, a curated app store, OS updates on several distros,
files, storage, users and a web terminal. It's one static Rust binary, has a web UI and an Android app, and
uses under 30 MB of RAM when idle.

> **Status: early development (M5c done: web UI over HTTPS with sign-in, dashboard, app pages, system updates and packages, HTTPS for every app, and your own DuckDNS domain with Let's Encrypt).** Hearth shows every app (CasaOS,
> compose, rootless Docker) with state, health, memory and versions, and manages its own apps
> (install, start/stop that persists, apply, update, revert, backup/restore) with health checks and
> automatic rollback. CasaOS apps can be adopted in place, without restarting them; see
> [docs/migration-casaos.md](docs/migration-casaos.md). System updates work through PackageKit
> (Debian/Ubuntu, Fedora, openSUSE), pacman (Arch/CachyOS) and Flatpak, packages can be searched,
> installed and removed (with a full plan first), and Hearth never reboots by itself; see
> [docs/system-updates.md](docs/system-updates.md). Besides compose apps, systemd services, programs
> Hearth runs, links and packages can be apps; only those with a web page go on the main app list
> ([docs/app-kinds.md](docs/app-kinds.md)). The web UI runs on port 443 with a real Tailscale certificate
> or Hearth's own one, with an admin account created on first run ([docs/web-ui.md](docs/web-ui.md)).
> Apps can be installed from Hearth's own signed app store, with install options (GPU, editions) and host
> checks (CPU type, RAM, disk, ports, folders) instead of duplicate entries ([docs/store.md](docs/store.md)).
> Hearth can message you on Telegram about things that need attention (an app that is down, a failed
> backup or update, a full disk, a certificate about to expire), with quiet hours and a weekly digest
> ([docs/notifications.md](docs/notifications.md)). The Doctor (System → Doctor, or `hearth doctor`)
> checks disk space, the clock, a pending reboot and recent failures, can clean up unused Docker images
> (with a preview, and an optional weekly schedule that is off by default), and lets you mark a failure
> as fixed ([docs/doctor.md](docs/doctor.md)).

## Goals

- **Plain files.** Every app is a normal `compose.yaml` plus `.env`. `docker compose up` works without
  Hearth.
- **Safe updates.** Updates are found from registry digests and tags, and never downgrade or silently change
  your tag. You see a diff first. Updates are health-checked and rolled back automatically if they fail.
- **Honest commands.** Commands wait, show progress, verify the result and use clear exit codes. `--json`,
  `--dry-run` and `--yes` work everywhere.
- **Small and least-privileged.** An unprivileged daemon plus a tiny root helper. Reading status needs no
  root.
- **One app, one store entry.** Variants live inside an entry instead of duplicate entries. Store CI rejects
  duplicates.
- **Many distros.** System updates and packages on Debian/Ubuntu, Fedora/RHEL, openSUSE and
  Arch/CachyOS, with Flatpak optional.
- **Migrates from CasaOS** in place, without reinstalling apps.

## Repository layout

| Path | What |
|---|---|
| `crates/hearth-core` | Shared types: errors, exit codes, JSON output, API model, helper protocol, secret redaction |
| `crates/hearth-registry` | OCI registry client: tag digests, version labels, tag tracks |
| `crates/hearth-casaos` | Readers for CasaOS app files, `x-casaos` metadata and store layouts |
| `crates/hearth` | The `hearth` binary: CLI, daemon (`hearth daemon`) and root helper (`hearth helper`) |
| `packaging/` | systemd units, `install.sh`, the Claude Code skill |
| `docs/agent-guide.md` | How AI agents and scripts should use the CLI safely |
| `ci/smoke.sh` | End-to-end test against a real Docker, with the idle-memory budget |
| `ui/` | SvelteKit web UI, compiled to static files embedded in the binary; Playwright tests in `ui/tests` |
| `ci/e2e.sh` | Runs the web UI tests against a throwaway Hearth |
| `android/` | Kotlin + Jetpack Compose app (later milestone) |

## CLI exit codes

| Code | Meaning |
|---|---|
| 0 | OK |
| 1 | Error |
| 2 | Bad usage |
| 3 | Not found |
| 4 | Needs confirmation (re-run with `--yes`) |
| 5 | Not authorized |
| 6 | Health check failed, rolled back |
| 7 | Health check failed, rollback also failed |
| 10 | Updates available (with `--check`) |

## How it runs

| Process | Runs as | Does |
|---|---|---|
| `hearth helper` | root | Only a fixed list of typed operations: reading Docker and CasaOS files, running `docker compose` with fixed command lines for Hearth apps, writing app files (with history), tagging and removing images, backups, and system updates (PackageKit over D-Bus; pacman and Flatpak as transient systemd units). Accepts connections only from root and the `hearth` user. |
| `hearth daemon` | `hearth` | The API on `/run/hearth/hearth.sock` (group `hearth`) and over HTTPS on port 443 (web UI, sign-in required), registry checks, stats, SQLite state. Its only extra right is binding ports below 1024. |
| `hearth <command>` | you | The CLI. Members of the `hearth` group can read without sudo. Changes need a scoped token. |

Idle memory for helper + daemon is about 18 MB with the web UI, and CI fails above 30 MB.

## Install (from a release binary)

```sh
sudo packaging/install.sh --binary ./hearth --add-user "$USER"
hearth status
```

Then open `https://<server>/` and create the admin account with the code `install.sh` prints
(also `hearth web setup-code`).

## Building

```sh
(cd ui && npm ci && npm run build)                                # web UI, embedded at compile time
cargo test --workspace
cargo build --release -p hearth                                   # native
cargo zigbuild --release --target x86_64-unknown-linux-musl -p hearth   # static, as in CI (needs zig)
```

## Licence

Dual-licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
