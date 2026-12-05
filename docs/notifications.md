# Notifications

Hearth can message you on Telegram: the channel (token, chat, test message), the events below, quiet hours and
a weekly digest. The generic webhook comes in a later batch.

## Set it up

1. In Telegram open `@BotFather`, send `/newbot`, and copy the token.
2. Open your new bot and press **Start** (or send `/start`).
3. In Hearth: **Settings → Notifications**: paste the token, press **Find my chat**, then **Send a test**.

Or from the CLI (the token is read from stdin or a file, never an argument):

```sh
hearth notify set-telegram --token-stdin      # paste the token, Ctrl-D
hearth notify find-chat --save                # after sending the bot /start
hearth notify test
hearth notify status [--json]
```

All commands accept `--json`; `--dry-run` shows what would happen without contacting Telegram.

## Events (Settings → Notifications → What to tell me)

`hearth notify events list|enable ID|disable ID|sample ID…` does the same from the CLI. All are on by default.

| Event | When |
|---|---|
| `updates_available` | One digest of app and system updates, when the list changes (at most once a day) |
| `update_applied` | An app update finished |
| `update_failed` | An app or system update failed, was rolled back, or the rollback failed too |
| `app_unhealthy` | An app reports unhealthy, keeps restarting, or should run but doesn't (two checks in a row) |
| `disk_full` | A disk is 90% full or more |
| `backup_failed` | A backup job failed |
| `reboot_pending` | System updates need a reboot (reminder after a week) |
| `clock_unsynced` | The clock hasn't been set by network time for 5 minutes (see [the Doctor](doctor.md)) |
| `cleanup_done` | A Docker cleanup removed old images (the message says how much it freed) |
| `cert_expiring` | An HTTPS certificate has under 14 days left (renewal is automatic, so this means it isn't working) |

Not there yet: "Hearth or the store has an update" (Hearth has nothing that checks for its own updates yet).

**No spam**
- A problem is told once; the list of problems already told is kept on disk, so a daemon restart doesn't
  repeat them. When it goes away, one recovery message ("Jellyfin is healthy again") is sent.
  Disks must fall under 85% to count as recovered.
- Queued messages go out together every 15 seconds: a burst becomes one combined message and identical
  messages are merged.
- At most 20 messages an hour; the rest are dropped (and logged).
- Apps with a change running (an update, a restart) are not checked meanwhile.
- A message links to the right Hearth page when your own domain is set up.
- Error texts from jobs are cut to one line of at most 160 characters.

## Quiet hours (Settings → Notifications → Quiet hours)

Off by default. Pick a start and an end time in the **server's** time zone (shown next to the fields); a window
may cross midnight (22:00 to 07:00). The check compares the server's wall clock, so a daylight-saving change
only makes that night an hour shorter or longer.

- **Urgent** events always go through: `update_failed`, `app_unhealthy`, `backup_failed`, `disk_full`.
  "Also make urgent messages silent" sends them with Telegram's `disable_notification` (no sound), default off.
- Everything else (updates waiting, update applied, reboot needed, certificate, **and every recovery message**)
  is held and sent together as one **"While you were away"** message when quiet hours end. Urgent messages
  that arrive just after are sent on their own, not mixed into it.
- Held messages are kept in `notify/held.json`, so a daemon restart doesn't lose them (at most 200, oldest
  dropped first). The 20-an-hour cap still applies.
- A problem that appeared and went away **while a message about it was still held** is not announced twice:
  the held message is cancelled, and when the event has a recovery message the morning message has one line,
  "Certificate for X had a problem and recovered". When it has none (a cleared reboot or updates list), nothing is said.
  Urgent problems are never held, so they keep their usual two messages (problem, recovery; the recovery waits for the morning).

```sh
hearth notify quiet-hours                                  # show
hearth notify quiet-hours --on --from 22:00 --to 07:00 [--silent-urgent | --loud-urgent]
hearth notify quiet-hours --off
```

## Weekly digest (off by default)

One message a week: updates waiting (apps and system), used and free space per disk, the last backup result
of each app, whether a reboot is pending, and the failures of the past 7 days. It is built only from data Hearth
already has (the job log, the app list, host stats, system state). Default: Sunday 09:00 server time, at most
one per scheduled moment, never for a moment before you switched it on, and skipped if the daemon was down
for more than a day past it. It is its own message (never merged), and held for quiet hours like any
non-urgent message. **Send one now** ignores quiet hours.

```sh
hearth notify digest                                       # show, with the next time
hearth notify digest --on --day sun --time 09:00
hearth notify digest --now                                 # send one now
```

## What is stored, and what is not

- The token lives in `<state dir>/notify/telegram.json` (mode 0600), like the DuckDNS token. It is not in
  the database, not in API answers, logs, error texts or messages.
- Telegram error texts are scrubbed of the token and request URL before they are stored or shown.
- Messages are Telegram HTML (bold title with a status emoji), at most 4096 characters, and any IPv4
  address in them is replaced with "(address hidden)".
- "Find my chat" only offers private chats.

## When Telegram is down

Settings shows the last error as soon as an attempt fails, and when a message last went out. Test messages
try once; messages sent by events try 3 times, 5 s then 30 s apart, and honour Telegram's "retry after". A broken
channel only returns an error to its caller; it never blocks updates or the daemon.

## API (admin)

`GET /v1/notify`, `PUT /v1/notify/telegram` (`token`, `chat_id`), `DELETE /v1/notify/telegram`,
`POST /v1/notify/telegram/find-chat`, `POST /v1/notify/test`, `GET /v1/notify/events`,
`PUT /v1/notify/events/{id}` (`enabled`), `POST /v1/notify/events/sample` (`ids`: queues samples through the
real batching, ignoring the on/off switches), `GET /v1/notify/schedule` (quiet hours and digest state, the server's clock and
whether quiet hours are active now), `PUT /v1/notify/quiet-hours` (`enabled`, `from`, `to`, `silent_urgent`),
`PUT /v1/notify/digest` (`enabled`, `day`, `time`), `POST /v1/notify/digest/send`.

## Tests

Settings are in `notify/schedule.json`. The end-to-end tests use a fake Telegram server (`ci/fake-telegram.py`, selected with the test-only
`HEARTH_TELEGRAM_API` variable; `HEARTH_NOTIFY_FLUSH_SECS` shortens the 15 s batching window); the real
Telegram is never contacted.

Test-only variables (never set in production): `HEARTH_NOTIFY_FAKE_NOW` (unix seconds; fixes the clock quiet hours and the
digest use), `HEARTH_NOTIFY_MONITOR_SECS` (monitor interval, default 60) and `HEARTH_NOTIFY_FAKE_FILE` (a JSON file
that, with `"on": true`, replaces what the monitor sees: `apps` {id: reason}, `disks` {mount: percent},
`reboot`, `certs` {name: days left}, `update_apps` [titles], `update_system` count; it is re-read every round).
`ci/e2e.sh` sets them, and `13-notify-quiet.spec.ts` uses them to trigger every monitor event end to end.
The retry logic (backoff, Telegram's `retry_after`, no retry for a refused chat) has Rust tests against a small fake server.
