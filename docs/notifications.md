# Notifications

Hearth can message you on Telegram. This is batch 1: the channel itself (token, chat, test message).
Events, quiet hours, the weekly digest and the generic webhook come in later batches.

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

## What is stored, and what is not

- The token lives in `<state dir>/notify/telegram.json` (mode 0600), like the DuckDNS token. It is not in
  the database, not in API answers, logs, error texts or messages.
- Telegram error texts are scrubbed of the token and request URL before they are stored or shown.
- Messages are Telegram HTML (bold title with a status emoji), at most 4096 characters, and any IPv4
  address in them is replaced with "(address hidden)".
- "Find my chat" only offers private chats.

## When Telegram is down

Settings shows the last error and when a message last went out. Test messages try once; messages sent by
events (later batches) try 3 times, 5 s then 30 s apart, and honour Telegram's "retry after". A broken
channel only returns an error to its caller; it never blocks updates or the daemon.

## API (admin)

`GET /v1/notify`, `PUT /v1/notify/telegram` (`token`, `chat_id`), `DELETE /v1/notify/telegram`,
`POST /v1/notify/telegram/find-chat`, `POST /v1/notify/test`.

## Tests

The end-to-end tests use a fake Telegram server (`ci/fake-telegram.py`, selected with the test-only
`HEARTH_TELEGRAM_API` variable); the real Telegram is never contacted.
