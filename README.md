# telfs

Telegram File System — browse and manage files on your machine from Telegram.

## Features

- **Navigate directories** — tap folders to enter, `..` to go up, `.` to refresh
- **Download files** — tap a file to get it sent to the chat
- **Upload files** — send any file to the bot to save it in the current directory
- **Create / Rename / Delete** — full CRUD for files and folders
- **Text preview** — open `.txt`, `.md`, `.json`, `.csv`, etc. directly in Telegram
- **Image preview** — photos are shown inline with an action panel
- **Hidden files toggle** — show or hide dotfiles from the listing
- **Page navigation** — directories with many entries are paginated (30 per page)
- **Access control** — restrict to a single Telegram user via `ALLOWED_USER_ID`

## Setup

1. Create a bot via [@BotFather](https://t.me/BotFather) and copy the token.
2. Copy `.env.example` → `.env` and fill in:
   ```
   TELOXIDE_TOKEN=<your-bot-token>
   ALLOWED_USER_ID=<your-telegram-user-id>
   START_DIR=/            # optional, defaults to "."
   ```
3. Build and run:
   ```bash
   cargo build --release
   cargo run --release
   ```

## Commands

| Command | Description |
|---------|-------------|
| `/help` | Show available commands |
| `/pwd` | Print the current directory |
| `/ls [path]` | Open the interactive file manager |
| `/cd <path>` | Change the current directory |
| `/download <path>` | Send a file to the chat |
| `/settings` | Open the settings menu |

## Keyboard layout

The inline keyboard shows:

```
.  ..
📁 folder/
📄 file.txt
───────────────
◀️  1/3  ▶️
📤 Upload  📄 New file  📁 New dir  🔄 Refresh
⚙️ Settings
```

Tapping a file opens an action panel:

```
👁 Open  ⬇️ Download
───────────────
✏️ Rename  🗑 Delete
```

For text files, **Open** sends the file content as a message.
For images, the photo is sent inline with the same action panel attached.

## Environment variables

| Variable | Required | Description |
|----------|----------|-------------|
| `TELOXIDE_TOKEN` | yes | Bot token from @BotFather |
| `ALLOWED_USER_ID` | no | Telegram user ID to restrict access |
| `START_DIR` | no | Starting directory (default: `.`) |

## Dependencies

- [teloxide](https://crates.io/crates/teloxide) — Telegram bot framework
- [tokio](https://crates.io/crates/tokio) — async runtime
- [dotenvy](https://crates.io/crates/dotenvy) — `.env` loader
- [env_logger](https://crates.io/crates/env_logger) — logging

## License

MIT
