//! telfs — Telegram File System.
//!
//! Browse the filesystem of the computer running this bot from Telegram as an
//! interactive file manager: tap a folder to enter it, tap a file to get
//! actions (download / rename / delete), use `.` and `..` like in a shell.
//!
//! Setup:
//!   1. Create a bot via @BotFather and copy the token.
//!   2. `cp .env.example .env` and fill in `TELOXIDE_TOKEN` and `ALLOWED_USER_ID`.
//!   3. `cargo run`

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, Message, MessageId,
};
use teloxide::utils::command::BotCommands;
use tokio::sync::Mutex;

/// Number of entries per page in a directory listing.
const PAGE_SIZE: usize = 30;

/// A keyboard button; shorthand.
fn btn(text: impl Into<String>, data: impl Into<String>) -> InlineKeyboardButton {
    InlineKeyboardButton::callback(text, data)
}

/// Absolutize and normalize a path (resolve symlinks, `.`, `..`), if possible.
///
/// The bot must always work with absolute paths: `Path::parent()` on a relative
/// path like `"."` yields `""` (an empty path), which breaks navigation.
fn canonical_dir(dir: &Path) -> Option<PathBuf> {
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(dir)
    };
    std::fs::canonicalize(&abs).ok()
}

/// Maps short callback tokens to the paths they refer to.
///
/// Telegram limits callback data to 64 bytes, so long paths are stored here and
/// referenced by a short token. Entries are only alive while the user still
/// has the corresponding message on screen.
#[derive(Clone, Default)]
struct CallbackStore {
    inner: Arc<StdMutex<StoreInner>>,
}

#[derive(Default)]
struct StoreInner {
    map: HashMap<String, PathBuf>,
    next: u64,
}

impl CallbackStore {
    fn put(&self, path: &Path) -> String {
        let mut s = self.inner.lock().unwrap();
        if s.map.len() > 500 {
            s.map.clear();
        }
        s.next += 1;
        let tok = format!("t{s}", s = s.next);
        s.map.insert(tok.clone(), path.to_path_buf());
        tok
    }

    fn get(&self, token: &str) -> Option<PathBuf> {
        self.inner.lock().unwrap().map.get(token).cloned()
    }
}

/// Shared state: the "current directory" of the session, config, and any
/// name input the bot is waiting for.
#[derive(Clone)]
struct State {
    cwd: Arc<Mutex<PathBuf>>,
    allowed_user: Option<u64>,
    pending: Arc<Mutex<Option<Pending>>>,
    show_hidden: Arc<Mutex<bool>>,
}

enum Pending {
    NewFile { dir: PathBuf },
    NewDir { dir: PathBuf },
    Rename { path: PathBuf },
}

impl State {
    fn from_env() -> Self {
        let allowed = std::env::var("ALLOWED_USER_ID")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok());
        let start = std::env::var("START_DIR")
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let start = canonical_dir(&start).unwrap_or(start);
        State {
            cwd: Arc::new(Mutex::new(start)),
            allowed_user: allowed,
            pending: Arc::new(Mutex::new(None)),
            show_hidden: Arc::new(Mutex::new(false)),
        }
    }

    /// Resolve a user-supplied path (optional) against the current dir.
    async fn resolve(&self, path: Option<&str>) -> PathBuf {
        let cwd = self.cwd.lock().await;
        match path {
            Some(p) if !p.is_empty() => cwd.join(p),
            _ => cwd.clone(),
        }
    }
}

#[derive(BotCommands, Clone)]
#[command(rename_rule = "lowercase", description = "These commands are supported:")]
enum Command {
    #[command(description = "show this help")]
    Help,
    #[command(description = "print the current directory")]
    Pwd,
    #[command(description = "open the interactive file manager")]
    Ls { path: String },
    #[command(description = "change the current directory")]
    Cd { path: String },
    #[command(description = "send a file to this chat (path, can be relative)")]
    Download { path: String },
    #[command(description = "open the bot settings")]
    Settings,
}

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    log::info!("starting telfs");

    let state = State::from_env();
    let store = CallbackStore::default();
    let bot = Bot::from_env();

    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .filter_command::<Command>()
                .endpoint(handle_command),
        )
        .branch(
            Update::filter_message()
                .filter_map(|msg: Message| {
                    let file = msg
                        .document()
                        .map(|d| (d.file.id.clone(), d.file_name.clone()))
                        .or_else(|| {
                            msg.audio().map(|a| (a.file.id.clone(), a.file_name.clone()))
                        })
                        .or_else(|| {
                            msg.video().map(|v| (v.file.id.clone(), v.file_name.clone()))
                        });
                    file.map(|(file_id, name)| {
                        let name = name.or_else(|| msg.text().map(|t| t.to_string()));
                        (msg, file_id, name)
                    })
                })
                .endpoint(handle_upload),
        )
        .branch(
            Update::filter_message()
                .filter_map(|msg: Message| msg.text().map(|t| (msg.clone(), t.to_owned())))
                .endpoint(handle_text),
        )
        .branch(Update::filter_callback_query().endpoint(handle_callback));

    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state, store])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;
}

/// The only user who is allowed to talk to this bot.
fn is_owner(user_id: u64, state: &State) -> bool {
    match state.allowed_user {
        Some(allowed) => user_id == allowed,
        None => true, // no restriction configured — warn and allow
    }
}

fn is_owner_msg(msg: &Message, state: &State) -> bool {
    msg.from.as_ref().map(|u| is_owner(u.id.0, state)).unwrap_or(false)
}

/// Render a directory listing as (header text, keyboard). Also records path
/// tokens in the store.
fn build_dir_listing(
    store: &CallbackStore,
    dir: &Path,
    page: usize,
    show_hidden: bool,
) -> (String, InlineKeyboardMarkup) {
    let mut dirs: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            match e.file_type().map(|t| t.is_dir()) {
                Ok(true) => dirs.push(name),
                _ => files.push(name),
            }
        }
    }
    dirs.sort();
    files.sort();

    let total = dirs.len() + files.len();
    let pages = total.div_ceil(PAGE_SIZE).max(1);
    let page = page.min(pages - 1);
    let start = page * PAGE_SIZE;

    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();

    // `.` and `..`, like in a shell.
    let mut nav_row = vec![btn(".", format!("nav:{}", store.put(dir)))];
    if let Some(parent) = dir.parent() {
        // For a canonicalized (absolute) path the parent is never empty,
        // and the root `/` has no parent at all.
        if !parent.as_os_str().is_empty() {
            nav_row.push(btn("..", format!("nav:{}", store.put(parent))));
        }
    }
    rows.push(nav_row);

    // Folders first, then files.
    let mut entries = dirs
        .into_iter()
        .map(|n| (true, n))
        .chain(files.into_iter().map(|n| (false, n)));
    for (is_dir, name) in entries.by_ref().skip(start).take(PAGE_SIZE) {
        let full = dir.join(&name);
        if is_dir {
            rows.push(vec![btn(format!("📁 {name}/"), format!("nav:{}", store.put(&full)))]);
        } else {
            rows.push(vec![btn(format!("📄 {name}"), format!("file:{}", store.put(&full)))]);
        }
    }

    if pages > 1 {
        let mut pager = Vec::new();
        if page > 0 {
            pager.push(btn("◀️", format!("page:{}:{}", store.put(dir), page - 1)));
        }
        pager.push(btn(format!("{}/{}", page + 1, pages), format!("page:{}:{}", store.put(dir), page)));
        if page + 1 < pages {
            pager.push(btn("▶️", format!("page:{}:{}", store.put(dir), page + 1)));
        }
        rows.push(pager);
    }

    rows.push(vec![
        btn("📤 Upload", format!("upload:{}", store.put(dir))),
        btn("📄 New file", format!("newf:{}", store.put(dir))),
        btn("📁 New dir", format!("mkdir:{}", store.put(dir))),
        btn("🔄 Refresh", format!("nav:{}", store.put(dir))),
    ]);
    rows.push(vec![btn("⚙️ Settings", "settings")]);

    let page_info = if pages > 1 {
        format!(" · page {page}/{}", page + 1)
    } else {
        String::new()
    };
    let header = format!("📁 {}\n{} items{page_info}", dir.display(), total);
    (header, InlineKeyboardMarkup::new(rows))
}

/// Show a directory listing, editing the given message or sending a new one.
/// Also keeps the shared `cwd` in sync with what the user is viewing.
async fn show_dir(
    bot: &Bot,
    state: &State,
    store: &CallbackStore,
    chat_id: ChatId,
    msg_id: Option<MessageId>,
    dir: &Path,
    page: usize,
) -> ResponseResult<()> {
    // Always work with canonical absolute paths — see `canonical_dir`.
    let dir = canonical_dir(dir).unwrap_or_else(|| dir.to_path_buf());
    *state.cwd.lock().await = dir.clone();
    let show_hidden = *state.show_hidden.lock().await;
    let (text, markup) = build_dir_listing(store, &dir, page, show_hidden);
    match msg_id {
        Some(id) => {
            let edited = bot
                .edit_message_text(chat_id, id, text.clone())
                .reply_markup(markup.clone())
                .await;
            if edited.is_err() {
                // Original message is gone (too old / deleted) — post a fresh one.
                bot.send_message(chat_id, text).reply_markup(markup).await?;
            }
        }
        None => {
            bot.send_message(chat_id, text).reply_markup(markup).await?;
        }
    }
    Ok(())
}

/// The actions panel shown when the user taps a file.
async fn show_file_panel(
    bot: &Bot,
    store: &CallbackStore,
    chat_id: ChatId,
    msg_id: MessageId,
    path: &Path,
) -> ResponseResult<()> {
    let path = canonical_dir(path).unwrap_or_else(|| path.to_path_buf());
    let (text, rows) = file_panel_content(store, &path);
    bot.edit_message_text(chat_id, msg_id, text)
        .reply_markup(InlineKeyboardMarkup::new(rows))
        .await?;
    Ok(())
}

/// Photo sent together with its action panel (single message).
async fn show_photo_panel(
    bot: &Bot,
    store: &CallbackStore,
    chat_id: ChatId,
    path: &Path,
) -> ResponseResult<()> {
    let path = canonical_dir(path).unwrap_or_else(|| path.to_path_buf());
    let (text, rows) = file_panel_content(store, &path);
    bot.send_photo(chat_id, InputFile::file(&path))
        .caption(text)
        .reply_markup(InlineKeyboardMarkup::new(rows))
        .await?;
    Ok(())
}

/// Build the caption text and action buttons for a file panel.
fn file_panel_content(
    store: &CallbackStore,
    path: &Path,
) -> (String, Vec<Vec<InlineKeyboardButton>>) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let size = std::fs::metadata(path)
        .map(|m| human_size(m.len()))
        .unwrap_or_else(|_| "?".to_string());
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();

    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    if is_text_file(path) {
        rows.push(vec![
            btn("👁 Open", format!("open:{}", store.put(path))),
            btn("⬇️ Download", format!("dl:{}", store.put(path))),
        ]);
    } else {
        rows.push(vec![btn("⬇️ Download", format!("dl:{}", store.put(path)))]);
    }
    rows.push(vec![btn("✏️ Rename", format!("rn:{}", store.put(path)))]);
    rows.push(vec![btn("🗑 Delete", format!("rm:{}", store.put(path)))]);
    rows.push(vec![btn("🔙 Back", format!("nav:{}", store.put(&parent)))]);

    let text = format!("📄 {name}\nSize: {size}\n`{}`", path.display());
    (text, rows)
}

/// True for image files (jpg, png, gif, webp, bmp).
fn is_image_file(path: &Path) -> bool {
    const IMAGE_EXT: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "avif"];
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => IMAGE_EXT.contains(&ext.to_ascii_lowercase().as_str()),
        None => false,
    }
}

/// Heuristic: a file whose content can be opened as text.
fn is_text_file(path: &Path) -> bool {
    const TEXT_EXT: &[&str] = &[
        "txt", "md", "markdown", "log", "sh", "bash", "zsh", "py", "rs", "js", "ts", "tsx",
        "jsx", "c", "h", "cpp", "hpp", "cc", "go", "rb", "pl", "lua", "json", "yaml", "yml",
        "toml", "ini", "conf", "cfg", "env", "xml", "html", "htm", "css", "scss", "csv", "tsv",
        "sql", "java", "kt", "swift", "nim", "zig", "r", "vue", "svelte", "dockerfile", "gitignore",
        "gitattributes", "editorconfig", "nix",
    ];
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if TEXT_EXT.contains(&ext.to_ascii_lowercase().as_str()) => true,
        _ => {
            match path.file_name().and_then(|n| n.to_str()) {
                Some(name) if name.eq_ignore_ascii_case("makefile") => true,
                Some(name) if name.eq_ignore_ascii_case("dockerfile") => true,
                Some(name) if name.starts_with(".bashrc")
                    || name.starts_with(".zshrc")
                    || name.starts_with(".profile")
                    || name.starts_with(".gitconfig")
                    || name.eq(".env") =>
                {
                    true
                }
                _ => false,
            }
        }
    }
}

/// File name used when sending a document. For text files with a non-standard
/// extension (toml, yaml, ini, …) appends `.txt` so the phone's text editor can
/// open them as plain text.
fn send_file_name(path: &Path) -> String {
    let fallback = || {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string())
    };
    if !is_text_file(path) {
        return fallback();
    }
    const SAFE_EXT: &[&str] = &[
        "txt", "md", "markdown", "log", "json", "csv", "tsv", "xml", "html", "htm", "css", "js",
        "py", "sh",
    ];
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if SAFE_EXT.contains(&ext.to_ascii_lowercase().as_str()) => fallback(),
        _ => {
            let stem = path
                .file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_string());
            format!("{stem}.txt")
        }
    }
}

/// Confirm-then-delete: first tap asks "really?", second tap deletes.
async fn show_delete_confirm(
    bot: &Bot,
    store: &CallbackStore,
    chat_id: ChatId,
    msg_id: MessageId,
    path: &Path,
) -> ResponseResult<()> {
    let path = canonical_dir(path).unwrap_or_else(|| path.to_path_buf());
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_string());
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let rows = vec![
        vec![
            btn("✅ Yes, delete", format!("rmc:{}", store.put(&path))),
            btn("❌ No", format!("nav:{}", store.put(&parent))),
        ],
    ];
    bot.edit_message_text(chat_id, msg_id, format!("Delete {name}?"))
        .reply_markup(InlineKeyboardMarkup::new(rows))
        .await?;
    Ok(())
}

/// The bot's settings screen: toggles and other options.
async fn show_settings(
    bot: &Bot,
    state: &State,
    chat_id: ChatId,
    msg_id: Option<MessageId>,
) -> ResponseResult<()> {
    let show_hidden = *state.show_hidden.lock().await;
    let hidden_label = if show_hidden { "✅ on" } else { "❌ off" };
    let text = format!("⚙️ Settings\n\nShow hidden files: {hidden_label}");
    let rows = vec![
        vec![btn("👁 Show hidden files", "set:hidden")],
        vec![btn("🔙 Back to files", "back_files")],
    ];
    match msg_id {
        Some(id) => {
            let edited = bot
                .edit_message_text(chat_id, id, text.clone())
                .reply_markup(InlineKeyboardMarkup::new(rows.clone()))
                .await;
            if edited.is_err() {
                bot.send_message(chat_id, text).reply_markup(InlineKeyboardMarkup::new(rows)).await?;
            }
        }
        None => {
            bot.send_message(chat_id, text).reply_markup(InlineKeyboardMarkup::new(rows)).await?;
        }
    }
    Ok(())
}

async fn handle_command(
    bot: Bot,
    state: State,
    store: CallbackStore,
    msg: Message,
    cmd: Command,
) -> ResponseResult<()> {
    if !is_owner_msg(&msg, &state) {
        return Ok(());
    }
    match cmd {
        Command::Help => {
            bot.send_message(msg.chat.id, Command::descriptions().to_string())
                .await?;
        }
        Command::Pwd => {
            let cwd = state.cwd.lock().await;
            bot.send_message(msg.chat.id, cwd.display().to_string()).await?;
        }
        Command::Ls { path } => {
            let path = if path.is_empty() { None } else { Some(path.as_str()) };
            let target = state.resolve(path).await;
            if target.is_dir() {
                show_dir(&bot, &state, &store, msg.chat.id, None, &target, 0).await?;
            } else {
                bot.send_message(
                    msg.chat.id,
                    format!("❌ no such directory: {}", target.display()),
                )
                .await?;
            }
        }
        Command::Cd { path } => {
            let cwd = state.resolve(Some(&path)).await;
            match std::fs::canonicalize(&cwd) {
                Ok(canon) if canon.is_dir() => {
                    *state.cwd.lock().await = canon.clone();
                    bot.send_message(msg.chat.id, format!("📂 {}", canon.display())).await?;
                }
                _ => {
                    bot.send_message(
                        msg.chat.id,
                        format!("❌ no such directory: {}", cwd.display()),
                    )
                    .await?;
                }
            }
        }
        Command::Download { path } => {
            let target = state.resolve(Some(&path)).await;
            match std::fs::metadata(&target) {
                Ok(m) if m.is_file() => {
                    let name = send_file_name(&target);
                    let input = InputFile::file(&target).file_name(name);
                    bot.send_document(msg.chat.id, input).await?;
                }
                Ok(_) => {
                    bot.send_message(
                        msg.chat.id,
                        format!("❌ not a file: {}", target.display()),
                    )
                    .await?;
                }
                Err(e) => {
                    bot.send_message(
                        msg.chat.id,
                        format!("❌ {}: {e}", target.display()),
                    )
                    .await?;
                }
            }
        }
        Command::Settings => {
            show_settings(&bot, &state, msg.chat.id, None).await?;
        }
    }
    Ok(())
}

/// Handle plain text messages: they complete a pending "type a name" request
/// (new file, new folder, rename).
async fn handle_text(
    bot: Bot,
    state: State,
    store: CallbackStore,
    msg: Message,
    text: String,
) -> ResponseResult<()> {
    if !is_owner_msg(&msg, &state) {
        return Ok(());
    }
    let pending = state.pending.lock().await.take();
    let Some(pending) = pending else { return Ok(()) };
    let chat_id = msg.chat.id;
    let name = text.trim();

    let (base, message) = match pending {
        Pending::NewFile { dir } => {
            let res = create_entry(&dir, name, true);
            match res {
                Ok(p) => (dir.clone(), format!("✅ created {}", p.display())),
                Err(e) => (dir.clone(), format!("❌ {e}")),
            }
        }
        Pending::NewDir { dir } => {
            let res = create_entry(&dir, name, false);
            match res {
                Ok(p) => (dir.clone(), format!("✅ created {}", p.display())),
                Err(e) => (dir.clone(), format!("❌ {e}")),
            }
        }
        Pending::Rename { path } => {
            let new_name = name.to_owned();
            let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let dest = parent.join(new_name);
            if name.is_empty() || name.contains('/') {
                (parent, "❌ invalid name".to_string())
            } else if dest == path {
                (parent, "⚠️ same name".to_string())
            } else {
                match std::fs::rename(&path, &dest) {
                    Ok(_) => (parent, format!("✅ renamed to {}", dest.display())),
                    Err(e) => (parent, format!("❌ {e}")),
                }
            }
        }
    };

    bot.send_message(chat_id, message).await?;
    show_dir(&bot, &state, &store, chat_id, None, &base, 0).await
}

fn create_entry(dir: &Path, name: &str, is_file: bool) -> std::io::Result<PathBuf> {
    if name.is_empty() || name.contains('/') {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid name"));
    }
    let path = dir.join(name);
    if is_file {
        std::fs::File::create(&path)?;
    } else {
        std::fs::create_dir(&path)?;
    }
    Ok(path)
}

/// Receive a document/audio/video sent by the owner and save it into the
/// current directory.
async fn handle_upload(
    bot: Bot,
    state: State,
    store: CallbackStore,
    msg: Message,
    file_id: String,
    name: Option<String>,
) -> ResponseResult<()> {
    if !is_owner_msg(&msg, &state) {
        return Ok(());
    }
    let chat_id = msg.chat.id;
    let name = name.unwrap_or_else(|| format!("download_{file_id}"));
    let cwd = state.cwd.lock().await.clone();
    let dest = cwd.join(&name);
    bot.send_message(chat_id, format!("⬆️ receiving {name} → {}", cwd.display()))
        .await?;
    let mut file = match tokio::fs::File::create(&dest).await {
        Ok(f) => f,
        Err(e) => {
            bot.send_message(chat_id, format!("❌ cannot create {}: {e}", dest.display()))
                .await?;
            return Ok(());
        }
    };
    match bot.download_file(&file_id, &mut file).await {
        Ok(_) => {
            bot.send_message(chat_id, format!("✅ saved: {}", dest.display()))
                .await?;
        }
        Err(e) => {
            bot.send_message(chat_id, format!("❌ {e}")).await?;
        }
    }
    show_dir(&bot, &state, &store, chat_id, None, &cwd, 0).await
}

async fn handle_callback(
    bot: Bot,
    state: State,
    store: CallbackStore,
    q: CallbackQuery,
) -> ResponseResult<()> {
    if !is_owner(q.from.id.0, &state) {
        return Ok(());
    }
    let chat_id = q.regular_message().map(|m| m.chat.id);
    let msg_id = q.regular_message().map(|m| m.id);
    let Some((chat_id, msg_id)) = chat_id.zip(msg_id) else { return Ok(()) };
    let data = q.data.clone().unwrap_or_default();
    let mut parts = data.split(':');
    let action = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("");
    let arg2 = parts.next().unwrap_or("");

    match action {
        "nav" => {
            match store.get(arg) {
                Some(dir) => show_dir(&bot, &state, &store, chat_id, Some(msg_id), &dir, 0).await?,
                None => {
                    bot.answer_callback_query(q.id).text("expired, use /ls").await?;
                    return Ok(());
                }
            }
        }
        "page" => {
            let page = arg2.parse().unwrap_or(0);
            match store.get(arg) {
                Some(dir) => show_dir(&bot, &state, &store, chat_id, Some(msg_id), &dir, page).await?,
                None => {
                    bot.answer_callback_query(q.id).text("expired, use /ls").await?;
                    return Ok(());
                }
            }
        }
        "file" => {
            match store.get(arg) {
                Some(path) => {
                    if is_image_file(&path) {
                        show_photo_panel(&bot, &store, chat_id, &path).await?;
                    } else {
                        show_file_panel(&bot, &store, chat_id, msg_id, &path).await?;
                    }
                }
                None => {
                    bot.answer_callback_query(q.id).text("expired, use /ls").await?;
                    return Ok(());
                }
            }
        }
        "open" | "dl" => {
            let toast = if action == "open" { "👁 opening…" } else { "⬇️ downloading…" };
            match store.get(arg) {
                Some(path) => {
                    bot.answer_callback_query(q.id).text(toast).await?;
                    match std::fs::metadata(&path) {
                        Ok(m) if m.is_file() => {
                            let name = send_file_name(&path);
                            let input = InputFile::file(&path).file_name(name);
                            let (text, rows) = file_panel_content(&store, &path);
                            bot.send_document(chat_id, input)
                                .caption(text)
                                .reply_markup(InlineKeyboardMarkup::new(rows))
                                .await?;
                        }
                        Ok(_) => {
                            bot.send_message(chat_id, format!("❌ not a file: {}", path.display()))
                                .await?;
                        }
                        Err(e) => {
                            bot.send_message(chat_id, format!("❌ {}: {e}", path.display()))
                                .await?;
                        }
                    }
                    return Ok(());
                }
                None => {
                    bot.answer_callback_query(q.id).text("expired, use /ls").await?;
                    return Ok(());
                }
            }
        }
        "rn" => {
            match store.get(arg) {
                Some(path) => {
                    *state.pending.lock().await = Some(Pending::Rename { path });
                    bot.answer_callback_query(q.id)
                        .text("✏️ type the new name")
                        .await?;
                }
                None => {
                    bot.answer_callback_query(q.id).text("expired, use /ls").await?;
                }
            }
            return Ok(());
        }
        "rm" => {
            match store.get(arg) {
                Some(path) => {
                    show_delete_confirm(&bot, &store, chat_id, msg_id, &path).await?;
                }
                None => {
                    bot.answer_callback_query(q.id).text("expired, use /ls").await?;
                    return Ok(());
                }
            }
        }
        "rmc" => {
            match store.get(arg) {
                Some(path) => {
                    let parent = canonical_dir(&path)
                        .and_then(|p| p.parent().map(Path::to_path_buf))
                        .unwrap_or_else(|| PathBuf::from("."));
                    let result = if path.is_dir() {
                        std::fs::remove_dir(&path)
                    } else {
                        std::fs::remove_file(&path)
                    };
                    match result {
                        Ok(_) => {
                            bot.answer_callback_query(q.id).text("🗑 deleted").await?;
                        }
                        Err(e) => {
                            bot.answer_callback_query(q.id)
                                .text(format!("❌ {e}"))
                                .await?;
                        }
                    }
                    show_dir(&bot, &state, &store, chat_id, Some(msg_id), &parent, 0).await?;
                }
                None => {
                    bot.answer_callback_query(q.id).text("expired, use /ls").await?;
                    return Ok(());
                }
            }
        }
        "upload" => {
            let dir = match store.get(arg) {
                Some(d) => d,
                None => state.cwd.lock().await.clone(),
            };
            bot.answer_callback_query(q.id)
                .text(format!("📤 send me a file — it'll be saved to {}", dir.display()))
                .await?;
        }
        "mkdir" => {
            if let Some(dir) = store.get(arg) {
                *state.pending.lock().await = Some(Pending::NewDir { dir });
                bot.answer_callback_query(q.id)
                    .text("📁 type the folder name")
                    .await?;
            }
        }
        "newf" => {
            if let Some(dir) = store.get(arg) {
                *state.pending.lock().await = Some(Pending::NewFile { dir });
                bot.answer_callback_query(q.id)
                    .text("📄 type the file name")
                    .await?;
            }
        }
        "settings" => {
            show_settings(&bot, &state, chat_id, Some(msg_id)).await?;
        }
        "set" => match arg {
            "hidden" => {
                let new_value = {
                    let mut h = state.show_hidden.lock().await;
                    *h = !*h;
                    *h
                };
                bot.answer_callback_query(q.id)
                    .text(if new_value {
                        "👁 hidden files shown"
                    } else {
                        "🙈 hidden files hidden"
                    })
                    .await?;
                show_settings(&bot, &state, chat_id, Some(msg_id)).await?;
            }
            _ => {
                bot.answer_callback_query(q.id).text("unknown setting").await?;
            }
        },
        "back_files" => {
            let cwd = state.cwd.lock().await.clone();
            show_dir(&bot, &state, &store, chat_id, Some(msg_id), &cwd, 0).await?;
        }
        _ => {
            bot.answer_callback_query(q.id).text("unknown action").await?;
        }
    }
    Ok(())
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}
