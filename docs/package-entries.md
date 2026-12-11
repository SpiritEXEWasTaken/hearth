# Package store entries

A store entry with `kind: package` installs a **program from the system package manager** (`apt`)
for the whole server. It is for apps that only come as a distro package or from the vendor's own
apt repository, such as Anthropic's Claude Desktop. Hearth records it as a package app, so it has a
page, a version, an Update button and Uninstall. This page is the format and the rules; the store
repo's `CONTRIBUTING.md` links here.

> Status: the format, the lint rules, the install plan and the helper steps are written. The steps
> run as root in Hearth's own helper, one typed step at a time. Installs write `/usr` and `/etc`
> through a transient systemd unit, because the helper's own sandbox keeps those folders read-only.

## What an entry says

```yaml
kind: package
notice: "Installs the package with apt as root, for the whole server."
requirements: {ram_mb: 4096, data_mb: 1500, architectures: [amd64, arm64]}
package:
  name: claude-desktop                        # the package apt installs, updates and removes
  hosts: [downloads.claude.ai]                # the only hosts a step may contact
  check_url: https://downloads.claude.ai/claude-desktop/key.asc   # CI requests this
  distros:                                    # /etc/os-release ID, and the oldest release that works
    - {id: ubuntu, min_version: "22.04"}
    - {id: debian, min_version: "12"}
  integrity:
    method: signature
    text: apt checks the package against Anthropic's key, whose fingerprint Hearth pins
  install:
    - apt_key: {url: "https://downloads.claude.ai/claude-desktop/key.asc", keyring: claude-desktop-archive-keyring.asc, fingerprint: 31DD…}
    - apt_repo: {file: claude-desktop.list, url: "https://downloads.claude.ai/claude-desktop/apt/stable", suite: stable, components: [main], keyring: claude-desktop-archive-keyring.asc, architectures: [amd64, arm64]}
    - apt_update: {repo: claude-desktop.list}
    - apt_install: {package: claude-desktop}
  update:
    - apt_update: {repo: claude-desktop.list}
    - apt_install: {package: claude-desktop}
  remove:
    - apt_remove: {package: claude-desktop}
    - apt_forget: {file: claude-desktop.list, keyring: claude-desktop-archive-keyring.asc}
  version: [dpkg-query, -W, "-f=${Version}", claude-desktop]
```

No `compose.yaml`, variants, ports, env, options, data folders, add-ons, setup or web page: a
package entry runs no container and has no web page of its own. A `notice` is required, because the
install is a root change for every user on the server.

## Steps (typed, never free shell text)

| Step | What it does |
|---|---|
| `apt_key: {url, keyring, fingerprint}` | Downloads the repository's key, refuses it unless its fingerprint is exactly 40 upper-case hex digits as given, and writes it to `/usr/share/keyrings/<keyring>` |
| `apt_repo: {file, url, suite, components, keyring, architectures}` | Writes `/etc/apt/sources.list.d/<file>` with one `deb` line, signed by that key |
| `apt_update: {repo}` | `apt-get update` for that one repository file, so no other apt source is refreshed |
| `apt_install: {package}` | `apt-get install` of the package, with what it needs and recommends |
| `apt_remove: {package}` | `apt-get remove` of the package; its settings stay |
| `apt_forget: {file, keyring}` | Removes the repository file and its key, so the server goes back to how it was |

`version` is a command that prints the installed version. It may only start with `dpkg-query`,
`dpkg` or a path under `/usr/bin`, and it must name the package:

```yaml
version: [dpkg-query, -W, "-f=${Version}", claude-desktop]
```

## What `hearth-store lint` enforces

- Every address is `https://` on a host listed in `package.hosts` (no ports, no `user@`).
- `package.name` is a plain package name, and every `apt_install`/`apt_remove` step names it.
  `install` has exactly one `apt_install`, `remove` exactly one `apt_remove`.
- File names are plain, with the ending of their folder: `.list` for a repository file, `.asc` or
  `.gpg` for a key. No folders, no `..`, no leading dot.
- `apt_repo` comes after the `apt_key` that writes its keyring; `apt_update` names a repository an
  earlier `apt_repo` wrote. A repository with no refresh is an error, because apt would not find the
  package.
- `apt_key` fingerprints are 40 upper-case hex digits. Architectures are `amd64` or `arm64`, and
  are listed in `requirements.architectures`.
- `package.distros` names Debian-based systems Hearth knows, with the oldest release as digits and
  dots. An empty list means any Debian-based system.
- `update` only refreshes and installs: it cannot write a repository or key (an update step starts
  fresh and cannot use install-only values). `remove` only removes and forgets.
- `version` starts with `dpkg-query`, `dpkg` or a path under `/usr/bin`, names the package, and has
  no `{variables}` and no `..`.

## How an install runs

1. **The plan** lists the CPU check, the `/etc/os-release` check against `package.distros`, the RAM
   it asks for, the hosts it may contact, how the package is checked, and each step in plain words.
   Docker checks (ports, images, GPU, folders, HTTPS) do not apply. The install needs the
   `system:write` scope, because it changes `/usr` and `/etc` as root.
2. **The person confirms the plan** on the store page. There is no user picker: a package is
   installed for the whole server.
3. **The steps** run in a root-helper request (`PackageEntryRun`). The helper checks every address,
   file name, fingerprint, suite, component and package name again before it runs anything, writes
   in a scratch folder under `/var/lib/hearth-scratch/`, and deletes it afterwards, in every case.
   apt and the file copies run as transient systemd units, because the helper's sandbox keeps
   `/usr` and `/etc` read-only.
4. **The record** is a package app (`kind: package`) with the store link, the package name and the
   `version` command. It has no unit, so there is nothing to start or stop.
5. **Update** runs the entry's `update` steps through the same request; **Uninstall** runs the
   entry's `remove` steps (apt remove, then forget the repository), then removes the app folder.

CLI: `hearth store install <app>`, `hearth app update <app>`, `hearth uninstall <app>`.

## What's left

1. A `.deb` address instead of a repository: apt cannot check a lone `.deb` against a repository
   key that the store pins, so the entry would have to pin a SHA-256, and that step is not written
   yet.
2. Fedora, Arch and other non-Debian systems: the entry format is apt only. `package.distros` says
   so, and the plan refuses the install.
3. A desktop app has no web page. Until streamed apps (Selkies or KasmVNC) exist in Hearth, a
   package entry like Claude Desktop is used on the server's own screen or over its RDP session.
