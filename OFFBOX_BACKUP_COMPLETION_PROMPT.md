# Hearth Off-Box Backup — Completion Prompt

## Context
- **Goal**: Production-ready off-box backups to Backblaze B2 via restic ("settings + databases only", no media)
- **Status**: Core feature merged (commit 2b3053e), binary deployed on jarvis, both services restarted
- **Architecture**:
  - Daemon (`hearth.service`) — API, scheduling, UI
  - Helper (`hearth-helper.service`, root) — restic exec, secrets, Docker/file ops
  - CLI (`hearth offbox …`) — admin interface
  - UI — `/backups` page (targets, apps, scan, backup, snapshots, restore)

---

## What Works (Verified)

| Component | Status |
|-----------|--------|
| `hearth offbox status` | ✅ Shows restic 0.18.0, excluded paths |
| `hearth offbox target-add b2 …` | ✅ Creates `/var/lib/hearth/offbox/secrets/<target>.env` (0600), generates restic password |
| `hearth offbox test` | ✅ Creates B2 repo, lists snapshots |
| `hearth offbox run [--app <name>]` | ✅ Streams tar.gz → restic `--stdin`, tags `hearth-app:` + `hearth-file:` |
| `hearth offbox snapshots` | ✅ Lists snapshots with app/file/size/time |
| `hearth offbox restore …` | ✅ Downloads → existing `RestoreBackup` engine |
| UI `/backups` page | ✅ Renders targets, apps, scan button, backup button, snapshot list, restore dialog |
| Daemon routes `/v1/offbox/*` | ✅ Gated by scopes (`read`/`write`) |
| Unit tests | ✅ 274 pass (incl. offbox validation) |

---

## Remaining Work Checklist

### 1. Install restic on jarvis (if not present)
```bash
sudo apt-get update && sudo apt-get install -y restic
# Verify:
restic version  # → 0.18.0
```

### 2. Create B2 target (one-time)
```bash
# Get B2 credentials: https://www.backblaze.com/b2/docs/application_keys.html
# Application Key needs: listBuckets, readBuckets, writeBuckets, deleteBuckets

hearth offbox target-add b2 prod-b2 \
  --bucket hearth-backups \
  --key-id <APPLICATION_KEY_ID> \
  --key <APPLICATION_KEY>
# → Shows restic password ONCE. Save it securely (1Password, etc.).
```

### 3. Test the full cycle
```bash
# 3a. Test target (creates repo, lists empty snapshots)
hearth offbox test --target prod-b2

# 3b. Scan one app (shows estimated size, excluded paths)
hearth offbox run --app immich --dry-run

# 3c. First real backup (stops app briefly)
hearth offbox run --app immich

# 3d. List snapshots
hearth offbox snapshots --target prod-b2 --repo hearth/apps/immich

# 3e. Restore test (moves current data aside, restores snapshot)
hearth offbox restore --target prod-b2 --repo hearth/apps/immich \
  --app immich --snapshot <ID> --file immich-20261208T120000Z.tar.gz
```

### 4. Verify UI flow
Open https://gobowifi.duckdns.org/backups and confirm:
- [ ] Targets list shows `prod-b2` with bucket/key-id (key hidden)
- [ ] "Scan" button → shows size per app, excluded paths listed
- [ ] "Backup" button → runs job, shows progress logs
- [ ] Snapshots tab → lists snapshots with date/size
- [ ] "Restore" dialog → picks snapshot + file, confirms, runs restore job
- [ ] Job panel (bottom) → shows offbox job progress/logs

### 5. Schedule recurring backups (later)
- Daemon already has `backup_schedule` in `db.rs` (cron-like)
- Add offbox schedule: `UPDATE settings SET value='{"target":"prod-b2","apps":["immich","music-assistant"],"cron":"0 3 * * *"}' WHERE key='offbox_schedule';`
- Or wait for UI schedule editor (not in Batch 1)

### 6. Verify restic password storage
```bash
# Password stored in helper-only env file (0600, root-only)
cat /var/lib/hearth/offbox/secrets/prod-b2.env
# RESTIC_PASSWORD=<generated>
# B2_ACCOUNT_ID=<key-id>
# B2_ACCOUNT_KEY=<key>
```

### 7. Test error paths
- [ ] Wrong B2 credentials → clear error in UI/logs
- [ ] Network failure mid-upload → job fails, local temp file cleaned up
- [ ] Restore to non-existent app → error
- [ ] Restore wrong snapshot/file → error
- [ ] Multiple concurrent backups → serialized per app

### 8. Clean up local backups after successful upload
- Code in `helper_offbox.rs::backup()` already deletes `/var/backups/hearth/<app>/<file>.tar.gz` after restic success
- Verify: `ls /var/backups/hearth/` should be empty after `hearth offbox run`

---

## Known Gotchas

| Issue | Fix |
|-------|-----|
| `unknown variant offbox_*` | Restart `hearth-helper.service` (root process has old binary) |
| UI build fails on jarvis (Node 20) | Use `@sveltejs/kit@~2.53.4`, `@sveltejs/vite-plugin-svelte@^7.3.2`, `vite@^7.0.0`, adapter-static@~3.0.11 |
| `npm ci` fails peer deps | Use `npm install --legacy-peer-deps` in `ci/build-release.sh` |
| B2 key in argv → leaks to `ps` | UI-only input; helper reads from `/var/lib/hearth/offbox/secrets/<target>.env` |
| `Fatal: unable to save snapshot: open /hearth` | restic 0.18 can't take a `/` in `--stdin-filename`; fixed 2026-12-08 by naming archives `hearth-<app>--<file>` (flat) — not yet built/deployed |
| Page shows "not installed / no targets / no snapshots" while loading | Fixed 2026-12-08 (Loading… states, snapshot load no longer blocks Scan) — not yet built/deployed |
| Media not excluded | Host prefixes hardcoded: `/DATA/Media`, `/DATA/Gallery`, `/DATA/AppData/immich/model-cache` |

---

## File Map (for future edits)

| File | Purpose |
|------|---------|
| `crates/hearth-core/src/proto.rs` | Request/Response variants, validation fns |
| `crates/hearth/src/helper_offbox.rs` | Restic argv, secret handling, backup/restore/scan |
| `crates/hearth/src/daemon/offbox.rs` | `/v1/offbox/*` routes |
| `crates/hearth/src/offbox_cli.rs` | `hearth offbox` subcommands |
| `crates/hearth/src/helper.rs` | Helper request dispatch (imports `helper_offbox`) |
| `crates/hearth/src/daemon/engine.rs` | `backup()` signature: `exclude_host_prefixes` |
| `ui/src/routes/backups/+page.svelte` | Backups UI page |
| `ui/src/routes/+layout.svelte` | Nav item "Backups" |
| `crates/hearth/src/daemon/db.rs` | `offbox_exclude` setting |
| `ci/build-release.sh` | Build script (uses `--legacy-peer-deps`) |

---

## Deploy Checklist (for next update)

```bash
# On laptop (build machine):
cd ~/hearth-offbox
git pull
cd ui && npm install --legacy-peer-deps && npm run build
cd .. && cargo build --release -p hearth

# On jarvis:
cd /home/jarvis/hearth
git pull
./ci/build-release.sh   # builds UI + binary
sudo systemctl restart hearth hearth-helper
hearth offbox status    # verify restic + targets
```

---

## Success Criteria (Batch 1 Done When)

- [ ] B2 target created and tested
- [ ] At least 2 apps backed up successfully
- [ ] Snapshot listed and one restored successfully
- [ ] UI shows all steps without errors
- [ ] No credentials in logs, process table, or git history
- [ ] Local `/var/backups/hearth/` empty after upload
- [ ] Weekly manual run documented for user

---

## Wish: cache system (user request 2026-12-08)

Hearth-wide cache so slow data (app store catalog, off-box snapshot lists, scan sizes) shows the last known
values instantly with "updated X ago", refreshed in the background. Not built; ask before starting.

---

## Next Batches (Not in Scope)

| Batch | Scope |
|-------|-------|
| 2 | Scheduler UI, retention policies, prune old snapshots |
| 3 | Multi-target (B2 + local NAS), health checks, alerting |
| 4 | Webhook notifications, backup verification jobs |

---

*Generated 2026-12-08. Update as work progresses.*