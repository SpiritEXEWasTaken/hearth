# Native store entries

A store entry with `kind: native` installs a **program into a person's home folder** (for example the
`claude` command) instead of starting Docker containers. Hearth records it as a native app, so it has a
page, a version, an Update button and an Uninstall button. This page is the format and the rules;
the store repo's `CONTRIBUTING.md` links here.

> Status: the format, the store checks (`hearth-store lint`) and the catalog support are in. Installing
> from the store page, the helper request that runs the steps as the chosen user, and the Update and
> Uninstall buttons come in the next batches (see "Not built yet").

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

## Rules for the install (next batches)

- Steps run as the Linux user chosen on the install form, never as root, never as a system user.
- The plan lists the user, every address and every program before anything runs; nothing contacts a host
  outside `native.hosts`.
- Uninstall removes only the `remove` paths. The user's own files and settings (`~/.claude`) stay.
- The trust model: the signed catalog is what makes an entry's steps trusted. A step list is data, so a
  bad entry can only do what the step types allow, as an unprivileged user.

## Not built yet

1. Daemon: the install plan for native entries (user picker, host checks for `needs`, no port or image checks)
   and the install job; a root-helper request that runs the steps as the chosen user (hardened, output to the job log).
2. Update and Uninstall buttons, and version display from `native.version`.
3. Store page: the "installs a program on this server" notice on the entry page and install form.
4. The optional user service (`native.service`).
5. CI: request every `check_url` (`hearth-store check-urls`).
6. The Claude Code entry in the store repo, then the other agents one by one.
