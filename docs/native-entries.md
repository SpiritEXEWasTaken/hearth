# Native store entries

A store entry with `kind: native` installs a **program into a person's home folder** (for example the
`claude` command) instead of starting Docker containers. Hearth records it as a native app, so it has a
page, a version, an Update button and an Uninstall button. This page is the format and the rules;
the store repo's `CONTRIBUTING.md` links here.

> Status: installing, updating and uninstalling work on the server: the install plan, the helper
> request that runs the steps as the chosen user, the program app with its version, the Update
> button and uninstall (the entry's `remove` paths). The store page shows the plan and the user
> picker. What's left is listed at the end.
>
> The helper unit needs two things for this: `CAP_SETUID` and `CAP_SETGID` in its
> `CapabilityBoundingSet` (so `runuser` can change to the user) and no `ProtectHome=read-only` (so
> the steps can write the user's `~/.local`). Both are in `packaging/systemd/hearth-helper.service`.

## What an entry says

```yaml
kind: native
notice: "Installs the claude program for one Linux user. It can run commands and edit files as that user."
requirements: {ram_mb: 2048, data_mb: 500, architectures: [amd64, arm64]}
native:
  hosts: [downloads.claude.ai, claude.ai]        # the only hosts the steps may contact
  check_url: https://downloads.claude.ai/claude-code-releases/latest   # CI requests this
  integrity:
    method: both                                 # checksum | signature | both
    text: SHA-256 of the program from a manifest signed with Anthropic's release key
  needs: [curl, gpg, bash]                       # commands the host must have
  install: [ ...steps... ]
  update:  [ ...steps... ]
  version: ["{home}/.local/bin/claude", --version]
  remove:  [.local/bin/claude, .local/share/claude]
  service:                                       # optional, off unless ticked
    title: Remote Control server
    description: Lets you start chats from claude.ai/code on your phone
    exec: ["{home}/.local/bin/claude", remote-control]
```

No `compose.yaml`, ports, env, options, data folders, add-ons or setup: those are for Docker entries.
A `notice` is required: say what the program can do on the server.

## Steps (typed, never free shell text)

| Step | What it does |
|---|---|
| `fetch_text: {url, var, pattern}` | Downloads a short text, checks it against an anchored pattern, keeps it as `{var}` |
| `fetch: {url, name}` | Downloads a file into `{scratch}/<name>` |
| `gpg_verify: {key, fingerprint, file, sig}` | Checks a detached signature; the key must have exactly this fingerprint |
| `sha256_json: {manifest, path, file}` | Compares a file's SHA-256 with a value in a downloaded JSON file |
| `run: {argv}` | Starts a program (an argument list, no shell) as the user, inside `{scratch}` |

Variables: `{home}`, `{user}`, `{scratch}` (a temporary folder, deleted afterwards), `{os}` (`linux`),
`{arch}` (`x64` or `arm64`), and the names from earlier `fetch_text` steps. A variable can only be used
after it exists, and `update` steps start fresh (they can't use install-only variables).

## What `hearth-store lint` enforces

- Every address is `https://` on a host listed in `native.hosts` (no ports, no `user@`, no `{variable}` as host).
- `check_url` is a plain address on those hosts, so CI can request it.
- `run` starts a path under `{home}` or `{scratch}`, or one of: `bash sh tar unzip uv pipx python3 npm`.
- `gpg_verify` and `sha256_json` only read files an earlier `fetch` downloaded; fingerprints are 40 upper-case hex digits.
- `integrity.method: signature` or `both` needs a `gpg_verify` step in `install`.
- `remove` paths are relative, at least two parts deep, and inside `.local/` (so `.claude`, `.config` and
  other personal files can never be listed).
- `service.exec` and `version` start with `{home}/`.

## How an install runs

1. **The plan** lists the Linux user (a picker of real users, uid 1000 and up with a home folder),
   every command the entry needs (`needs`), the CPU check, the RAM it asks for, the hosts it may
   contact, how the download is checked, and each step in plain words. Docker checks (ports,
   images, GPU, folders, HTTPS) don't apply.
2. **The steps** run in a root-helper request (`NativeInstall`) as that user through `runuser`,
   in a scratch folder under `/var/lib/hearth-scratch/` that is chowned to the user and deleted
   afterwards, in every case including a failure. Progress and the last lines of each step's
   output go to the job log. The folder is not below `/var/lib/hearth`, because that folder is
   `0750 hearth:hearth` and the user could not enter it; the helper refuses to start a step when
   the chosen user cannot enter the scratch folder, and says which folder blocks it.
3. **The helper checks again**: every address is `https://` on a listed host (also after
   redirects, checked from curl's effective URL), every file name is plain, every fingerprint is
   40 upper-case hex digits, a checksum is compared with `sha2` in the helper itself, and a `run`
   program is either one of the known names or a path inside the user's home or the scratch
   folder. No shell is involved in a step: `run` is an argument list.
4. **The record** is a native app with a generated icon, the store link, the `version` command and
   the `remove` paths. With `native.service` ticked, the same app also gets its hardened user
   service (unit `hearth-native-<app>.service`). Without it, it is a program with a page, a
   version and an Update button, and no unit — so there is nothing to start or stop.
5. **Update** runs the entry's `update` steps through the same request; **Uninstall** removes the
   `remove` paths from the user's home first, then the app folder. Settings and personal files
   (`~/.claude`, `~/.config`) are never in `remove`.

CLI: `hearth store install <app> --user NAME [--service|--no-service]`, `hearth app update <app>`
(a program app uses the entry's update steps), `hearth uninstall <app>`.

## What's left

1. CI: request every `check_url` (`hearth-store check-urls`) — the store workflow calls it, guarded,
   but the tool subcommand isn't written yet.
2. `sha256_json` on a file outside the scratch folder is supported by the helper, but the lint rules
   and this page still describe scratch-only files; align them when a real entry needs it.
3. `claude remote-control` may need a terminal: jarvis wraps it in `tmux`. Check whether the
   generated unit needs the same before offering that service as a default.
4. The other agent entries (Codex, `agy`, Copilot CLI, OpenCode, Goose, Grok Build), one at a time.
