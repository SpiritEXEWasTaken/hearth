# Notifications

Hearth can message you on Telegram: the channel (token, chat, test message) and the events below.
Quiet hours, the weekly digest and the generic webhook come in later batches.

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
real batching, ignoring the on/off switches).

## Tests

The end-to-end tests use a fake Telegram server (`ci/fake-telegram.py`, selected with the test-only
`HEARTH_TELEGRAM_API` variable; `HEARTH_NOTIFY_FLUSH_SECS` shortens the 15 s batching window); the real
Telegram is never contacted.
