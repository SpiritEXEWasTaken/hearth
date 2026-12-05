# The Doctor

**System → Doctor** (or `hearth doctor`) runs the common checks and offers one safe fix: a Docker cleanup.

## Checks (they only read)

| Check | Problem when |
|---|---|
| Disk, one per file system | 85–89% used is "worth a look", 90% or more is a problem (the same lines as the "disk nearly full" notification). When Docker could give space back, the hint says how much. |
| Reboot | System updates need a reboot (Hearth never reboots by itself). |
| Recent failures | An update, backup or other job failed or was rolled back in the last 7 days **and has not been fixed since**: a later successful job of the same app counts as the fix (a backup only heals by a later backup, so a good update never hides a failed backup). The weekly digest uses the same rule. A failed backup, or a rollback that failed too, is a problem; the rest is "worth a look". |
| Clock | Network time (NTP) is switched off (problem) or on but not synchronised (worth a look), read from `org.freedesktop.timedate1`. A wrong clock breaks HTTPS certificates and backup dates. "Unknown" when the clock service doesn't answer. |

Fixed a failure another way (by hand, say)? **Mark as fixed** next to it (or `hearth doctor fixed ID…` / `--all`) hides it,
here and in the weekly digest. It is remembered per failed job (`<state dir>/doctor/fixed.json`), so a new failure
shows up again. `POST /v1/doctor/fixed` with `{"ids": […]}` or `{"all": true}` (admin).

`GET /v1/doctor` returns the same (read scope). The Telegram event `clock_unsynced` tells you once when the clock has
been off for 5 minutes in a row, and once when it is right again.

## Docker cleanup

Removes: old rollback images (beyond the `image_retention` setting, default 1 per app), untagged images no container uses,
and, only if you tick "also remove tagged images that no app uses", those too. **Images any container uses are never
removed.** You always see the list and the space it would free first (images with several tags count once); nothing
is removed until you confirm. It does not touch build cache (that needs more rights than Hearth gives its daemon),
volumes or backups. A cleanup waits while any other change (install, update, backup…) is running.

```sh
hearth doctor                          # the checks
hearth doctor cleanup --dry-run        # what would go, and how much it frees
hearth doctor cleanup [--unused]       # shows the list, asks, then removes (--yes to skip the question)
```

`POST /v1/doctor/cleanup` with `{"dry_run": true}` (read scope) previews; without it (needs `apps:write`) it starts a job
(kind `cleanup`, so it is in the job log). `hearth images prune` still works and does the same removal without sizes.

## Weekly cleanup (off by default)

Settings: day (default Sunday), time (default 03:30, server time), and "also unused images" (default off). Runs once
per scheduled moment, never for a moment before you switched it on, and is skipped if the daemon was down more than a day
past it. The result (how many images, how much freed) is kept and shown, added to the weekly digest, and sent as the
`cleanup_done` event when something was removed.

```sh
hearth doctor schedule                                  # show, with the next time
hearth doctor schedule --on --day sun --time 03:30 [--unused | --keep-unused]
hearth doctor schedule --off
```

API: `GET /v1/doctor/schedule` (read), `PUT /v1/doctor/schedule` (`enabled`, `day`, `time`, `unused`; admin). Stored in
`<state dir>/doctor/schedule.json`.
