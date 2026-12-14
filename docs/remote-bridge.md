# Remote bridge for notifications and Telegram messaging

`dingo-core` includes a fail-closed notification bridge (`crates/dingo-core/src/notify.rs`).
It reports run and workflow results to macOS, Telegram, Slack, and Discord, and receives
Telegram messages for pairing and operator commands.

Every remote channel is opt-in. An enabled channel with missing credentials produces a
per-channel failure. It never falls back to another channel and never sends unauthenticated
traffic.

## Configuration

`NotifyConfig` loads `.dingo/notify.toml` from the project. If that file does not exist, it
falls back to `~/.dingo/notify.toml`. The project file takes precedence without merging.

```toml
# Desktop notifications are local and enabled by default.
macos_enabled = true

[telegram]
enabled = false
token_env = "DINGO_TELEGRAM_BOT_TOKEN"
# chat_id = 123456789          # numeric chat that receives notifications
allowed_user_ids = []          # inbound allowlist; empty denies everyone

[slack]
enabled = false
webhook_env = "DINGO_SLACK_WEBHOOK_URL"

[discord]
enabled = false
webhook_env = "DINGO_DISCORD_WEBHOOK_URL"
```

TOML files store only environment variable names. Tokens and webhook URLs stay in the
environment, and the bridge never copies them into reports or error strings.

## Events

`NotificationEvent` has three variants:

- `RunCompleted { run_id, role, status, summary }`
- `WorkflowCompleted { workflow_id, status, summary }`
- `ApprovalRequested { request_id, title, detail }`

`send_notification(&config, &event)` returns a `NotificationReport` with one `Delivery` per
channel (`MacOs`, `Telegram`, `Slack`, `Discord`). Each delivery is `Sent`, `Skipped`, or
`Failed`. `report.is_ok()` is true when no channel failed.

Payload builders are pure and testable without network access:
`telegram_payload`, `slack_payload`, and `discord_payload`. Telegram and Slack receive plain
text. Discord payloads disable mention parsing so event text cannot ping a role.

macOS notifications run `osascript` with `-e <script> -- <title> <body>`. The command passes
user text as argv data, so quotes, backticks, and shell syntax stay literal.

## Telegram setup

1. Open [@BotFather](https://t.me/BotFather), run `/newbot`, and copy the bot token.
2. Export the token where the daemon starts:

   ```sh
   export DINGO_TELEGRAM_BOT_TOKEN="123456:AA..."
   ```

3. Disable group privacy if the bot must read group messages (run `/setprivacy` and select Disable).
4. Find your numeric user ID and chat ID. Send the bot a message, then call
   `getUpdates`:

   ```sh
   curl -s "https://api.telegram.org/bot$DINGO_TELEGRAM_BOT_TOKEN/getUpdates"
   ```

   Read `result[].message.from.id` and `result[].message.chat.id`.
5. Put the chat ID in `telegram.chat_id` and your user ID in `telegram.allowed_user_ids`.
6. Set `telegram.enabled = true`.

### Long polling

The receiver calls `parse_telegram_updates` (or `parse_telegram_updates_str`) on each
`getUpdates` response. It rejects `{"ok": false}` envelopes with the API description, skips
updates that carry no `message` (edits and channel posts), and exposes `from_user_id()` and
`text()` per update. Track the highest `update_id` and pass it as `offset` on the next poll.

Before acting on a message, check the allowlist:

```rust
if telegram.is_user_allowed(update.from_user_id().unwrap_or_default()) {
    // handle the message
}
```

`is_telegram_user_allowed` returns `false` for an empty allowlist. There is no
"open to everyone" mode.

### Pairing an unknown user

An unknown user messages the bot and receives an 8-character code. The operator approves the
code out of band and adds the user ID to the allowlist.

```rust
let mut pairings = PairingStore::new();

// Unknown user requests access.
let code = pairings.issue_code(user_id)?;      // e.g. "K7M2QX9A"

// Operator reviews and approves within one hour.
let approved_user_id = pairings.approve_code(&code)?;
```

Rules:

- Codes use Crockford base32 (`0-9`, `A-Z` without `I`, `L`, `O`, `U`).
- The store normalizes input by ignoring case and separators, mapping `I` and `L` to `1`,
  and mapping `O` to `0`. It rejects any code that is not 8 valid characters so callers
  cannot probe short guesses.
- Codes expire after one hour (`PAIRING_CODE_TTL_MS`). The store rejects and consumes both
  expired and unknown codes.
- The store binds each code to the requesting user at issue time. Re-issuing rotates that
  user's code.
- At most 256 requests may be pending, and the store purges expired entries on each issue.
- Approval returns the user ID. The caller appends it to `telegram.allowed_user_ids` and
  persists the config.

## Slack setup

1. Create a Slack app with an **Incoming Webhook** for the target channel.
2. Copy the webhook URL and export it:

   ```sh
   export DINGO_SLACK_WEBHOOK_URL="https://hooks.slack.com/services/T000/B000/XXXX"
   ```

3. Set `slack.enabled = true` in `notify.toml`.

Webhook URLs must start with `https://`. Dingo rejects other schemes before sending any request.

## Discord setup

1. Open the channel settings, go to **Integrations**, open **Webhooks**, and select **New Webhook**.
2. Copy the webhook URL and export it:

   ```sh
   export DINGO_DISCORD_WEBHOOK_URL="https://discord.com/api/webhooks/123/abc"
   ```

3. Set `discord.enabled = true` in `notify.toml`.

Discord caps message content at 2000 characters. Dingo truncates payloads to 1900 characters
with an ellipsis and disables mention parsing.

## macOS notifications

Dingo enables macOS notifications by default with `macos_enabled = true`. Delivery requires macOS and a desktop session
that permits notifications for the `osascript` or Script Editor host. On other platforms the
channel reports `Skipped`. The first notification may prompt for permission in
**System Settings** under **Notifications**.

## Failure behavior

| Situation | Result |
| --- | --- |
| Channel disabled | `Skipped("disabled")` |
| Empty Telegram allowlist | Denies every user and handles no messages |
| Missing token, webhook, or chat ID | `Failed` with the variable name and no network call |
| Non-HTTPS webhook | `Failed` before any request |
| Telegram, Slack, or Discord HTTP error | `Failed("HTTP <status>")` |
| Network failure | `Failed("transport error (<kind>)")` without the URL so bot tokens do not leak |
| osascript missing or non-zero exit | `Failed` for the macOS channel only |

A failure in one channel never suppresses the others.
