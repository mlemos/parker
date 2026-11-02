// Parker backend — file, session & settings commands, plus the menu-bar app
// wiring (tray icon, accessory activation, global shortcut, quit/hide).
//
// Design notes:
// - The frontend never passes absolute paths for notes. It passes a note *name*
//   (a bare filename). The backend joins it to the notes directory and rejects
//   anything with a path separator or "..". Path traversal from the webview is
//   impossible.
// - Writes are atomic: content goes to a temp file which is then renamed over
//   the target. A crash mid-write can never leave a half-written note.
// - The notes directory is configurable (Settings), defaulting to
//   ~/Documents/Parker.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde::{Deserialize, Serialize};

mod agents;
mod external;
mod windows;
#[cfg(target_os = "macos")]
mod filedrop;
mod monitor;
mod folder;
mod statusbar;
mod updates;

#[derive(Serialize, Deserialize, Clone)]
struct NoteMeta {
    name: String,
    modified: u64, // seconds since UNIX epoch, 0 if unknown
    size: u64,     // bytes; 0 is how an empty note tells itself apart in a list
    /// Where the note really lives, when it is a symlink to a file: the app
    /// edits that file through the link, and says so before a rename or a
    /// trash acts on the link instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct Session {
    #[serde(default)]
    open: Vec<String>,
    #[serde(default)]
    active: Option<String>,
    #[serde(default)]
    theme: Option<String>,
    /// The theme's editor background ("#0b0a14"), so a window Rust builds
    /// before its page has painted can already wear it (see paint_before_load).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theme_bg: Option<String>,
    /// Split layout tree (opaque JSON owned by the frontend). None → single pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layout: Option<serde_json::Value>,
    /// Focused group id within the layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focused: Option<String>,
    /// Note windows — one note each, with its frame. windows.rs owns this
    /// part: the main window's save fills it in, a note window moving or
    /// closing rewrites it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    windows: Vec<windows::NoteWindowSession>,
    /// The tab status of every open note that isn't simply saved (error,
    /// conflict, unseen, dirty — the tab dot's), by name: written by the
    /// frontend for readers outside Parker, such as the MX Keypad's tab keys.
    /// Parker never reads it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Settings {
    /// Absolute path to the notes folder. None → default (~/Documents/Parker).
    #[serde(default)]
    notes_dir: Option<String>,
    /// Global shortcut accelerator (Tauri format). None → default.
    #[serde(default)]
    shortcut: Option<String>,
    /// Auto commit+push the notes repo when quitting.
    #[serde(default)]
    git_auto_sync: bool,
    /// Minutes between timed commit+push runs. 0 (the default) = off.
    #[serde(default)]
    git_sync_interval: u32,
    /// Webview zoom factor. 1.0 = 100%.
    #[serde(default = "one")]
    zoom: f64,
    /// Editor toggles. These lived in the webview's localStorage until 1.0.2,
    /// which macOS keys by bundle identifier — so changing the identifier
    /// silently reset them. Settings are Parker's, not the webview's.
    #[serde(default)]
    editor_gutter: bool,
    #[serde(default = "yes")]
    editor_wrap: bool,
    #[serde(default)]
    editor_ligatures: bool,
    /// Measure of the text, in columns of the monospace font. 0 = the window's
    /// width. Before 1.1.1 the CSS capped the content at 900px, which at the
    /// default size is about 107 columns; the default keeps a measure of that
    /// order rather than opening the line to the full width.
    #[serde(default = "hundred")]
    editor_width: u32,
    /// The side-by-side preview follows the editor: cursor, selection,
    /// scroll and the amber marks. On unless turned off.
    #[serde(default = "yes")]
    preview_sync: bool,
    /// Which images the preview loads: "none", "local" (files next to the
    /// note, which never leave the Mac) or "all" (remote ones too, which the
    /// servers hosting them see being fetched). None unless changed (27/09:
    /// nothing is loaded that the person didn't ask for).
    #[serde(default = "no_images")]
    preview_images: String,
    /// Check GitHub for a newer Parker ~10 s after launch and once a day
    /// (Settings › Updates). On unless turned off.
    #[serde(default = "yes")]
    update_check: bool,
    /// A version "Skip This Version" hid: not offered again by the automatic
    /// check, only by Check for Updates….
    #[serde(default)]
    update_skip: Option<String>,
}

/// serde default for `preview_images`.
fn no_images() -> String {
    "none".to_string()
}

/// A saved or requested image mode, or the default for anything unknown.
fn image_mode(m: &str) -> &'static str {
    match m {
        "local" => "local",
        "all" => "all",
        _ => "none",
    }
}

/// serde default for `zoom` — a missing value means "no zoom", not 0×.
fn one() -> f64 {
    1.0
}

/// serde default for `editor_width` — a settings file from before the key
/// existed keeps a measure close to the old 900px cap.
fn hundred() -> u32 {
    100
}

/// serde default for `editor_wrap` — wrapping is on unless turned off, so a
/// settings file from before the key existed keeps wrapping.
fn yes() -> bool {
    true
}

// Written by hand rather than derived: a derived Default gives `zoom` the f64
// default of 0.0, and load_settings() falls back to Default whenever there is
// no settings file to read — which is every first launch. Scaling a webview by
// zero paints nothing, so the app came up as a black window.
impl Default for Settings {
    fn default() -> Self {
        Self {
            notes_dir: None,
            shortcut: None,
            git_auto_sync: false,
            git_sync_interval: 0,
            zoom: 1.0,
            editor_gutter: false,
            editor_wrap: true,
            editor_ligatures: false,
            editor_width: 100,
            preview_sync: true,
            preview_images: no_images(),
            update_check: true,
            update_skip: None,
        }
    }
}

/// The saved zoom, sanitized.
fn saved_zoom() -> f64 {
    clamp_zoom(load_settings().zoom)
}

/// A zoom factor safe to hand the webview. A hand-edited settings.json can
/// hold 0, a negative or a NaN, and a webview scaled by any of those paints
/// nothing at all — so anything outside the usable range means "no zoom".
fn clamp_zoom(z: f64) -> f64 {
    if z.is_finite() && z >= ZOOM_MIN && z <= ZOOM_MAX {
        z
    } else {
        1.0
    }
}

/// Zoom is applied to the whole webview, so it is clamped to what stays usable
/// rather than to what the API accepts.
const ZOOM_MIN: f64 = 0.5;
const ZOOM_MAX: f64 = 3.0;

/// Dev vs release identity. `debug_assertions` is on for `tauri dev` and off
/// for `tauri build`, so a dev instance runs alongside the installed
/// Parker.app without fighting over its data, tray, session or global hotkey.
#[cfg(debug_assertions)]
mod variant {
    pub const CONFIG_DIR: &str = "Parker-dev"; // ~/Library/Application Support
    pub const NOTES_DIR: &str = "Parker (Dev)"; // ~/Documents
    pub const TITLE: &str = "Parker Dev";
    pub const SHORTCUT: &str = "Ctrl+Alt+Shift+P"; // ⌃⌥⇧P
}
#[cfg(not(debug_assertions))]
mod variant {
    pub const CONFIG_DIR: &str = "Parker";
    pub const NOTES_DIR: &str = "Parker";
    pub const TITLE: &str = "Parker";
    pub const SHORTCUT: &str = "Ctrl+Alt+P"; // ⌃⌥P
}

/// The default global shortcut that summons/dismisses the window. Two
/// modifiers so it won't clash with single-modifier app shortcuts; ⌃⌥ is
/// rarely system-reserved and doesn't steal ⌥P's special character.
const TOGGLE_SHORTCUT: &str = variant::SHORTCUT;

/// The shortcut from settings, or the default.
fn current_shortcut() -> String {
    load_settings()
        .shortcut
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| TOGGLE_SHORTCUT.to_string())
}

// ---- Paths ----------------------------------------------------------------

/// ~/Library/Application Support/Parker — created if missing.
pub(crate) fn config_dir() -> PathBuf {
    let base = dirs::config_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join(variant::CONFIG_DIR);
    let _ = fs::create_dir_all(&dir);
    dir
}

fn session_path() -> PathBuf {
    config_dir().join("session.json")
}

fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

/// In-memory settings cache. Every command used to re-read + re-parse
/// settings.json (via notes_dir()) — thousands of disk hits per session with
/// a 500ms autosave. All writes go through write_settings, which refreshes
/// the cache; external edits to settings.json apply on next launch.
static SETTINGS: std::sync::OnceLock<std::sync::RwLock<Settings>> = std::sync::OnceLock::new();

fn settings_cache() -> &'static std::sync::RwLock<Settings> {
    SETTINGS.get_or_init(|| std::sync::RwLock::new(read_json_or_keep(&settings_path())))
}

/// Read one of Parker's own JSON files, or its defaults. A file that exists
/// but can't be parsed (cut short, hand-edited, written by who knows what) is
/// moved aside to `<name>.broken` first: the next save would otherwise write
/// the defaults over it, and whatever it held — the notes folder the user
/// chose, the tabs they had open — would be gone for good. Keys this version
/// doesn't know (a file from a newer Parker) are ignored, not an error.
fn read_json_or_keep<T: serde::de::DeserializeOwned + Default>(path: &std::path::Path) -> T {
    let Ok(text) = fs::read_to_string(path) else { return T::default() };
    match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            let aside = path.with_extension("json.broken");
            eprintln!("{} can't be read ({e}); kept as {}", path.display(), aside.display());
            let _ = fs::rename(path, &aside);
            T::default()
        }
    }
}

fn load_settings() -> Settings {
    settings_cache().read().map(|s| s.clone()).unwrap_or_default()
}

fn write_settings(s: &Settings) -> Result<(), String> {
    let json = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    let path = settings_path();
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    if let Ok(mut cache) = settings_cache().write() {
        *cache = s.clone();
    }
    Ok(())
}

fn default_notes_dir() -> PathBuf {
    let base = dirs::document_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(variant::NOTES_DIR)
}

/// The resolved notes directory (from settings, or the default). Not created
/// here: a folder the user chose that has gone away (an unmounted disk) must
/// stay gone, not come back empty on the internal disk — see
/// make_parent_within. Only the default is made, once, at launch
/// (ensure_default_notes_dir).
pub(crate) fn notes_dir() -> PathBuf {
    match load_settings().notes_dir {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => default_notes_dir(),
    }
}

/// A Mac where the default folder was removed: make it again. Never on a
/// first run — there the welcome screen makes the folder the person chose,
/// when they press Continue — and never a folder the user chose.
fn ensure_default_notes_dir() {
    if first_run() {
        return;
    }
    if load_settings().notes_dir.map(|p| p.trim().is_empty()).unwrap_or(true) {
        let _ = fs::create_dir_all(default_notes_dir());
    }
}

// ---- First run (Onda 5) ------------------------------------------------------
// The first open on a Mac is a welcome screen, not a folder made in silence:
// Parker looks in Documents › Parker (after saying it will, so macOS's
// Documents prompt comes explained), says what it found, where it syncs and
// what to do on the iPhone, and creates the folder only on Continue.

/// This Mac has never run Parker: no settings and no session. Someone who
/// used Parker before has a session even if they never changed a setting, so
/// the welcome is only ever seen once, by a new person.
fn first_run() -> bool {
    !settings_path().exists() && !session_path().exists()
}

#[tauri::command]
fn is_first_run() -> bool {
    first_run()
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// The first remote's URL, shortened for the screen ("github.com/me/notes").
fn remote_of(dir: &std::path::Path) -> Option<String> {
    let run = |args: &[&str]| run_with_timeout(git_command(dir, args), std::time::Duration::from_secs(5)).ok();
    let names = run(&["remote"])?;
    let name = String::from_utf8_lossy(&names.stdout).lines().next()?.trim().to_string();
    let url = run(&["remote", "get-url", &name])?;
    let url = String::from_utf8_lossy(&url.stdout).trim().to_string();
    (!url.is_empty()).then(|| short_remote(&url))
}

/// "git@github.com:owner/repo.git" or "https://github.com/owner/repo.git" →
/// "github.com/owner/repo".
fn short_remote(url: &str) -> String {
    let u = url.trim().trim_end_matches(".git");
    let u = u.split("://").nth(1).unwrap_or(u);
    let u = u.rsplit('@').next().unwrap_or(u);
    u.replacen(':', "/", 1).trim_matches('/').to_string()
}

#[tauri::command]
async fn inspect_folder(path: String) -> folder::FolderInfo {
    folder::inspect(std::path::Path::new(path.trim()), &home(), &remote_of)
}

#[tauri::command]
async fn icloud_state() -> folder::ICloudState {
    folder::icloud_state(&home())
}

/// The folder to suggest: the first default place that exists, else the
/// first one (to be created). Asking is what triggers macOS's Documents
/// prompt; a refusal comes back as a folder that isn't `readable`.
#[tauri::command]
async fn look_for_notes() -> folder::FolderInfo {
    let home = home();
    let places = folder::default_places(&home, variant::NOTES_DIR, &folder::icloud_state(&home));
    let infos: Vec<_> = places.iter().map(|p| folder::inspect(p, &home, &remote_of)).collect();
    if let Some(denied) = infos.iter().find(|i| !i.readable) {
        return denied.clone();
    }
    infos.iter().find(|i| i.exists).cloned().unwrap_or_else(|| infos[0].clone())
}

/// System Settings, on the pane the welcome screen points at.
#[tauri::command]
fn open_system_settings(pane: String) -> Result<(), String> {
    let url = match pane.as_str() {
        "icloud" => "x-apple.systempreferences:com.apple.systempreferences.AppleIDSettings?iCloud",
        "privacy" => "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders",
        _ => return Err(format!("no such pane: {pane}")),
    };
    Command::new("open").arg(url).spawn().map(|_| ()).map_err(|e| e.to_string())
}

const WELCOME_NOTE: &str = "Welcome to Parker.md";
const WELCOME_TEXT: &str = "# Welcome to Parker

Notes are plain Markdown files in this folder. Any app, and any AI agent, can read them.

/TODO Write your first note (⌘N)
/TODO Find any note with ⌘O
/TODO Press ⌘⏎ on this line to see a to-do change state
";

/// The welcome screen's Continue: make the folder if it isn't there, point
/// Parker at it, and put a Welcome note in it when it has no notes yet.
/// Returns the note to open, if one was made.
#[tauri::command]
fn finish_first_run(app: tauri::AppHandle, path: String) -> Result<Option<String>, String> {
    let dir = set_notes_dir(app, path, false)?;
    let dir = PathBuf::from(dir);
    let has_notes = walk_notes(&dir).iter().any(|(n, _)| folder::is_note_file(n));
    if has_notes {
        return Ok(None);
    }
    atomic_write(&dir.join(WELCOME_NOTE), WELCOME_TEXT)?;
    Ok(Some(WELCOME_NOTE.to_string()))
}

/// A note is named by its path relative to the notes folder — "note.md", or
/// "backlogs/note.md" for one in a subfolder. Reject anything that could
/// reach out of the folder, or name a file the app then refuses to list: a
/// leading separator (absolute), a ".." segment, a segment starting with a
/// dot, an empty segment ("a//b"), a backslash.
fn validate_note_name(name: &str) -> Result<(), String> {
    let bad = name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\\')
        || name
            .split('/')
            .any(|seg| seg.is_empty() || seg == ".." || seg.starts_with('.'));
    if bad {
        return Err(format!("invalid note name: {name:?}"));
    }
    Ok(())
}

pub(crate) fn safe_note_path(name: &str) -> Result<PathBuf, String> {
    validate_note_name(name)?;
    Ok(notes_dir().join(name))
}

/// Whether a file in the notes folder is a note the app shows and syncs.
/// Dotfiles are the OS's business, and .parker-tmp files are ours mid-write.
/// `name` is the relative path; every segment is checked, so a file inside
/// ".git" or ".obsidian" is not a note either.
pub(crate) fn is_listed_note(name: &str) -> bool {
    !name.ends_with(".parker-tmp") && !name.split('/').any(|seg| seg.starts_with('.'))
}

/// Every note in the folder, at any depth, as (relative name, path). Folders
/// starting with a dot are not entered. Symlinked folders are not followed —
/// a loop would never end, and a link out of the folder is out of the folder.
fn walk_notes(dir: &PathBuf) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![(String::new(), dir.clone())];
    while let Some((prefix, d)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(base) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if base.starts_with('.') {
                continue;
            }
            let name = if prefix.is_empty() { base.to_string() } else { format!("{prefix}/{base}") };
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push((name, path));
            } else if (ft.is_file() || (ft.is_symlink() && path.is_file())) && is_listed_note(&name) {
                // A link to a file is a note like any other; a link to a
                // folder is still not followed (see above).
                out.push((name, path));
            }
        }
    }
    out
}

/// The name the webview knows a file by, if it lives in the notes folder —
/// at any depth. None for anything outside, or for a file that is not a
/// listed note (a dotfile, a temp file).
pub(crate) fn note_name_of(path: &std::path::Path) -> Option<String> {
    let notes = notes_dir();
    let notes = notes.canonicalize().unwrap_or(notes);
    let rel = path.strip_prefix(&notes).ok()?;
    let name = rel.to_str()?.to_string();
    if name.is_empty() || !is_listed_note(&name) || validate_note_name(&name).is_err() {
        return None;
    }
    Some(name)
}

/// The scratch file `atomic_write` writes before renaming into place. Built
/// from the whole filename rather than its stem, so saving "notes.md" and
/// "notes.txt" at the same time can't have them writing over each other's
/// temp file.
fn temp_path(path: &PathBuf) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{name}.parker-tmp"))
}

/// Atomic write: temp file in the same dir, then rename over the target.
/// The rename swaps in a new inode, so the old file's permissions are copied
/// across first — a file from outside the notes folder may have been given
/// mode bits on purpose, and a save is not the moment to lose them.
///
/// A symlink is written THROUGH: the rename happens next to the file it
/// points at. Renaming over the link itself would replace it with a plain
/// copy, and the real file would stop getting the edits, silently.
pub(crate) fn atomic_write(path: &PathBuf, content: &str) -> Result<(), String> {
    let real = link_target(path);
    let path = real.as_ref().unwrap_or(path);
    let tmp = temp_path(path);
    // On any failure — a full disk mid-write, a rename refused — the note is
    // untouched (the new text never replaced it) and no half-written temp file
    // is left lying next to it.
    let done = fs::write(&tmp, content).and_then(|_| {
        if let Ok(meta) = fs::metadata(path) {
            let _ = fs::set_permissions(&tmp, meta.permissions());
        }
        fs::rename(&tmp, path)
    });
    if let Err(e) = done {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// Where a symlink ends up, when `path` is one to a file; None otherwise
/// (a plain file, a missing path, a link to a folder or to nothing).
pub(crate) fn link_target(path: &std::path::Path) -> Option<PathBuf> {
    let is_link = fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(false);
    if !is_link {
        return None;
    }
    path.canonicalize().ok().filter(|p| p.is_file())
}

// ---- Note & session commands ---------------------------------------------

#[tauri::command]
fn notes_dir_path() -> String {
    notes_dir().to_string_lossy().into_owned()
}

/// The user's home directory — used by the frontend to abbreviate paths to
/// the "~/…" form for display.
#[tauri::command]
fn home_dir_path() -> String {
    dirs::home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[tauri::command]
async fn list_notes() -> Result<Vec<NoteMeta>, String> {
    let dir = notes_dir();
    let mut notes = Vec::new();
    for (name, path) in walk_notes(&dir) {
        let meta = fs::metadata(&path).ok();
        let modified = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let link = link_target(&path).map(|p| p.to_string_lossy().into_owned());
        notes.push(NoteMeta { name, modified, size, link });
    }
    notes.sort_by(|a, b| b.modified.cmp(&a.modified));
    Ok(notes)
}

#[derive(Serialize)]
struct NoteHit {
    name: String,
    modified: u64,
    size: u64,
    in_name: bool,           // matched by filename
    snippet: Option<String>, // first matching content line (content matches)
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<String>, // see NoteMeta
}

/// The part of a line to show for a match of `q` (already lowercase): the
/// line itself when it is short, otherwise ~140 characters around the match,
/// so a match deep in a very long line still shows up in its snippet.
fn snippet_of(line: &str, q: &str) -> Option<String> {
    let lower = line.to_lowercase();
    let at = lower.find(q)?;
    let line = line.trim();
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= 140 {
        return Some(line.to_string());
    }
    // Where the match starts, in characters (lowercasing can change byte
    // lengths, so count on the lowercase text up to the match).
    let start_c = lower[..at].chars().count().saturating_sub(line.len() - line.trim_start().len());
    let from = start_c.saturating_sub(40).min(chars.len().saturating_sub(140));
    let to = (from + 140).min(chars.len());
    let mut out: String = chars[from..to].iter().collect();
    if from > 0 {
        out.insert(0, '…');
    }
    if to < chars.len() {
        out.push('…');
    }
    Some(out)
}

/// Search notes by filename AND content. Empty query returns all notes.
/// Filename matches rank first; content matches carry a snippet of the line.
#[tauri::command]
async fn search_notes(query: String) -> Result<Vec<NoteHit>, String> {
    let q = query.trim().to_lowercase();
    let dir = notes_dir();
    let mut hits = Vec::new();
    for (name, path) in walk_notes(&dir) {
        let meta = fs::metadata(&path).ok();
        let modified = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);

        if q.is_empty() {
            let link = link_target(&path).map(|p| p.to_string_lossy().into_owned());
            hits.push(NoteHit { name, modified, size, in_name: true, snippet: None, link });
            continue;
        }

        let in_name = name.to_lowercase().contains(&q);
        // Look for the first content line containing the query (for a snippet).
        let snippet = fs::read_to_string(&path)
            .ok()
            .and_then(|content| content.lines().find_map(|line| snippet_of(line, &q)));

        if in_name || snippet.is_some() {
            let link = link_target(&path).map(|p| p.to_string_lossy().into_owned());
            hits.push(NoteHit { name, modified, size, in_name, snippet, link });
        }
    }
    // Filename matches first, then most-recently-modified.
    hits.sort_by(|a, b| b.in_name.cmp(&a.in_name).then(b.modified.cmp(&a.modified)));
    Ok(hits)
}

#[tauri::command]
async fn read_note(app: tauri::AppHandle, name: String) -> Result<String, String> {
    let path = safe_note_path(&name)?;
    // A note iCloud evicted from this Mac is only a name: reading it blocks
    // until the download ends — seconds, or forever offline. Answer at once
    // and fetch it in the background; the tab waits in a "downloading" state.
    if is_dataless(&path) {
        fetch_in_background(app, name, path);
        return Err(format!("{NOT_LOCAL}: This note is in iCloud and isn't on this Mac yet"));
    }
    fs::read_to_string(&path).map_err(|e| e.to_string())
}

/// The prefix of read_note's error for a note that isn't on this Mac yet;
/// the frontend keys on it (workspace.readFailure).
const NOT_LOCAL: &str = "not-local";

/// macOS's st_flags bit for a file whose contents live only in the cloud
/// (<sys/stat.h>: SF_DATALESS). Reading its metadata doesn't download it.
#[cfg(target_os = "macos")]
const SF_DATALESS: u32 = 0x4000_0000;

/// Whether the file is evicted: a name on disk, the contents in iCloud.
fn is_dataless(path: &std::path::Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        fs::symlink_metadata(path)
            .map(|m| dataless_flag(m.st_flags()))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

#[cfg(target_os = "macos")]
fn dataless_flag(st_flags: u32) -> bool {
    st_flags & SF_DATALESS != 0
}

/// Notes being downloaded right now, so a retry doesn't start a second one.
fn fetching() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static SET: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(Default::default)
}

/// Read the file on a thread of its own: the read is what makes macOS
/// download it. When it lands, the note is reported changed, and the tab
/// reloads it like any outside edit; if it can't be had, the tab is told.
fn fetch_in_background(app: tauri::AppHandle, name: String, path: PathBuf) {
    if !fetching().lock().map(|mut s| s.insert(name.clone())).unwrap_or(false) {
        return; // already on its way
    }
    std::thread::spawn(move || {
        use tauri::Emitter;
        let ok = fs::read(&path).is_ok();
        if let Ok(mut s) = fetching().lock() {
            s.remove(&name);
        }
        let event = if ok { "parker://note-changed" } else { "parker://note-unavailable" };
        let _ = app.emit(event, &name);
    });
}

#[tauri::command]
async fn write_note(name: String, content: String, expected: Option<Vec<String>>) -> Result<WriteOutcome, String> {
    let path = safe_note_path(&name)?;
    make_parent_within(&notes_dir(), &path)?;
    guarded_write(&path, &content, expected.as_deref())
}

/// What a save found. `Changed`: the file no longer holds any text Parker
/// knew it by — somebody else wrote it — so nothing was written and the disk
/// text comes back for the conflict bar. `Missing`: the file is not there.
#[derive(Serialize, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum WriteOutcome {
    Written,
    Changed { disk: String },
    Missing,
}

/// A save that will not write over somebody else's edit.
///
/// `expected` is every text Parker knows the file by: what it last read or
/// reloaded, and what it last wrote itself. The file is written only if it
/// still holds one of them (or already holds `content` — then there is
/// nothing to write). Anything else means the file moved without Parker
/// hearing of it — a watcher event lost, a rescan dropped, a sync landing
/// while the Mac slept — and writing would have erased that change in
/// silence. This is what makes conflict detection not depend on the watcher:
/// the watcher makes it prompt, this makes it certain.
///
/// `None` writes unconditionally (nothing to compare against).
pub(crate) fn guarded_write(path: &PathBuf, content: &str, expected: Option<&[String]>) -> Result<WriteOutcome, String> {
    // One save at a time across every window: read, compare and replace must
    // not interleave with Parker's own other save of the same file.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(expected) = expected {
        if is_dataless(path) {
            return Err(format!("{NOT_LOCAL}: This note is in iCloud and isn't on this Mac yet"));
        }
        match fs::read_to_string(path) {
            Ok(current) if current == content => return Ok(WriteOutcome::Written),
            Ok(current) if expected.iter().any(|e| *e == current) => {}
            Ok(current) => return Ok(WriteOutcome::Changed { disk: current }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(WriteOutcome::Missing),
            Err(e) => return Err(e.to_string()),
        }
    }
    atomic_write(path, content).map(|_| WriteOutcome::Written)
}

/// Make the folders between the notes folder and a note ("trips/" for
/// "trips/lisbon.md") — never the notes folder itself. If that is gone (an
/// external disk unmounted, the folder renamed in the Finder), creating it
/// would put a fresh, empty "/Volumes/Work/Notes" on the internal disk and
/// save into it, and nobody would know where the notes went. The save fails
/// instead, and the tab says it couldn't save.
fn make_parent_within(root: &std::path::Path, path: &std::path::Path) -> Result<(), String> {
    if !root.is_dir() {
        return Err(format!("Your notes folder isn't there anymore: {}", root.display()));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Move a note to the OS Trash (recoverable), never a hard unlink.
#[tauri::command]
fn delete_note(app: tauri::AppHandle, name: String) -> Result<(), String> {
    let path = safe_note_path(&name)?;
    if path.exists() {
        trash::delete(&path).map_err(|e| format!("couldn't move to Trash: {e}"))?;
    }
    // A window showing a note that is gone has nothing left to show.
    windows::note_deleted(&app, &name);
    Ok(())
}

/// The extension a new note gets: alphanumerics only, "md" when nothing
/// usable is left. Keeps a dot or a separator out of the generated filename.
fn note_ext(ext: Option<String>) -> String {
    let ext: String = ext
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    if ext.is_empty() {
        "md".to_string()
    } else {
        ext
    }
}

/// Give a new note its file: "Untitled-N.<ext>" (ext defaults to "md"), in
/// `folder` when one is given ("cos/desks", made on the way if need be),
/// holding `content`. Returns its name.
///
/// A new note is a draft in the editor until it has something in it; this is
/// the moment it becomes a file, so an empty Untitled is never left on disk.
#[tauri::command]
fn create_note_with(content: String, ext: Option<String>, folder: Option<String>) -> Result<String, String> {
    let prefix = folder_prefix(folder.as_deref())?;
    create_exclusive(&notes_dir(), &prefix, &note_ext(ext), &content)
}

/// The first free "Untitled-N.<ext>" under `dir`/`prefix`, created with
/// `content` in it. Never writes over a file that is there — not even one
/// that appeared a moment ago, from another window or another Mac through
/// iCloud: the name is claimed by a hard link, which fails if it exists.
/// The link points at a temp file already written in full, so the note
/// appears with its text, never empty and then filled.
fn create_exclusive(dir: &std::path::Path, prefix: &str, ext: &str, content: &str) -> Result<String, String> {
    let first = dir.join(format!("{prefix}Untitled-1.{ext}"));
    make_parent_within(dir, &first)?;
    let parent = first.parent().unwrap_or(dir).to_path_buf();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // The clock alone isn't enough: macOS gives microseconds, so two creates
    // in the same one would share a temp file and one note get the other's text.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(".parker-new-{}-{nanos}-{seq}.parker-tmp", std::process::id()));
    fs::write(&tmp, content).map_err(|e| e.to_string())?;
    let result = claim_name(&tmp, dir, prefix, ext, content);
    let _ = fs::remove_file(&tmp);
    result
}

fn claim_name(tmp: &std::path::Path, dir: &std::path::Path, prefix: &str, ext: &str, content: &str) -> Result<String, String> {
    use std::io::{ErrorKind, Write};
    let mut links = true;
    for n in 1..100_000 {
        let name = format!("{prefix}Untitled-{n}.{ext}");
        let path = dir.join(&name);
        if links {
            match fs::hard_link(tmp, &path) {
                Ok(()) => return Ok(name),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                // A volume without hard links (exFAT, some network shares):
                // claim the name with an exclusive create instead.
                Err(_) => links = false,
            }
        }
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                return f.write_all(content.as_bytes()).map(|_| name).map_err(|e| {
                    let _ = fs::remove_file(&path);
                    e.to_string()
                })
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("could not allocate a new note name".to_string())
}

/// "cos/desks" or "cos/desks/" → "cos/desks/"; nothing → "". The folder is
/// held to the same rules as a note name, so a new note can never land
/// outside the notes folder or inside a dot folder.
fn folder_prefix(folder: Option<&str>) -> Result<String, String> {
    let f = folder.unwrap_or("").trim().trim_matches('/');
    if f.is_empty() {
        return Ok(String::new());
    }
    validate_note_name(f)?;
    Ok(format!("{f}/"))
}

/// Every folder in the notes folder, at any depth, as relative paths
/// ("cos", "cos/desks") — the empty ones included, which is what the walk
/// over notes cannot tell. Dot folders are not entered, symlinks not followed.
#[tauri::command]
fn list_folders() -> Vec<String> {
    walk_folders(&notes_dir())
}

fn walk_folders(dir: &PathBuf) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(String::new(), dir.clone())];
    while let Some((prefix, d)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let Some(base) = entry.file_name().to_str().map(str::to_string) else { continue };
            if base.starts_with('.') {
                continue;
            }
            let name = if prefix.is_empty() { base } else { format!("{prefix}/{base}") };
            stack.push((name.clone(), entry.path()));
            out.push(name);
        }
    }
    out.sort();
    out
}

#[tauri::command]
fn rename_note(app: tauri::AppHandle, from: String, to: String) -> Result<(), String> {
    let from_path = safe_note_path(&from)?;
    let to_path = safe_note_path(&to)?;
    if to_path.exists() {
        return Err(format!("a note named {to:?} already exists"));
    }
    // "a/b.md" moves the note into a — made on the way if need be.
    make_parent_within(&notes_dir(), &to_path)?;
    move_note(&from_path, &to_path)?;
    windows::note_renamed(&app, &from, &to);
    Ok(())
}

/// Which of these notes are symlinks, and to what — for the tabs' tooltips
/// and the rename warning. Only the names asked about are looked at.
#[tauri::command]
fn note_links(names: Vec<String>) -> std::collections::HashMap<String, String> {
    names
        .into_iter()
        .filter_map(|n| {
            let path = safe_note_path(&n).ok()?;
            let real = link_target(&path)?;
            Some((n, real.to_string_lossy().into_owned()))
        })
        .collect()
}

/// Rename a note on disk. A symlink is renamed as a link — the file it points
/// at keeps its own name — and a RELATIVE link that changes folders is made
/// again with an absolute target, since its old relative path would now point
/// somewhere else.
fn move_note(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    let rel_link = fs::read_link(from).ok().filter(|t| t.is_relative());
    match rel_link {
        Some(rel) if from.parent() != to.parent() => {
            let abs = from.parent().unwrap_or(std::path::Path::new("/")).join(rel);
            let abs = abs.canonicalize().unwrap_or(abs);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&abs, to).map_err(|e| e.to_string())?;
            #[cfg(not(unix))]
            return Err("can't move a link on this system".into());
            fs::remove_file(from).map_err(|e| e.to_string())
        }
        _ => fs::rename(from, to).map_err(|e| e.to_string()),
    }
}

fn read_session() -> Session {
    read_json_or_keep(&session_path())
}

#[tauri::command]
fn load_session(app: tauri::AppHandle) -> Session {
    let session = read_session();
    // Files from outside the notes folder are named by path in the session.
    // The webview may only read a path this side has admitted, so they are
    // admitted here, before the restore asks for them.
    #[cfg(desktop)]
    external::admit_session(&app, &session.open);
    #[cfg(not(desktop))]
    let _ = app;
    session
}

/// The main window's session, as the frontend knows it. The note windows are
/// this side's to remember — they are filled in here, not sent.
#[tauri::command]
fn save_session(app: tauri::AppHandle, mut session: Session) -> Result<(), String> {
    windows::on_main_session_save(&app, &mut session);
    write_session(&session)
}

fn write_session(session: &Session) -> Result<(), String> {
    let json = serde_json::to_string_pretty(session).map_err(|e| e.to_string())?;
    let path = session_path();
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(())
}

/// One line into changes.jsonl in the config folder: every time a note is
/// reloaded from disk or raised as a conflict, what the webview saw. This is
/// how a "Parker says the file changed and I don't think it did" gets
/// investigated with data — the log says which note, how the two texts
/// differed, and whether Parker's own last write was in the picture.
/// Rotated to .1 past a megabyte; best-effort, never an error to the caller.
#[tauri::command]
fn log_change(line: String) {
    use std::io::Write;
    let path = config_dir().join("changes.jsonl");
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > 1_000_000 {
            let _ = fs::rename(&path, path.with_extension("jsonl.1"));
        }
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

// ---- Settings commands ----------------------------------------------------

#[derive(Serialize)]
struct SettingsInfo {
    notes_dir: String,
    autostart: bool,
    shortcut: String,
    default_shortcut: String,
    git_auto_sync: bool,
    git_sync_interval: u32,
    zoom: f64,
    editor_gutter: bool,
    editor_wrap: bool,
    editor_ligatures: bool,
    editor_width: u32,
    preview_sync: bool,
    preview_images: String,
    update_check: bool,
    /// This Parker's version, for Settings › Updates.
    version: String,
}

#[tauri::command]
fn get_settings(app: tauri::AppHandle) -> SettingsInfo {
    let autostart = autostart_enabled(&app);
    let s = load_settings();
    SettingsInfo {
        notes_dir: notes_dir().to_string_lossy().into_owned(),
        autostart,
        shortcut: current_shortcut(),
        default_shortcut: TOGGLE_SHORTCUT.to_string(),
        git_auto_sync: s.git_auto_sync,
        git_sync_interval: s.git_sync_interval,
        zoom: s.zoom,
        editor_gutter: s.editor_gutter,
        editor_wrap: s.editor_wrap,
        editor_ligatures: s.editor_ligatures,
        preview_sync: s.preview_sync,
        editor_width: s.editor_width,
        preview_images: image_mode(&s.preview_images).to_string(),
        update_check: s.update_check,
        version: app.package_info().version.to_string(),
    }
}

/// The editor toggles, all three at once — the frontend owns the live values
/// and writes them whenever one flips, so a partial update has nothing to add.
#[tauri::command]
fn set_editor_prefs(
    app: tauri::AppHandle,
    gutter: bool,
    wrap: bool,
    ligatures: bool,
    width: u32,
) -> Result<(), String> {
    let mut s = load_settings();
    s.editor_gutter = gutter;
    s.editor_wrap = wrap;
    s.editor_ligatures = ligatures;
    s.editor_width = width;
    write_settings(&s)?;
    broadcast_prefs(&app, &s);
    Ok(())
}

#[tauri::command]
fn set_preview_sync(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let mut s = load_settings();
    s.preview_sync = enabled;
    write_settings(&s)?;
    broadcast_prefs(&app, &s);
    Ok(())
}

/// Let the preview load images from under `dir` through the asset protocol.
/// The scope starts empty (tauri.conf.json): only the notes folder and the
/// folders of external files the user opened are ever added, so a note can't
/// point an <img> at ~/.ssh and have it read.
pub(crate) fn allow_images<R: tauri::Runtime>(app: &tauri::AppHandle<R>, dir: &std::path::Path) {
    use tauri::Manager;
    if let Err(e) = app.asset_protocol_scope().allow_directory(dir, true) {
        eprintln!("images: can't allow {}: {e}", dir.display());
    }
}

/// Settings › Privacy & Security: which images the preview may load.
#[tauri::command]
fn set_preview_images(app: tauri::AppHandle, mode: String) -> Result<(), String> {
    let mut s = load_settings();
    s.preview_images = image_mode(&mode).to_string();
    write_settings(&s)?;
    broadcast_prefs(&app, &s);
    Ok(())
}

/// The editor toggles are one setting for the whole app, and every window
/// shows them: a flip in one window is told to all of them, the flipper
/// included (it already holds the value; a second set is nothing).
fn broadcast_prefs(app: &tauri::AppHandle, s: &Settings) {
    use tauri::Emitter;
    let _ = app.emit(
        "parker://prefs",
        serde_json::json!({
            "editor_gutter": s.editor_gutter,
            "editor_wrap": s.editor_wrap,
            "editor_ligatures": s.editor_ligatures,
            "editor_width": s.editor_width,
            "preview_sync": s.preview_sync,
            "preview_images": image_mode(&s.preview_images),
        }),
    );
}

#[tauri::command]
fn set_git_auto_sync(enabled: bool) -> Result<(), String> {
    let mut s = load_settings();
    s.git_auto_sync = enabled;
    write_settings(&s)
}

/// Zoom the whole interface, the way a browser or VS Code does — one
/// transformation over the entire webview, so the editor, the gutter, the tabs
/// and the status bar all change together and in the same frame. Scaling the
/// editor's font instead left the gutter to catch up on its own schedule.
/// Returns the value actually applied, after clamping.
#[tauri::command]
fn set_zoom(app: tauri::AppHandle, scale: f64) -> Result<f64, String> {
    let scale = scale.clamp(ZOOM_MIN, ZOOM_MAX);
    apply_zoom(&app, scale);
    let mut s = load_settings();
    s.zoom = scale;
    write_settings(&s)?;
    Ok(scale)
}

/// Push a zoom factor to every window Parker owns, so About and the shortcut
/// sheet don't sit at 100% next to a zoomed editor.
fn apply_zoom<R: tauri::Runtime>(app: &tauri::AppHandle<R>, scale: f64) {
    use tauri::{Emitter, Manager};
    for (label, w) in app.webview_windows() {
        // Settings stays at 100% (see show_settings_window).
        if label != "settings" {
            let _ = w.set_zoom(scale);
        }
    }
    // Every editor window keeps the current rung for its own ⌘= / ⌘-.
    let _ = app.emit("parker://zoom", scale);
}

/// Minutes between timed syncs; 0 turns the timer off. The timer itself lives
/// in the frontend (GitMenu), which already owns the status poll and the
/// flush-before-commit step — this only persists the choice.
#[tauri::command]
fn set_git_sync_interval(minutes: u32) -> Result<(), String> {
    let mut s = load_settings();
    s.git_sync_interval = minutes;
    write_settings(&s)
}

// ---- Git sync -------------------------------------------------------------
// Parker never runs `git init` or touches credentials — it drives an existing
// repo the user set up in their notes folder, doing only add + commit + push.
// Inspired by the Health Dashboard's commit menu: a rich per-file status, a
// real (editable) commit message, separate commit/push, and a history view.

/// The longest any git command may take. A push that waits on a password
/// nobody will type, or on a network that isn't there, is killed here — the
/// timed sync and the quit both wait for git, and neither may hang.
const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn run_git(args: &[&str]) -> Result<std::process::Output, String> {
    run_with_timeout(git_command(&notes_dir(), args), GIT_TIMEOUT)
}

/// A git command that can never stop to ask anything. The repo's hooks and
/// config are the user's and stay as they are (decided 24/09); this only
/// makes sure no prompt can hold Parker up:
/// - GIT_TERMINAL_PROMPT=0: no username/password prompt (a credential helper,
///   like the macOS keychain, still answers);
/// - ssh in BatchMode: no passphrase or host-key question — on top of the
///   repo's own `core.sshCommand` when it has one, not instead of it;
/// - stdin closed: nothing to read an answer from.
fn git_command(dir: &std::path::Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    // Keep non-ASCII note names literal instead of octal-escaped.
    c.arg("-c")
        .arg("core.quotepath=false")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    // Only the commands that talk to a remote use ssh; the status chip runs
    // the others every few seconds, and they needn't read the config first.
    if matches!(args.first(), Some(&("push" | "fetch" | "pull" | "ls-remote"))) {
        c.env("GIT_SSH_COMMAND", format!("{} -o BatchMode=yes", repo_ssh(dir)));
    }
    c
}

/// The repo's own `core.sshCommand`, or plain ssh.
fn repo_ssh(dir: &std::path::Path) -> String {
    Command::new("git")
        .args(["config", "--get", "core.sshCommand"])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ssh".to_string())
}

/// Run `cmd` and collect its output, killing it if it runs past `limit`.
/// Both pipes are drained on their own threads while it runs, so a command
/// with a lot to say can't fill a pipe and stall before the limit.
fn run_with_timeout(mut cmd: Command, limit: std::time::Duration) -> Result<std::process::Output, String> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git not available: {e}"))?;
    let drain = |p: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = p {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("git took longer than {} s and was stopped", limit.as_secs()));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(e) => return Err(format!("git failed: {e}")),
        }
    };
    Ok(std::process::Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

fn git_is_repo() -> bool {
    run_git(&["rev-parse", "--is-inside-work-tree"])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn git_has_remote() -> bool {
    run_git(&["remote"])
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false)
}

/// Push URL of the first remote (usually `origin`), if any.
fn git_remote_url() -> Option<String> {
    let name = run_git(&["remote"]).ok().and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .next()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })?;
    run_git(&["remote", "get-url", &name])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Push to the remote, setting upstream on the first push so later pushes
/// (and the ahead/behind count) work without manual `git push -u`.
fn git_do_push() -> Result<std::process::Output, String> {
    let has_upstream = run_git(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .map(|o| o.status.success())
        .unwrap_or(false);
    if has_upstream {
        run_git(&["push"])
    } else {
        let branch = run_git(&["rev-parse", "--abbrev-ref", "HEAD"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| "HEAD".to_string());
        run_git(&["push", "-u", "origin", &branch])
    }
}

/// Count newline bytes in an untracked file (its "added" line count).
fn count_lines(rel: &str) -> u32 {
    match std::fs::read(notes_dir().join(rel)) {
        Ok(b) => b.iter().filter(|&&c| c == b'\n').count() as u32,
        Err(_) => 0,
    }
}

#[derive(Serialize)]
struct GitFileChange {
    status: String, // two-char porcelain code (e.g. " M", "A ", "??")
    path: String,
    added: u32,
    deleted: u32,
    binary: bool,
}

#[derive(Serialize)]
struct GitStatus {
    is_repo: bool,
    has_remote: bool,
    /// Push URL of the remote (origin), when one exists. Drives the UI's
    /// "backed up to GitHub vs. local only" indicator.
    remote_url: Option<String>,
    branch: Option<String>,
    /// Commits on HEAD not yet on upstream. -1 when no upstream is configured.
    ahead: i32,
    files: Vec<GitFileChange>,
    total_added: u32,
    total_deleted: u32,
}

impl GitStatus {
    fn empty(is_repo: bool) -> Self {
        GitStatus {
            is_repo,
            has_remote: false,
            remote_url: None,
            branch: None,
            ahead: -1,
            files: Vec::new(),
            total_added: 0,
            total_deleted: 0,
        }
    }
}

/// `git diff --numstat` output → path ↦ (added, deleted, is-binary).
/// Binary files report "-" for both counts instead of a number.
fn parse_numstat(stdout: &str) -> std::collections::HashMap<String, (u32, u32, bool)> {
    let mut out = std::collections::HashMap::new();
    for line in stdout.lines() {
        let mut it = line.splitn(3, '\t');
        let a = it.next().unwrap_or("");
        let d = it.next().unwrap_or("");
        let path = it.next().unwrap_or("");
        if path.is_empty() {
            continue;
        }
        let binary = a == "-" || d == "-";
        out.insert(
            path.to_string(),
            (a.parse().unwrap_or(0), d.parse().unwrap_or(0), binary),
        );
    }
    out
}

/// One line of `git status --porcelain=v1` → (two-char status code, path).
/// A rename reads "old -> new"; the destination is the file that exists now.
/// Paths git chose to quote come back unquoted.
fn parse_status_line(line: &str) -> Option<(String, String)> {
    // XY, a space, then the path. Those first bytes are ASCII in porcelain
    // output; the boundary check keeps a malformed line from panicking.
    if line.len() < 4 || !line.is_char_boundary(3) {
        return None;
    }
    let status = line[..2].to_string();
    let mut path = line[3..].to_string();
    if let Some(idx) = path.find(" -> ") {
        path = path[idx + 4..].to_string();
    }
    if path.len() >= 2 && path.starts_with('"') && path.ends_with('"') {
        path = path[1..path.len() - 1].to_string();
    }
    if path.is_empty() {
        return None;
    }
    Some((status, path))
}

#[tauri::command]
async fn git_status() -> GitStatus {
    if !git_is_repo() {
        return GitStatus::empty(false);
    }

    // Line deltas for tracked changes (staged + unstaged vs HEAD).
    let numstat = run_git(&["diff", "--numstat", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_numstat(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();

    let mut files = Vec::new();
    let mut total_added = 0u32;
    let mut total_deleted = 0u32;
    if let Ok(o) = run_git(&["status", "--porcelain=v1"]) {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let Some((status, path)) = parse_status_line(line) else {
                continue;
            };
            let (added, deleted, binary) = if status.trim() == "??" {
                (count_lines(&path), 0, false)
            } else if let Some(&(a, d, b)) = numstat.get(&path) {
                (a, d, b)
            } else {
                (0, 0, false)
            };
            total_added += added;
            total_deleted += deleted;
            files.push(GitFileChange {
                status,
                path,
                added,
                deleted,
                binary,
            });
        }
    }

    let branch = run_git(&["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    // -1 when there's no upstream to compare against.
    let ahead = run_git(&["rev-list", "--count", "@{u}..HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(-1);

    let remote_url = git_remote_url();
    GitStatus {
        is_repo: true,
        has_remote: remote_url.is_some(),
        remote_url,
        branch,
        ahead,
        files,
        total_added,
        total_deleted,
    }
}

#[derive(Serialize)]
struct GitLogEntry {
    hash: String,
    subject: String,
    rel_date: String,
    /// True when this commit has not yet been pushed to upstream.
    unpushed: bool,
}

/// One line of the `%H\t%h\t%s\t%cr` log format → (full hash, short hash,
/// subject, relative date). The date is split off the end, because a commit
/// subject may itself contain a tab.
fn parse_log_line(line: &str) -> Option<(&str, &str, &str, &str)> {
    let mut it = line.splitn(3, '\t');
    let full = it.next()?;
    let short = it.next()?;
    let rest = it.next()?;
    if short.is_empty() {
        return None;
    }
    let (subject, rel_date) = rest.rsplit_once('\t').unwrap_or((rest, ""));
    Some((full, short, subject, rel_date))
}

#[tauri::command]
async fn git_log(limit: Option<u32>) -> Vec<GitLogEntry> {
    use std::collections::HashSet;
    if !git_is_repo() {
        return Vec::new();
    }
    // Full hashes of commits not yet on upstream.
    let mut unpushed: HashSet<String> = HashSet::new();
    if let Ok(o) = run_git(&["rev-list", "@{u}..HEAD"]) {
        if o.status.success() {
            for l in String::from_utf8_lossy(&o.stdout).lines() {
                let h = l.trim();
                if !h.is_empty() {
                    unpushed.insert(h.to_string());
                }
            }
        }
    }
    let n = limit.unwrap_or(30).clamp(1, 200).to_string();
    let out = match run_git(&[
        "log",
        "-n",
        &n,
        "--pretty=format:%H%x09%h%x09%s%x09%cr",
    ]) {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let mut entries = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((full, short, subject, rel_date)) = parse_log_line(line) else {
            continue;
        };
        entries.push(GitLogEntry {
            hash: short.to_string(),
            subject: subject.to_string(),
            rel_date: rel_date.to_string(),
            unpushed: unpushed.contains(full),
        });
    }
    entries
}

#[derive(Serialize)]
struct CommitResult {
    ok: bool,
    error: Option<String>,
    hash: Option<String>,
    message: String, // human-readable note on success
}

/// What a commit message has to be before Parker will run git with it.
/// Length is counted in characters, not bytes, so a message of emoji is
/// measured the way the person who typed it would measure it.
fn validate_commit_message(message: &str) -> Result<&str, String> {
    let msg = message.trim();
    if msg.is_empty() {
        return Err("Commit message is required.".to_string());
    }
    if msg.chars().count() > 500 {
        return Err("Message too long (>500 chars).".to_string());
    }
    Ok(msg)
}

fn commit_err(msg: impl Into<String>) -> CommitResult {
    CommitResult {
        ok: false,
        error: Some(msg.into()),
        hash: None,
        message: String::new(),
    }
}

#[tauri::command]
async fn git_commit(message: String, push: bool) -> CommitResult {
    if !git_is_repo() {
        return commit_err("Not a git repository — run `git init` in your notes folder first.");
    }
    let msg = match validate_commit_message(&message) {
        Ok(msg) => msg,
        Err(e) => return commit_err(e),
    };
    // Stage everything (respects .gitignore).
    match run_git(&["add", "-A"]) {
        Ok(o) if o.status.success() => {}
        Ok(o) => return commit_err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => return commit_err(e),
    }
    // Anything actually staged?
    let staged = run_git(&["diff", "--cached", "--name-only"])
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    if !staged {
        return commit_err("No changes to commit.");
    }
    match run_git(&["commit", "-m", msg]) {
        Ok(o) if o.status.success() => {}
        Ok(o) => return commit_err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => return commit_err(e),
    }
    let hash = run_git(&["rev-parse", "--short", "HEAD"])
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

    if push && git_has_remote() {
        match git_do_push() {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                return CommitResult {
                    ok: false,
                    error: Some(format!(
                        "Commit saved but push failed: {}. Try `git push` in the terminal — credentials may be needed.",
                        String::from_utf8_lossy(&o.stderr).trim()
                    )),
                    hash,
                    message: String::new(),
                };
            }
            Err(e) => {
                return CommitResult {
                    ok: false,
                    error: Some(format!("Commit saved but push failed: {e}")),
                    hash,
                    message: String::new(),
                };
            }
        }
        return CommitResult {
            ok: true,
            error: None,
            hash,
            message: "Committed & pushed".into(),
        };
    }

    CommitResult {
        ok: true,
        error: None,
        hash,
        message: "Committed".into(),
    }
}

/// Push already-made commits without committing anything new.
#[tauri::command]
async fn git_push() -> CommitResult {
    if !git_is_repo() {
        return commit_err("Not a git repository.");
    }
    if !git_has_remote() {
        return commit_err("No remote configured (add an `origin`).");
    }
    match git_do_push() {
        Ok(o) if o.status.success() => CommitResult {
            ok: true,
            error: None,
            hash: None,
            message: "Pushed".into(),
        },
        Ok(o) => commit_err(format!(
            "Push failed: {}. Try `git push` in the terminal — credentials may be needed.",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => commit_err(format!("Push failed: {e}")),
    }
}

/// Best-effort commit+push used by the auto-sync-on-quit path.
fn auto_commit_push() {
    if !git_is_repo() {
        return;
    }
    let _ = run_git(&["add", "-A"]);
    let staged = run_git(&["diff", "--cached", "--name-only"])
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    if staged {
        let _ = run_git(&["commit", "-m", "Parker auto-sync on quit"]);
    }
    if git_has_remote() {
        let _ = git_do_push();
    }
}

/// Re-register the global summon/dismiss shortcut and persist it.
#[tauri::command]
fn set_shortcut(app: tauri::AppHandle, accelerator: String) -> Result<(), String> {
    #[cfg(desktop)]
    {
        use std::str::FromStr;
        use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};
        let accel = accelerator.trim().to_string();
        let sc = Shortcut::from_str(&accel)
            .map_err(|_| format!("invalid shortcut: {accel}"))?;
        let gs = app.global_shortcut();
        let _ = gs.unregister_all();
        gs.register(sc).map_err(|e| e.to_string())?;
        let mut s = load_settings();
        s.shortcut = Some(accel);
        write_settings(&s)?;
        return Ok(());
    }
    #[cfg(not(desktop))]
    {
        let _ = (app, accelerator);
        Ok(())
    }
}

#[tauri::command]
fn set_autostart(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    #[cfg(desktop)]
    {
        use tauri_plugin_autostart::ManagerExt;
        let m = app.autolaunch();
        return if enabled {
            m.enable().map_err(|e| e.to_string())
        } else {
            m.disable().map_err(|e| e.to_string())
        };
    }
    #[cfg(not(desktop))]
    {
        let _ = (app, enabled);
        Ok(())
    }
}

/// Open a native folder picker; returns the chosen absolute path (or None if
/// the user cancels). Async so the blocking dialog runs off the main thread.
#[tauri::command]
async fn pick_notes_dir(app: tauri::AppHandle) -> Option<String> {
    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        return app
            .dialog()
            .file()
            .blocking_pick_folder()
            .and_then(|p| p.into_path().ok())
            .map(|pb| pb.to_string_lossy().into_owned());
    }
    #[cfg(not(desktop))]
    {
        let _ = app;
        None
    }
}

/// Point Parker at a new notes folder. When `move_existing` is true, existing
/// notes are moved into the new folder first (never clobbering files already
/// there). Returns the resolved absolute path.
#[tauri::command]
fn set_notes_dir(
    #[allow(unused_variables)] app: tauri::AppHandle,
    path: String,
    move_existing: bool,
) -> Result<String, String> {
    let new_dir = PathBuf::from(path.trim());
    if new_dir.as_os_str().is_empty() {
        return Err("empty folder path".into());
    }
    fs::create_dir_all(&new_dir).map_err(|e| e.to_string())?;

    if move_existing {
        let old = notes_dir();
        let old = old.canonicalize().unwrap_or(old);
        let target = new_dir.canonicalize().unwrap_or_else(|_| new_dir.clone());
        if old != target {
            for (name, p) in walk_notes(&old) {
                let dest = target.join(&name);
                if dest.exists() {
                    continue; // don't overwrite a note already in the new folder
                }
                if let Some(parent) = dest.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                // Prefer a rename; fall back to copy+remove across filesystems.
                if fs::rename(&p, &dest).is_err() {
                    fs::copy(&p, &dest).map_err(|e| e.to_string())?;
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }

    let mut s = load_settings();
    s.notes_dir = Some(new_dir.to_string_lossy().into_owned());
    write_settings(&s)?;

    // Point the file watcher at the new folder (no restart needed).
    #[cfg(desktop)]
    rewatch_notes(&app);
    allow_images(&app, &new_dir);
    // Note windows name their notes relative to the old folder.
    windows::close_all(&app);

    // The Settings window changes the folder from outside the editor, so the
    // editor hears about it the way it hears about prefs.
    let resolved = notes_dir().to_string_lossy().into_owned();
    {
        use tauri::Emitter;
        let _ = app.emit("parker://notes-dir", &resolved);
    }
    Ok(resolved)
}

/// A window has flushed and is ready to go. With several editor windows the
/// process leaves only when the last of them has said so — windows.rs keeps
/// the count.
#[tauri::command]
async fn quit(app: tauri::AppHandle, window: tauri::Window) {
    windows::window_flushed(&app, window.label());
}

/// Every window has flushed. If auto-sync is on and the notes folder is a git
/// repo, commit & push before exiting (best-effort).
pub(crate) fn finish_quit(app: &tauri::AppHandle) {
    if load_settings().git_auto_sync {
        auto_commit_push();
    }
    // An update was installed: come back as the new version. The quit path
    // has flushed every save and remembered the windows, so the session
    // restores as it was.
    if RESTART_AFTER_QUIT.load(std::sync::atomic::Ordering::SeqCst) {
        // restart() spawns the new Parker before this one is gone, and skips
        // the Exit event that would close the single-instance socket: closed
        // here, or the new process finds us still listening and leaves.
        #[cfg(desktop)]
        tauri_plugin_single_instance::destroy(app);
        app.restart();
    }
    app.exit(0);
}

static RESTART_AFTER_QUIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// ---- Updates (Onda 6) ----------------------------------------------------------
// The rules are in updates.rs; this is the wiring: the plugin (release builds
// only), the menus, the schedule, and the commands the windows call.

/// The "Check for Updates…" items of the app menu and the menu-bar menu,
/// kept to be renamed "Update to Parker X.Y.Z…" when there is one.
#[derive(Default)]
struct UpdateMenus(std::sync::Mutex<Vec<tauri::menu::MenuItem<tauri::Wry>>>);

const CHECK_LABEL: &str = "Check for Updates…";

fn set_update_menus(app: &tauri::AppHandle, available: Option<&updates::UpdateInfo>) {
    use tauri::Manager;
    let label = available.map(|u| format!("Update to Parker {}…", u.version)).unwrap_or_else(|| CHECK_LABEL.to_string());
    if let Some(m) = app.try_state::<UpdateMenus>() {
        if let Ok(items) = m.0.lock() {
            for i in items.iter() {
                let _ = i.set_text(&label);
            }
        }
    }
}

/// Tell every window, and the menus, what is available now.
fn announce_update(app: &tauri::AppHandle, available: Option<&updates::UpdateInfo>) {
    use tauri::Emitter;
    set_update_menus(app, available);
    let _ = app.emit("parker://update", available);
}

fn pending_info(app: &tauri::AppHandle) -> Option<updates::UpdateInfo> {
    use tauri::Manager;
    app.state::<updates::Pending>().0.lock().ok()?.as_ref().map(|p| p.info.clone())
}

/// Ask GitHub (the endpoint is in tauri.conf.json; a test build points it at
/// a local latest.json through a config of its own — see the runbook).
/// `manual` is Check for Updates…, which also offers a skipped version.
#[cfg(all(desktop, not(debug_assertions)))]
async fn check_for_update(app: &tauri::AppHandle, manual: bool) -> Result<Option<updates::UpdateInfo>, String> {
    use tauri::Manager;
    use tauri_plugin_updater::UpdaterExt;
    let found = app.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| e.to_string())?;
    let skipped = load_settings().update_skip;
    let offered = found.filter(|u| updates::should_offer(&u.version, skipped.as_deref(), manual));
    let info = offered.as_ref().map(|u| updates::UpdateInfo {
        version: u.version.clone(),
        current: u.current_version.clone(),
        notes: u.body.clone().unwrap_or_default(),
    });
    if let Ok(mut p) = app.state::<updates::Pending>().0.lock() {
        *p = offered.map(|update| updates::PendingUpdate { info: info.clone().unwrap(), update });
    }
    announce_update(app, info.as_ref());
    Ok(info)
}

#[cfg(not(all(desktop, not(debug_assertions))))]
async fn check_for_update(_app: &tauri::AppHandle, _manual: bool) -> Result<Option<updates::UpdateInfo>, String> {
    Err("Parker Dev doesn't update itself.".into())
}

/// The automatic checks: ~10 s after launch, then once a day while open.
#[cfg(all(desktop, not(debug_assertions)))]
fn schedule_update_checks(app: tauri::AppHandle) {
    use tauri::Manager;
    std::thread::spawn(move || {
        std::thread::sleep(updates::FIRST_CHECK);
        loop {
            let last = *app.state::<updates::LastCheck>().0.lock().unwrap();
            if load_settings().update_check && updates::check_due(last, std::time::SystemTime::now()) {
                if let Err(e) = tauri::async_runtime::block_on(check_for_update(&app, false)) {
                    eprintln!("update check: {e}");
                }
                *app.state::<updates::LastCheck>().0.lock().unwrap() = Some(std::time::SystemTime::now());
            }
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    });
}

fn update_blocked() -> Option<String> {
    std::env::current_exe().ok().and_then(|p| updates::blocked_reason(&p.to_string_lossy()))
}

#[tauri::command]
fn update_state(app: tauri::AppHandle) -> updates::UpdateState {
    updates::UpdateState {
        enabled: cfg!(all(desktop, not(debug_assertions))),
        current: app.package_info().version.to_string(),
        available: pending_info(&app),
        blocked: update_blocked(),
    }
}

/// Check for Updates…: always asks, and says what it found.
#[tauri::command]
async fn check_updates_now(app: tauri::AppHandle) -> Result<Option<updates::UpdateInfo>, String> {
    check_for_update(&app, true).await
}

/// Skip This Version: hidden until a newer one.
#[tauri::command]
fn skip_update(app: tauri::AppHandle, version: String) -> Result<(), String> {
    use tauri::Manager;
    let mut s = load_settings();
    s.update_skip = Some(version);
    write_settings(&s)?;
    if let Ok(mut p) = app.state::<updates::Pending>().0.lock() {
        *p = None;
    }
    announce_update(&app, None);
    Ok(())
}

#[tauri::command]
fn set_update_check(enabled: bool) -> Result<(), String> {
    let mut s = load_settings();
    s.update_check = enabled;
    write_settings(&s)
}

/// Update & Restart: only now is anything downloaded. The package is checked
/// against the public key, swapped in, and Parker restarts through the quit
/// path. Progress goes to every window as parker://update-progress.
#[tauri::command]
async fn install_update(app: tauri::AppHandle) -> Result<(), String> {
    #[cfg(all(desktop, not(debug_assertions)))]
    {
        use tauri::{Emitter, Manager};
        if let Some(why) = update_blocked() {
            return Err(why);
        }
        let update = app
            .state::<updates::Pending>()
            .0
            .lock()
            .map_err(|_| "update state poisoned".to_string())?
            .as_ref()
            .map(|p| p.update.clone())
            .ok_or("No update to install.")?;
        let mut got = 0usize;
        let progress = app.clone();
        update
            .download_and_install(
                move |chunk, total| {
                    got += chunk;
                    let _ = progress.emit("parker://update-progress", (got, total));
                },
                || {},
            )
            .await
            .map_err(|e| format!("The update couldn't be installed: {e}"))?;
        RESTART_AFTER_QUIT.store(true, std::sync::atomic::Ordering::SeqCst);
        request_quit(&app, false);
        Ok(())
    }
    #[cfg(not(all(desktop, not(debug_assertions))))]
    {
        let _ = app;
        Err("Parker Dev doesn't update itself.".into())
    }
}

/// The menus' item: show the update when there is one, otherwise check.
fn update_menu_clicked(app: &tauri::AppHandle) {
    use tauri::{Emitter, EventTarget};
    show_window(app);
    let target = windows::focus_target(app).map(|w| w.label().to_string()).unwrap_or_else(|| "main".into());
    if pending_info(app).is_some() {
        let _ = app.emit_to(EventTarget::labeled(&target), "parker://update-show", ());
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let result = check_for_update(&app, true).await;
        let payload = match result {
            Ok(Some(_)) => serde_json::json!({ "status": "available" }),
            Ok(None) => serde_json::json!({ "status": "none" }),
            Err(e) => serde_json::json!({ "status": "error", "message": e }),
        };
        let _ = app.emit_to(EventTarget::labeled(&target), "parker://update-result", payload);
    });
}

// ---- Menu-bar app wiring --------------------------------------------------

fn autostart_enabled(_app: &tauri::AppHandle) -> bool {
    #[cfg(desktop)]
    {
        use tauri_plugin_autostart::ManagerExt;
        return _app.autolaunch().is_enabled().unwrap_or(false);
    }
    #[cfg(not(desktop))]
    {
        false
    }
}

/// Make the window follow the user to whatever Space is active when it's
/// summoned, instead of yanking them back to the Space it was created on.
/// Sets NSWindowCollectionBehaviorMoveToActiveSpace on the underlying NSWindow.
#[cfg(target_os = "macos")]
fn follow_active_space<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    // NSWindowCollectionBehaviorMoveToActiveSpace = 1 << 1
    const MOVE_TO_ACTIVE_SPACE: usize = 1 << 1;
    if let Ok(ptr) = window.ns_window() {
        let ns_window = ptr as *mut AnyObject;
        if !ns_window.is_null() {
            unsafe {
                let _: () = msg_send![ns_window, setCollectionBehavior: MOVE_TO_ACTIVE_SPACE];
            }
        }
    }
}

/// Summon Parker: the window the user was last in comes to the front (shown
/// if hidden), and whatever the last dismiss hid comes back with it. Re-asserts
/// the "move to active Space" behavior right before showing so summon always
/// lands on the current desktop.
pub(crate) fn show_window(app: &tauri::AppHandle) {
    windows::summon(app);
}

/// Open (or focus) the standalone About window — a small, fixed-size window
/// loading the frontend with ?view=about.
fn show_about_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};
    if let Some(w) = app.get_webview_window("about") {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    // Pass the current theme so the About window matches the editor's look.
    let theme = current_theme().0;
    let url = format!("index.html?view=about&theme={theme}");
    // Secondary windows are sized in logical pixels, so a zoomed webview inside
    // a fixed frame would simply be cropped — the frame scales with it.
    let z = saved_zoom();
    #[allow(unused_mut)]
    let mut b = WebviewWindowBuilder::new(app, "about", WebviewUrl::App(url.into()))
        .title("About Parker")
        .inner_size(440.0 * z, 440.0 * z)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .center();
    #[cfg(target_os = "macos")]
    {
        b = b
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true);
    }
    if let Ok(w) = paint_before_load(b).build() {
        clear_webview_background(&w);
        let _ = w.set_zoom(z);
    }
}

/// Shows a window built hidden once its page has loaded. The page asks to be
/// shown on its first painted frame, but WebKit runs no frames for a window
/// that has never been on screen, so that request never came: the first click
/// on the gear opened nothing, and only the second — which finds the window
/// and shows it from here — did. By the load event the page's module has run
/// and put the theme on, so this is still no white flash.
fn reveal_when_loaded<R: tauri::Runtime>(
    w: tauri::WebviewWindow<R>,
    p: tauri::webview::PageLoadPayload<'_>,
) {
    if p.event() == tauri::webview::PageLoadEvent::Finished {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// "#rgb", "#rrggbb" or "#rrggbbaa" as a colour; None for anything else.
fn parse_hex_color(s: &str) -> Option<tauri::window::Color> {
    let h = s.strip_prefix('#')?;
    let byte = |i: usize, n: usize| u8::from_str_radix(h.get(i..i + n)?, 16).ok();
    match h.len() {
        3 => Some(tauri::window::Color(byte(0, 1)? * 17, byte(1, 1)? * 17, byte(2, 1)? * 17, 255)),
        6 => Some(tauri::window::Color(byte(0, 2)?, byte(2, 2)?, byte(4, 2)?, 255)),
        8 => Some(tauri::window::Color(byte(0, 2)?, byte(2, 2)?, byte(4, 2)?, byte(6, 2)?)),
        _ => None,
    }
}

/// The theme in force: its id and its editor background. Every window Rust
/// builds is born in it — the id in its URL, the colour under its page — so
/// none opens in another theme, or white, and then changes. The frontend
/// reports each change the moment it happens (set_theme); the session file,
/// saved a few seconds later, only seeds it at launch.
static THEME: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);

/// Parker Night's background: the theme a first launch opens in.
const DEFAULT_THEME_BG: &str = "#000000";

fn current_theme() -> (String, String) {
    if let Some(t) = THEME.lock().ok().and_then(|t| t.clone()) {
        return t;
    }
    let s = read_session();
    (
        s.theme.unwrap_or_default(),
        s.theme_bg.unwrap_or_else(|| DEFAULT_THEME_BG.to_string()),
    )
}

/// The theme changed (in any window): new windows are born in it, and the
/// ones already open take its colour under their pages.
#[tauri::command]
fn set_theme(app: tauri::AppHandle, id: String, bg: String) {
    use tauri::Manager;
    let color = parse_hex_color(&bg);
    if let Ok(mut t) = THEME.lock() {
        *t = Some((id, bg));
    }
    if let Some(c) = color {
        for w in app.webview_windows().values() {
            let _ = w.set_background_color(Some(c));
        }
    }
}

/// A window shown before its page has painted shows whatever is under the
/// page — WebKit's white, even in a dark theme. So the window takes the
/// theme's background, and the webview stops drawing its own over it (see
/// clear_webview_background): until the page paints, the window is already
/// the colour the page will be.
fn paint_before_load<R: tauri::Runtime, M: tauri::Manager<R>>(
    b: tauri::WebviewWindowBuilder<'_, R, M>,
) -> tauri::WebviewWindowBuilder<'_, R, M> {
    match parse_hex_color(&current_theme().1) {
        Some(c) => b.background_color(c),
        None => b,
    }
}

/// The webview half of paint_before_load: on macOS Tauri colours only the
/// window, and WKWebView keeps painting white on top until its page draws.
fn clear_webview_background<R: tauri::Runtime>(w: &tauri::WebviewWindow<R>) {
    #[cfg(target_os = "macos")]
    let _ = w.with_webview(|wv| unsafe {
        use objc2::msg_send;
        use objc2::runtime::AnyObject;
        use objc2_foundation::{NSNumber, NSString};
        let wk = wv.inner() as *mut AnyObject;
        if wk.is_null() {
            return;
        }
        let no = NSNumber::new_bool(false);
        let key = NSString::from_str("drawsBackground");
        let _: () = msg_send![wk, setValue: &*no, forKey: &*key];
    });
    #[cfg(not(target_os = "macos"))]
    let _ = w;
}

/// Open (or focus) the standalone Keyboard Shortcuts window.
fn show_help_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};
    if let Some(w) = app.get_webview_window("help") {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let theme = current_theme().0;
    let url = format!("index.html?view=help&theme={theme}");
    let z = saved_zoom();
    #[allow(unused_mut)]
    let mut b = WebviewWindowBuilder::new(app, "help", WebviewUrl::App(url.into()))
        .title("Keyboard Shortcuts")
        .inner_size(620.0 * z, 560.0 * z)
        .min_inner_size(460.0 * z, 420.0 * z)
        .maximizable(false)
        // Start hidden: the frontend applies the theme, then shows the window on
        // the first painted frame so it never flashes an unstyled (white) frame.
        .visible(false)
        .on_page_load(reveal_when_loaded)
        .center();
    #[cfg(target_os = "macos")]
    {
        b = b
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
            .traffic_light_position(tauri::LogicalPosition::new(16.0, 22.0));
    }
    if let Ok(w) = paint_before_load(b).build() {
        clear_webview_background(&w);
        let _ = w.set_zoom(z);
    }
}

/// Open (or focus) the Settings window: sections in a sidebar, like System
/// Settings. It reaches the rest of the app only through commands and the
/// events every window already follows (prefs, theme, zoom, notes-dir).
fn show_settings_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    show_settings_at(app, None);
}

/// A settings section id as the window knows them — anything else is dropped,
/// so the value can go into a URL and an event as it is.
fn settings_section(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_lowercase()))
}

/// Settings, opened on `section` when given (the preview's "Privacy
/// settings…" link opens it on Privacy & Security).
fn show_settings_at<R: tauri::Runtime>(app: &tauri::AppHandle<R>, section: Option<String>) {
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};
    let section = settings_section(section);
    if let Some(w) = app.get_webview_window("settings") {
        if let Some(sec) = &section {
            use tauri::{Emitter, EventTarget};
            let _ = app.emit_to(EventTarget::labeled("settings"), "parker://settings-section", sec);
        }
        // Coming back from hidden: tell it to read everything again.
        if !w.is_visible().unwrap_or(true) {
            use tauri::{Emitter, EventTarget};
            let _ = app.emit_to(EventTarget::labeled("settings"), "parker://settings-shown", ());
        }
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let theme = current_theme().0;
    let url = match &section {
        Some(sec) => format!("index.html?view=settings&theme={theme}&section={sec}"),
        None => format!("index.html?view=settings&theme={theme}"),
    };
    // Always at 100%: the zoom is the editor's, and a settings window that
    // grows with it would outgrow the screen for no reason.
    #[allow(unused_mut)]
    let mut b = WebviewWindowBuilder::new(app, "settings", WebviewUrl::App(url.into()))
        .title("Settings")
        .inner_size(760.0, 540.0)
        .min_inner_size(640.0, 440.0)
        .maximizable(false)
        // Hidden until the themed first frame has painted (see HelpWindow).
        .visible(false)
        .on_page_load(reveal_when_loaded)
        .center();
    #[cfg(target_os = "macos")]
    {
        b = b
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
            .traffic_light_position(tauri::LogicalPosition::new(16.0, 22.0));
    }
    if let Ok(w) = paint_before_load(b).build() {
        clear_webview_background(&w);
    }
}

/// ⌘, opens Settings, and pressed again with Settings in front, closes it.
fn toggle_settings_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("settings") {
        if w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false) {
            let _ = w.hide();
            windows::hide_app_if_bare(app);
            return;
        }
    }
    show_settings_window(app);
}

/// Command for the toolbar button and ⌘, inside an editor window, and for a
/// link that opens one section.
#[tauri::command]
fn open_settings(app: tauri::AppHandle, section: Option<String>) {
    show_settings_at(&app, section);
}

/// Command so the in-app (?) button can open the shortcuts window.
#[tauri::command]
fn open_help(app: tauri::AppHandle) {
    show_help_window(&app);
}

/// Toggle: if Parker is in front, hide every window; otherwise summon.
fn toggle_window(app: &tauri::AppHandle) {
    if windows::is_front(app) {
        windows::dismiss(app);
    } else {
        show_window(app);
    }
}

/// Ask every window to flush and then quit. If there's no window to flush
/// through, exit immediately.
///
/// `confirm` marks a quit the *user* asked for (⌘Q, the menu, the tray): the
/// window they are in puts up a confirmation first. Every other path — a quit
/// Parker itself decided on, or one the system imposes at logout/reboot —
/// flushes and goes, because there is nobody there to answer a dialog.
fn request_quit(app: &tauri::AppHandle, confirm: bool) {
    windows::request_quit(app, confirm);
}


#[cfg(desktop)]
fn build_menu(handle: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};
    use tauri::Manager;

    // "Check for Updates…", renamed "Update to Parker X.Y.Z…" when there is one.
    let check_updates = MenuItemBuilder::with_id("check_updates", CHECK_LABEL).build(handle)?;
    if handle.try_state::<UpdateMenus>().is_none() {
        handle.manage(UpdateMenus::default());
    }
    if let Ok(mut items) = handle.state::<UpdateMenus>().0.lock() {
        items.push(check_updates.clone());
    }

    // Custom Quit: routes through request_quit so the frontend confirms and
    // flushes first. ⌘Q is the macOS convention and Parker now answers to it —
    // the confirmation dialog is what keeps a stray press from costing you the
    // window you were mid-thought in.
    let quit = MenuItemBuilder::with_id("quit", "Quit Parker")
        .accelerator("CmdOrCtrl+Q")
        .build(handle)?;
    // Settings opens its own window (Cmd+, is the macOS convention).
    let settings = MenuItemBuilder::with_id("settings", "Settings…")
        .accelerator("CmdOrCtrl+,")
        .build(handle)?;
    // Our own About panel (with the beta disclaimer) instead of the OS default.
    let about = MenuItemBuilder::with_id("about", "About Parker").build(handle)?;
    // Keyboard shortcuts help overlay. ⌘? (⌘⇧/) is the Mac's key for help;
    // ⌘K, which this used to be, belongs to the editor now — it makes a link.
    let help = MenuItemBuilder::with_id("help", "Keyboard Shortcuts")
        .accelerator("CmdOrCtrl+Shift+/")
        .build(handle)?;

    let app_menu = SubmenuBuilder::new(handle, variant::TITLE)
        .item(&about)
        .item(&check_updates)
        .separator()
        .item(&settings)
        .item(&help)
        .separator()
        .hide()
        .hide_others()
        .separator()
        .item(&quit)
        .build()?;

    let edit_menu = SubmenuBuilder::new(handle, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;

    // A File menu with the one thing the webview can't do for itself: the
    // native open panel, for a file outside the notes folder. Nothing else
    // goes in here on purpose — no New, Close or Window items — so Cmd+T,
    // Cmd+W and Cmd+1..9 stay with the webview, which handles tabs itself.
    let open_file = MenuItemBuilder::with_id("open_file", "Open File…")
        .accelerator("CmdOrCtrl+Shift+O")
        .build(handle)?;
    // The note in front moves to a window of its own. The webview answers the
    // key itself; the item is where the shortcut is discovered.
    let pop_out = MenuItemBuilder::with_id("pop_out", "Open in New Window")
        .accelerator("CmdOrCtrl+Shift+N")
        .build(handle)?;
    let file_menu = SubmenuBuilder::new(handle, "File")
        .item(&open_file)
        .separator()
        .item(&pop_out)
        .build()?;

    MenuBuilder::new(handle)
        .items(&[&app_menu, &file_menu, &edit_menu])
        .build()
}

#[cfg(desktop)]
fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show = MenuItemBuilder::with_id("tray_show", "Show Parker").build(app)?;
    let settings = MenuItemBuilder::with_id("tray_settings", "Settings…").build(app)?;
    let about = MenuItemBuilder::with_id("tray_about", "About Parker").build(app)?;
    let update = MenuItemBuilder::with_id("tray_update", CHECK_LABEL).build(app)?;
    {
        use tauri::Manager;
        if app.try_state::<UpdateMenus>().is_none() {
            app.manage(UpdateMenus::default());
        }
        if let Ok(mut items) = app.state::<UpdateMenus>().0.lock() {
            items.push(update.clone());
        }
    }
    let quit = MenuItemBuilder::with_id("tray_quit", "Quit Parker").build(app)?;
    let menu = MenuBuilder::new(app)
        .items(&[&show, &settings, &about, &update])
        .separator()
        .item(&quit)
        .build()?;

    // Monochrome "pk" template glyph — macOS recolors it for the light/dark
    // menu bar automatically. Embedded at compile time.
    let icon = tauri::image::Image::from_bytes(include_bytes!(
        "../icons/menubar-template.png"
    ))?;

    TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .icon_as_template(true)
        .tooltip(variant::TITLE)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray_show" => show_window(app),
            "tray_settings" => show_settings_window(app),
            "tray_about" => show_about_window(app),
            "tray_update" => update_menu_clicked(app),
            "tray_quit" => request_quit(app, true),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// Holds the notes-folder watcher in mutable Tauri state — a `notify` watcher
/// stops firing the moment it's dropped, so we keep it alive here and swap it
/// when the notes folder changes.
#[cfg(desktop)]
struct NotesWatcher(std::sync::Mutex<Option<notify::RecommendedWatcher>>);

/// Build a watcher over the *current* notes folder, subfolders included, that
/// emits `parker://note-changed` with the note's relative name on
/// create/modify/remove.
#[cfg(desktop)]
fn build_notes_watcher(app: &tauri::AppHandle) -> Option<notify::RecommendedWatcher> {
    use notify::{EventKind, RecursiveMode, Watcher};
    use tauri::Emitter;

    let handle = app.clone();
    let mut watcher = match notify::recommended_watcher(
        move |res: notify::Result<notify::Event>| {
            // The OS dropped events (FSEvents' "must scan subdirs", a full
            // queue) or the watcher erred: some change may have gone unheard.
            // Every window checks its open notes against the disk instead of
            // trusting that nothing happened.
            let event = match res {
                Ok(event) if !event.need_rescan() => event,
                _ => {
                    let _ = handle.emit("parker://notes-rescan", ());
                    return;
                }
            };
            if !matches!(
                event.kind,
                EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
            ) {
                return;
            }
            for path in event.paths {
                // The relative name, or nothing: our own autosave temp files
                // and dotfiles would fire 2-4 spurious emissions per save.
                if let Some(name) = note_name_of(&path) {
                    let _ = handle.emit("parker://note-changed", name);
                }
            }
        },
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("notes watcher: init failed: {e}");
            return None;
        }
    };
    if let Err(e) = watcher.watch(&notes_dir(), RecursiveMode::Recursive) {
        eprintln!("notes watcher: watch failed: {e}");
        return None;
    }
    Some(watcher)
}

/// (Re)point the notes watcher at the current folder. Called at startup and
/// again whenever the user changes the notes folder — dropping the previous
/// watcher stops it, so we never keep watching a stale directory.
#[cfg(desktop)]
fn rewatch_notes(app: &tauri::AppHandle) {
    use tauri::Manager;
    let fresh = build_notes_watcher(app);
    match app.try_state::<NotesWatcher>() {
        Some(state) => {
            if let Ok(mut slot) = state.0.lock() {
                *slot = fresh; // old watcher dropped here → stops watching
            }
        }
        None => {
            app.manage(NotesWatcher(std::sync::Mutex::new(fresh)));
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    // One Parker at a time, and first among the plugins so a second copy
    // leaves before it builds anything. The login item runs the binary
    // directly, which LaunchServices doesn't count as Parker running: a Dock
    // click or a restored session then started another, and two copies both
    // answering ⌃⌥P meant one hid while the other came forward. A second
    // launch now just summons the first.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        show_window(app);
    }));
    let builder = builder
        .plugin(tauri_plugin_opener::init())
        // Files opened from outside the notes folder (Finder, Open…). Managed
        // here rather than in setup: on macOS a double-clicked file arrives
        // as an Opened event while the app is still launching, before setup
        // has run, and looking the state up then must not find it missing.
        .manage(external::ExternalState::default())
        .manage(windows::WindowState::default())
        .manage(updates::Pending::default())
        .manage(updates::LastCheck::default());
    // The updater plugin only in release builds: Parker Dev never replaces
    // itself with a release.
    #[cfg(not(debug_assertions))]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(
            // Only our own accelerator is ever registered, so any Pressed event is ours.
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    use tauri_plugin_global_shortcut::ShortcutState;
                    if event.state() == ShortcutState::Pressed {
                        toggle_window(app);
                    }
                })
                .build(),
        )
        .menu(|handle| build_menu(handle));

    builder
        .setup(|app| {
            ensure_default_notes_dir();
            // The preview's local images come from the notes folder only.
            // Not on a first run: nothing may touch ~/Documents before the
            // welcome screen has said why (finish_first_run does it then).
            if !first_run() {
                allow_images(app.handle(), &notes_dir());
            }
            // Build the main window in code (not via config) so we can center
            // the macOS traffic lights inside our 40px custom title bar. The
            // same factory builds the note windows — windows.rs.
            // Born in the saved theme, so its first frame is already that
            // colour rather than the default's until the session is read.
            let theme = current_theme().0;
            windows::build_editor_window(
                app.handle(),
                "main",
                tauri::WebviewUrl::App(format!("index.html?theme={theme}").into()),
                (900.0, 700.0),
                None,
            )?;

            #[cfg(desktop)]
            {
                // Regular activation: Parker shows in the Dock and Cmd-Tab.
                #[cfg(target_os = "macos")]
                app.set_activation_policy(tauri::ActivationPolicy::Regular);

                build_tray(app.handle())?;

                // Register the summon/dismiss shortcut (from settings, or the
                // ⌃⌥P default) — it toggles Parker from anywhere.
                use std::str::FromStr;
                use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut};
                let sc = Shortcut::from_str(&current_shortcut()).unwrap_or_else(|_| {
                    Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyP)
                });
                app.global_shortcut().register(sc)?;

                // Watch the notes folder: when a file changes on disk (git
                // pull, another machine/editor), tell the frontend so it can
                // reload the open tab instead of letting autosave clobber it.
                // A first run has no folder yet: finish_first_run starts it.
                if !first_run() {
                    rewatch_notes(app.handle());
                }

                // One perf sample a minute into perf.jsonl, so slow memory
                // growth is diagnosable after the fact (⌘⇧D shows it live).
                monitor::start_sampler();

                // Updates: the plugin only exists in release builds, so
                // Parker Dev never replaces itself with a release.
                #[cfg(not(debug_assertions))]
                schedule_update_checks(app.handle().clone());

                // The note windows of the last session, above the main one.
                windows::restore(app.handle(), &read_session().windows);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            use tauri::Manager;
            // Closing Settings hides it: wry leaks a destroyed webview (see
            // windows.rs), so the window is made once and kept.
            if window.label() == "settings" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                    windows::hide_app_if_bare(window.app_handle());
                }
                return;
            }
            // About and Keyboard Shortcuts close for real; if one was the last
            // window, the app goes too.
            if matches!(window.label(), "about" | "help") {
                if let tauri::WindowEvent::CloseRequested { .. } = event {
                    windows::hide_app_if_bare_but(window.app_handle(), window.label());
                }
                return;
            }
            windows::on_window_event(window.app_handle(), window.label(), event);
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            // Real quit — flush on the frontend, then exit.
            "quit" => request_quit(app, true),
            "settings" => toggle_settings_window(app),
            "about" => show_about_window(app),
            "check_updates" => update_menu_clicked(app),
            "help" => show_help_window(app),
            #[cfg(desktop)]
            "open_file" => external::open_dialog(app),
            "pop_out" => {
                use tauri::{Emitter, EventTarget};
                if let Some(w) = windows::focus_target(app) {
                    let _ = app.emit_to(EventTarget::labeled(w.label()), "parker://pop-out", ());
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            notes_dir_path,
            home_dir_path,
            list_notes,
            list_folders,
            search_notes,
            read_note,
            write_note,
            delete_note,
            create_note_with,
            rename_note,
            load_session,
            save_session,
            log_change,
            get_settings,
            set_shortcut,
            set_autostart,
            set_git_auto_sync,
            set_git_sync_interval,
            set_zoom,
            set_editor_prefs,
            set_preview_sync,
            set_preview_images,
            note_links,
            is_first_run,
            inspect_folder,
            icloud_state,
            look_for_notes,
            open_system_settings,
            finish_first_run,
            update_state,
            check_updates_now,
            skip_update,
            set_update_check,
            install_update,
            open_help,
            open_settings,
            set_theme,
            agents::agents_info,
            agents::install_claude_code_skill,
            agents::reveal_claude_code_skill,
            agents::save_skill_zip,
            agents::create_starter_readme,
            git_status,
            git_commit,
            git_push,
            git_log,
            pick_notes_dir,
            set_notes_dir,
            quit,
            monitor::perf_stats,
            monitor::perf_log_path,
            external::read_file,
            external::write_file,
            external::close_file,
            external::take_opened_files,
            external::reveal_file,
            windows::open_note_window,
            windows::set_note_window_note,
            windows::set_window_on_top,
            windows::focus_note,
            windows::dock_note,
            windows::new_note_in_main,
            statusbar::copy_text,
            statusbar::double_click_ms,
            statusbar::reveal_note,
            windows::close_note_window,
            windows::main_window_closed,
            windows::pointer_outside_window,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, _event| {
            // Clicking the Dock icon (now that we're a Regular app) re-summons
            // the window even after the red button hid it back to the tray.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = &_event {
                show_window(_app);
            }
            // A file double-clicked in the Finder, dropped on the Dock icon,
            // or handed over by `open -a Parker`. Arrives as file:// URLs, on a
            // cold launch possibly before the webview is up — external queues
            // them for it.
            #[cfg(desktop)]
            if let tauri::RunEvent::Opened { urls } = &_event {
                let paths: Vec<PathBuf> =
                    urls.iter().filter_map(|u| u.to_file_path().ok()).collect();
                external::queue_open(_app, paths);
            }
        });
}

// ---- Tests ----------------------------------------------------------------
// Everything covered here is pure: names in, decision out; git's stdout in,
// parsed rows out. The commands themselves aren't tested — they need a running
// app and a real notes folder — so the rule is that anything worth being sure
// about lives in a function that takes its input as an argument.

#[cfg(test)]
mod tests {
    // Git may never hold the app up (Onda 4): a command past its limit is
    // killed and reported, and one that finishes brings all its output back.
    #[test]
    fn a_command_past_its_limit_is_stopped() {
        let mut c = std::process::Command::new("sleep");
        c.arg("5");
        let t = std::time::Instant::now();
        let r = super::run_with_timeout(c, std::time::Duration::from_millis(200));
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
        assert!(r.unwrap_err().contains("was stopped"));
    }

    #[test]
    fn a_command_within_its_limit_brings_all_its_output() {
        let mut c = std::process::Command::new("sh");
        // More than a pipe buffer on stdout, plus a line on stderr.
        c.args(["-c", "yes parker | head -c 200000; echo oops >&2; exit 3"]);
        let o = super::run_with_timeout(c, std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(o.stdout.len(), 200000);
        assert_eq!(String::from_utf8_lossy(&o.stderr).trim(), "oops");
        assert_eq!(o.status.code(), Some(3));
    }

    #[test]
    fn git_can_never_stop_to_ask() {
        let dir = std::env::temp_dir();
        let env = |args: &[&str]| -> std::collections::HashMap<String, Option<String>> {
            super::git_command(&dir, args)
                .get_envs()
                .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned())))
                .collect()
        };
        let push = env(&["push"]);
        assert_eq!(push["GIT_TERMINAL_PROMPT"].as_deref(), Some("0"));
        assert!(push["GIT_SSH_COMMAND"].as_deref().unwrap().ends_with("-o BatchMode=yes"));
        // Local commands don't touch ssh, so they don't pay for reading its config.
        let status = env(&["status"]);
        assert_eq!(status["GIT_TERMINAL_PROMPT"].as_deref(), Some("0"));
        assert!(!status.contains_key("GIT_SSH_COMMAND"));
    }

    #[test]
    fn a_remote_is_shortened_for_the_screen() {
        assert_eq!(super::short_remote("git@github.com:owner/repo.git"), "github.com/owner/repo");
        assert_eq!(super::short_remote("https://github.com/owner/repo.git"), "github.com/owner/repo");
        assert_eq!(super::short_remote("ssh://user@host/me/notes"), "host/me/notes");
        assert_eq!(super::short_remote("https://user@host.example.com/me/notes.git"), "host.example.com/me/notes");
    }

    #[test]
    fn a_settings_section_is_a_short_lowercase_word() {
        let s = |v: &str| super::settings_section(Some(v.to_string()));
        assert_eq!(s("privacy"), Some("privacy".to_string()));
        assert_eq!(s(""), None);
        assert_eq!(s("Privacy"), None);
        assert_eq!(s("a&b=c"), None);
        assert_eq!(s(&"x".repeat(40)), None);
        assert_eq!(super::settings_section(None), None);
    }

    #[test]
    fn a_theme_background_is_read_from_hex() {
        use tauri::window::Color;
        let c = |s| super::parse_hex_color(s).map(|Color(r, g, b, a)| (r, g, b, a));
        assert_eq!(c("#0b0a14"), Some((0x0b, 0x0a, 0x14, 255)));
        assert_eq!(c("#fff"), Some((255, 255, 255, 255)));
        assert_eq!(c("#00000080"), Some((0, 0, 0, 0x80)));
        assert_eq!(c("0b0a14"), None);
        assert_eq!(c("#12345"), None);
        assert_eq!(c("#zzzzzz"), None);
        assert_eq!(c("rgb(0,0,0)"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_dataless_bit_is_read_from_st_flags() {
        assert!(super::dataless_flag(0x4000_0000));
        assert!(super::dataless_flag(0x4000_0060)); // an evicted file in ~/Documents, as found
        assert!(!super::dataless_flag(0));
        assert!(!super::dataless_flag(0x0000_0020));
    }

    #[test]
    fn an_ordinary_file_is_not_dataless() {
        let p = std::env::temp_dir().join(format!("parker-dataless-{}.md", std::process::id()));
        std::fs::write(&p, "here").unwrap();
        assert!(!super::is_dataless(&p));
        assert!(!super::is_dataless(&p.with_extension("missing")));
        let _ = std::fs::remove_file(&p);
    }

    use super::*;

    // ---- New notes in folders ----------------------------------------------

    #[test]
    fn a_folder_prefix_is_normalised_and_held_to_the_note_name_rules() {
        assert_eq!(folder_prefix(None).unwrap(), "");
        assert_eq!(folder_prefix(Some("")).unwrap(), "");
        assert_eq!(folder_prefix(Some("cos")).unwrap(), "cos/");
        assert_eq!(folder_prefix(Some("cos/desks/")).unwrap(), "cos/desks/");
        assert_eq!(folder_prefix(Some("/cos/")).unwrap(), "cos/");
        assert!(folder_prefix(Some("../x")).is_err());
        assert!(folder_prefix(Some(".git")).is_err());
        assert!(folder_prefix(Some("a//b")).is_err());
    }

    #[test]
    fn folders_are_walked_at_any_depth_and_the_empty_ones_count() {
        let root = std::env::temp_dir().join(format!("parker-folders-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("cos/desks")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::write(root.join("cos/a.md"), "").unwrap();
        let got = walk_folders(&root);
        assert_eq!(got, vec!["cos", "cos/desks", "empty"]);
        let _ = fs::remove_dir_all(&root);
    }

    // ---- Writing ------------------------------------------------------------

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("parker-write-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // ---- Data torture (Onda 4) ----------------------------------------------
    // Robustness, not attack: what the files Parker keeps and edits can look
    // like after a crash, a sync, a downgrade or another program.

    #[test]
    fn a_note_that_isnt_utf8_fails_to_read_and_is_never_written() {
        // The frontend opens no tab for a note it can't read, so nothing
        // exists that could autosave over it; the read is what has to fail.
        let dir = scratch("latin1");
        let p = dir.join("old.md");
        fs::write(&p, b"caf\xe9 cr\xe8me").unwrap();
        assert!(fs::read_to_string(&p).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"caf\xe9 cr\xe8me");
    }

    #[test]
    fn a_broken_settings_file_is_kept_aside_not_overwritten() {
        let dir = scratch("broken-json");
        let p = dir.join("settings.json");
        fs::write(&p, r#"{"notes_dir": "/Volumes/Work/Notes", "zoom": 1.2"#).unwrap(); // cut short
        let s: super::Settings = super::read_json_or_keep(&p);
        assert_eq!(s.notes_dir, None, "the defaults, for now");
        assert!(!p.exists());
        assert!(fs::read_to_string(dir.join("settings.json.broken")).unwrap().contains("/Volumes/Work/Notes"));
    }

    #[test]
    fn settings_from_a_newer_parker_still_load() {
        let dir = scratch("future-json");
        let p = dir.join("settings.json");
        fs::write(&p, r#"{"notes_dir":"/n","zoom":1.1,"updates_channel":"beta","panels":{"tasks":true}}"#).unwrap();
        let s: super::Settings = super::read_json_or_keep(&p);
        assert_eq!(s.notes_dir.as_deref(), Some("/n"));
        assert_eq!(s.zoom, 1.1);
        assert!(p.exists(), "nothing wrong with it: left where it is");
        // A missing file is the defaults, silently.
        let none: super::Session = super::read_json_or_keep(&dir.join("absent.json"));
        assert!(none.open.is_empty());
    }

    #[test]
    fn a_failed_write_leaves_the_note_and_no_temp_file() {
        let dir = scratch("failed-write");
        // A folder where the note should be: the rename over it fails, as a
        // full disk or a locked file would make it.
        let p = dir.join("note.md");
        fs::create_dir_all(p.join("inside")).unwrap();
        assert!(super::atomic_write(&p, "text").is_err());
        assert!(p.join("inside").is_dir());
        assert!(!dir.join("note.md.parker-tmp").exists());
    }

    #[test]
    fn a_save_never_recreates_a_notes_folder_that_went_away() {
        let dir = scratch("gone-root");
        let root = dir.join("Volumes/Work/Notes");
        let r = super::make_parent_within(&root, &root.join("trips/lisbon.md"));
        assert!(r.unwrap_err().contains("isn't there"));
        assert!(!root.exists(), "no empty stand-in folder was made");
        // With the folder there, a subfolder for the note is made as before.
        fs::create_dir_all(&root).unwrap();
        super::make_parent_within(&root, &root.join("trips/lisbon.md")).unwrap();
        assert!(root.join("trips").is_dir());
    }

    #[test]
    fn a_huge_note_saves_and_searches() {
        let dir = scratch("huge");
        let p = dir.join("huge.md");
        // One 5 MB line with the word near its end, and 20 MB overall.
        let mut text = "x".repeat(5_000_000);
        text.push_str(" needle in the haystack ");
        text.push_str(&"\nfiller line of text".repeat(750_000));
        let t = std::time::Instant::now();
        super::atomic_write(&p, &text).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().len() as usize, text.len());
        let line = text.lines().next().unwrap();
        let snip = super::snippet_of(line, "needle").unwrap();
        assert!(snip.contains("needle"), "{snip}");
        assert!(snip.chars().count() <= 142);
        assert!(snip.starts_with('…'));
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn a_short_line_is_its_own_snippet() {
        assert_eq!(super::snippet_of("  Buy oat milk  ", "oat").as_deref(), Some("Buy oat milk"));
        assert_eq!(super::snippet_of("nothing here", "oat"), None);
        let long = format!("{}Needle{}", "a".repeat(30), "b".repeat(300));
        let s = super::snippet_of(&long, "needle").unwrap();
        assert!(s.starts_with("aaaa") && s.contains("Needle") && s.ends_with('…'));
    }

    #[test]
    fn a_stale_git_lock_fails_fast_and_says_why() {
        let dir = scratch("index-lock");
        let git = |args: &[&str]| super::run_with_timeout(super::git_command(&dir, args), std::time::Duration::from_secs(20));
        if git(&["init", "-q"]).map(|o| !o.status.success()).unwrap_or(true) {
            return; // no git on this machine
        }
        let _ = git(&["config", "user.email", "t@example.com"]);
        let _ = git(&["config", "user.name", "t"]);
        fs::write(dir.join("a.md"), "a").unwrap();
        fs::write(dir.join(".git/index.lock"), "").unwrap(); // a git that died
        let t = std::time::Instant::now();
        let o = git(&["add", "-A"]).unwrap();
        assert!(!o.status.success());
        assert!(String::from_utf8_lossy(&o.stderr).contains("index.lock"));
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    // ---- Symlinked notes (Onda 4 c) -------------------------------------------
    // A note can be a link to a file elsewhere (~/Dropbox/work.md). Saving
    // must reach that file; renaming and trashing act on the link.

    #[cfg(unix)]
    #[test]
    fn a_save_goes_through_the_link_to_the_real_file() {
        let dir = scratch("link-write");
        let real = dir.join("elsewhere.md");
        fs::write(&real, "old").unwrap();
        let link = dir.join("note.md");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        super::atomic_write(&link, "new").unwrap();
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link is still a link");
        assert!(!dir.join("elsewhere.md.parker-tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_is_listed_and_says_where_it_points() {
        let dir = scratch("link-list");
        let notes = dir.join("notes");
        fs::create_dir_all(&notes).unwrap();
        let real = dir.join("real.md");
        fs::write(&real, "x").unwrap();
        std::os::unix::fs::symlink(&real, notes.join("work.md")).unwrap();
        // A link to nothing, and a link to a folder, are not notes.
        std::os::unix::fs::symlink(dir.join("gone.md"), notes.join("broken.md")).unwrap();
        std::os::unix::fs::symlink(&dir, notes.join("loop")).unwrap();
        let names: Vec<String> = super::walk_notes(&notes).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["work.md".to_string()]);
        assert_eq!(super::link_target(&notes.join("work.md")), Some(real.canonicalize().unwrap()));
        assert_eq!(super::link_target(&real), None);
        assert_eq!(super::link_target(&notes.join("broken.md")), None);
    }

    #[cfg(unix)]
    #[test]
    fn renaming_a_link_renames_the_link_and_keeps_it_pointing_home() {
        let dir = scratch("link-move");
        fs::create_dir_all(dir.join("notes/sub")).unwrap();
        fs::write(dir.join("real.md"), "x").unwrap();
        // Relative, as `ln -s ../real.md` makes it.
        std::os::unix::fs::symlink("../real.md", dir.join("notes/a.md")).unwrap();
        // Same folder: still the same relative link.
        super::move_note(&dir.join("notes/a.md"), &dir.join("notes/b.md")).unwrap();
        assert_eq!(fs::read_link(dir.join("notes/b.md")).unwrap(), PathBuf::from("../real.md"));
        // Another folder: "../real.md" would point elsewhere, so it is remade absolute.
        super::move_note(&dir.join("notes/b.md"), &dir.join("notes/sub/b.md")).unwrap();
        assert_eq!(fs::read_to_string(dir.join("notes/sub/b.md")).unwrap(), "x");
        assert!(fs::read_link(dir.join("notes/sub/b.md")).unwrap().is_absolute());
        assert!(!dir.join("notes/b.md").exists());
        assert!(dir.join("real.md").exists(), "the real file keeps its name");
    }

    // ---- A save that won't write over somebody else ---------------------------

    fn exp(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_save_writes_when_the_file_is_as_parker_last_saw_it() {
        let dir = scratch("guard-ok");
        let f = dir.join("n.md");
        fs::write(&f, "old").unwrap();
        assert_eq!(guarded_write(&f, "new", Some(&exp(&["old"]))).unwrap(), WriteOutcome::Written);
        assert_eq!(fs::read_to_string(&f).unwrap(), "new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_never_writes_over_a_change_parker_did_not_hear_of() {
        let dir = scratch("guard-changed");
        let f = dir.join("n.md");
        fs::write(&f, "theirs").unwrap();
        assert_eq!(
            guarded_write(&f, "mine", Some(&exp(&["old", "my last save"]))).unwrap(),
            WriteOutcome::Changed { disk: "theirs".into() }
        );
        assert_eq!(fs::read_to_string(&f).unwrap(), "theirs", "their edit survives");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_accepts_parkers_own_last_write_as_the_baseline() {
        // The baseline in the editor can lag Parker's own write by a render;
        // that write is not somebody else's.
        let dir = scratch("guard-own");
        let f = dir.join("n.md");
        fs::write(&f, "my last save").unwrap();
        assert_eq!(guarded_write(&f, "more", Some(&exp(&["old", "my last save"]))).unwrap(), WriteOutcome::Written);
        assert_eq!(fs::read_to_string(&f).unwrap(), "more");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_of_what_the_file_already_holds_is_saved() {
        let dir = scratch("guard-same");
        let f = dir.join("n.md");
        fs::write(&f, "same").unwrap();
        assert_eq!(guarded_write(&f, "same", Some(&exp(&["old"]))).unwrap(), WriteOutcome::Written);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_does_not_bring_back_a_file_that_is_gone() {
        let dir = scratch("guard-missing");
        let f = dir.join("n.md");
        assert_eq!(guarded_write(&f, "x", Some(&exp(&["old"]))).unwrap(), WriteOutcome::Missing);
        assert!(!f.exists());
        // Unguarded, it writes: the caller asked for no comparison.
        assert_eq!(guarded_write(&f, "x", None).unwrap(), WriteOutcome::Written);
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- A new note's file ---------------------------------------------------

    fn names_in(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    #[test]
    fn a_new_note_is_born_with_its_text_and_no_temp_beside_it() {
        let dir = scratch("create-text");
        let name = create_exclusive(&dir, "", "md", "hello").unwrap();
        assert_eq!(name, "Untitled-1.md");
        assert_eq!(fs::read_to_string(dir.join(&name)).unwrap(), "hello");
        assert_eq!(names_in(&dir), vec!["Untitled-1.md"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_note_never_writes_over_one_that_is_there() {
        let dir = scratch("create-taken");
        fs::write(dir.join("Untitled-1.md"), "mine").unwrap();
        fs::write(dir.join("Untitled-2.md"), "").unwrap();
        let name = create_exclusive(&dir, "", "md", "new").unwrap();
        assert_eq!(name, "Untitled-3.md");
        assert_eq!(fs::read_to_string(dir.join("Untitled-1.md")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(dir.join("Untitled-2.md")).unwrap(), "");
        assert_eq!(fs::read_to_string(dir.join("Untitled-3.md")).unwrap(), "new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_note_lands_in_its_folder_made_on_the_way() {
        let dir = scratch("create-folder");
        let name = create_exclusive(&dir, "cos/desks/", "txt", "x").unwrap();
        assert_eq!(name, "cos/desks/Untitled-1.txt");
        assert_eq!(fs::read_to_string(dir.join(&name)).unwrap(), "x");
        assert_eq!(names_in(&dir.join("cos/desks")), vec!["Untitled-1.txt"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_notes_made_at_once_get_names_of_their_own() {
        let dir = scratch("create-race");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let d = dir.clone();
                std::thread::spawn(move || create_exclusive(&d, "", "md", &format!("note {i}")).unwrap())
            })
            .collect();
        let mut names: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 8);
        let mut texts: Vec<String> = names.iter().map(|n| fs::read_to_string(dir.join(n)).unwrap()).collect();
        texts.sort();
        assert_eq!(texts, (0..8).map(|i| format!("note {i}")).collect::<Vec<_>>());
        assert_eq!(names_in(&dir).len(), 8, "no temp file left behind");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_replaces_the_content_and_leaves_no_temp_behind() {
        let dir = scratch("content");
        let f = dir.join("n.md");
        fs::write(&f, "old").unwrap();
        atomic_write(&f, "new").unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "new");
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("n.md")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_creates_a_file_that_was_not_there() {
        let dir = scratch("create");
        let f = dir.join("fresh.md");
        atomic_write(&f, "hello").unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "hello");
        let _ = fs::remove_dir_all(&dir);
    }

    // The rename swaps in a new inode; a file from outside the notes folder
    // may have been given mode bits on purpose, and a save must keep them.
    #[test]
    fn atomic_write_keeps_the_permissions_of_the_file_it_replaces() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("mode");
        let f = dir.join("private.md");
        fs::write(&f, "secret").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        atomic_write(&f, "still secret").unwrap();
        let mode = fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mode changed to {mode:o}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_path_tells_extensions_apart() {
        let a = temp_path(&PathBuf::from("/x/notes.md"));
        let b = temp_path(&PathBuf::from("/x/notes.txt"));
        assert_ne!(a, b);
        assert!(a.to_string_lossy().ends_with("notes.md.parker-tmp"));
        assert!(!is_listed_note(a.file_name().unwrap().to_str().unwrap()));
    }

    // ---- Walking the folder ------------------------------------------------

    #[test]
    fn walk_finds_notes_at_any_depth_and_skips_dot_folders_and_temp_files() {
        let dir = scratch("walk");
        fs::write(dir.join("top.md"), "").unwrap();
        fs::create_dir_all(dir.join("backlogs/deeper")).unwrap();
        fs::write(dir.join("backlogs/parker.md"), "").unwrap();
        fs::write(dir.join("backlogs/deeper/x.txt"), "").unwrap();
        fs::write(dir.join("backlogs/note.md.parker-tmp"), "").unwrap();
        fs::create_dir_all(dir.join(".git/refs")).unwrap();
        fs::write(dir.join(".git/HEAD"), "").unwrap();
        fs::write(dir.join(".DS_Store"), "").unwrap();
        let mut names: Vec<String> = walk_notes(&dir).into_iter().map(|(n, _)| n).collect();
        names.sort();
        assert_eq!(names, vec!["backlogs/deeper/x.txt", "backlogs/parker.md", "top.md"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_does_not_follow_a_symlinked_folder() {
        let dir = scratch("walk-link");
        let outside = scratch("walk-outside");
        fs::write(outside.join("secret.md"), "").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        fs::write(dir.join("mine.md"), "").unwrap();
        let names: Vec<String> = walk_notes(&dir).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["mine.md"]);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    // ---- Settings & session ----------------------------------------------

    // The black-window bug: a derived Default gave zoom 0.0, load_settings()
    // falls back to Default on every first launch, and scaling a webview by
    // zero paints nothing.
    #[test]
    fn default_settings_do_not_zoom_to_nothing() {
        assert_eq!(Settings::default().zoom, 1.0);
    }

    #[test]
    fn a_settings_file_without_zoom_still_means_100_percent() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.zoom, 1.0);
    }

    #[test]
    fn nonsense_zooms_fall_back_to_no_zoom() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 99.0, 0.49, 3.01] {
            assert_eq!(clamp_zoom(bad), 1.0, "{bad} should have fallen back");
        }
    }

    #[test]
    fn usable_zooms_are_kept_as_they_are() {
        for ok in [ZOOM_MIN, 0.9, 1.0, 1.5, ZOOM_MAX] {
            assert_eq!(clamp_zoom(ok), ok);
        }
    }

    #[test]
    fn settings_survive_a_round_trip_through_the_file_format() {
        let s = Settings {
            notes_dir: Some("/notes".into()),
            shortcut: Some("Ctrl+Alt+K".into()),
            git_auto_sync: true,
            git_sync_interval: 15,
            zoom: 1.25,
            editor_gutter: true,
            editor_wrap: false,
            editor_ligatures: true,
            editor_width: 80,
            preview_sync: false,
            preview_images: "all".into(),
            update_check: false,
            update_skip: Some("1.5.1".into()),
        };
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.notes_dir, s.notes_dir);
        assert_eq!(back.shortcut, s.shortcut);
        assert_eq!(back.git_auto_sync, s.git_auto_sync);
        assert_eq!(back.git_sync_interval, s.git_sync_interval);
        assert_eq!(back.zoom, s.zoom);
        assert_eq!(back.editor_gutter, s.editor_gutter);
        assert_eq!(back.editor_wrap, s.editor_wrap);
        assert_eq!(back.editor_ligatures, s.editor_ligatures);
        assert_eq!(back.editor_width, s.editor_width);
        assert_eq!(back.preview_sync, s.preview_sync);
        assert_eq!(back.preview_images, s.preview_images);
        assert_eq!(back.update_check, s.update_check);
        assert_eq!(back.update_skip, s.update_skip);
    }

    // Updates arrived with Onda 6: a settings file without the keys checks
    // automatically and has skipped nothing.
    #[test]
    fn updates_are_checked_unless_turned_off() {
        let s: Settings = serde_json::from_str(r#"{"zoom":1.0}"#).unwrap();
        assert!(s.update_check);
        assert_eq!(s.update_skip, None);
    }

    // Images arrived in the privacy round (25/09); since 27/09 a settings file
    // without the key loads none, and an unknown value is read as none too.
    #[test]
    fn images_are_off_unless_chosen() {
        let s: Settings = serde_json::from_str(r#"{"zoom":1.0}"#).unwrap();
        assert_eq!(s.preview_images, "none");
        assert_eq!(super::image_mode("local"), "local");
        assert_eq!(super::image_mode("all"), "all");
        assert_eq!(super::image_mode("everything"), "none");
        assert_eq!(super::image_mode(""), "none");
    }

    // The preview toggle arrived after 1.2.1; a settings file without it means
    // the preview follows the editor, as it will for everyone by default.
    #[test]
    fn a_settings_file_without_preview_sync_follows_the_editor() {
        let s: Settings = serde_json::from_str(r#"{"zoom":1.0}"#).unwrap();
        assert!(s.preview_sync);
        let off: Settings = serde_json::from_str(r#"{"preview_sync":false}"#).unwrap();
        assert!(!off.preview_sync);
    }

    // The editor toggles arrived in 1.0.2. A settings file from before then has
    // none of them, and must come up the way the editor always did: gutter
    // off, wrapping ON, ligatures off. Wrapping is the one that would flip if
    // it took bool's default.
    #[test]
    fn a_settings_file_without_editor_toggles_keeps_wrapping_on() {
        let s: Settings = serde_json::from_str(r#"{"zoom":1.0}"#).unwrap();
        assert!(!s.editor_gutter);
        assert!(s.editor_wrap);
        assert!(!s.editor_ligatures);
        // and an explicit off stays off
        let off: Settings = serde_json::from_str(r#"{"editor_wrap":false}"#).unwrap();
        assert!(!off.editor_wrap);
    }

    // The measure arrived in 1.1.1. A file without it keeps a measure close
    // to the 900px cap the CSS used to apply, not the full window — and an
    // explicit 0 (the window's width) stays 0, since u32's default is also 0
    // and the two must not be confused.
    #[test]
    fn a_settings_file_without_a_measure_keeps_one_near_the_old_cap() {
        let s: Settings = serde_json::from_str(r#"{"zoom":1.0}"#).unwrap();
        assert_eq!(s.editor_width, 100);
        let win: Settings = serde_json::from_str(r#"{"editor_width":0}"#).unwrap();
        assert_eq!(win.editor_width, 0);
    }

    // A settings file written by an older Parker is missing whatever was added
    // since; one written by a newer Parker carries keys this build has never
    // heard of. Neither may reset the user's settings.
    #[test]
    fn settings_tolerate_both_older_and_newer_files() {
        let old: Settings = serde_json::from_str(r#"{"notes_dir":"/notes"}"#).unwrap();
        assert_eq!(old.notes_dir.as_deref(), Some("/notes"));
        assert_eq!(old.zoom, 1.0);

        let new: Settings =
            serde_json::from_str(r#"{"notes_dir":"/notes","zoom":2.0,"from_the_future":true}"#)
                .unwrap();
        assert_eq!(new.zoom, 2.0);
    }

    #[test]
    fn an_empty_session_file_opens_an_empty_session() {
        let s: Session = serde_json::from_str("{}").unwrap();
        assert!(s.open.is_empty());
        assert!(s.active.is_none());
        assert!(s.layout.is_none());
    }

    // The layout tree belongs to the frontend; the backend stores it verbatim
    // and must not normalise, reorder or drop any of it.
    #[test]
    fn the_layout_tree_round_trips_untouched() {
        let layout = r#"{"id":"s1","kind":"split","dir":"row","children":[{"id":"g1","kind":"group","tabs":["a.md"],"active":"a.md","mode":"preview"}],"sizes":[1.0]}"#;
        let json = format!(r#"{{"open":["a.md"],"active":"a.md","layout":{layout},"focused":"g1"}}"#);
        let s: Session = serde_json::from_str(&json).unwrap();
        let back: Session = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.layout, serde_json::from_str::<serde_json::Value>(layout).ok());
        assert_eq!(back.focused.as_deref(), Some("g1"));
    }

    // No layout means no "layout" key — a null there is a value the frontend
    // would have to defend against on every read.
    #[test]
    fn a_session_without_a_layout_writes_no_layout_key() {
        let json = serde_json::to_string(&Session::default()).unwrap();
        assert!(!json.contains("layout"), "{json}");
        assert!(!json.contains("focused"), "{json}");
    }

    // load_session falls back to an empty session when the file won't parse,
    // so what matters isn't that every corruption is an error — it's that none
    // of them can come back as a half-restored workspace.
    #[test]
    fn a_corrupt_session_file_never_half_restores() {
        for junk in ["", "not json", "[]", r#"{"open":"a.md"}"#, r#"{"open":[1,2]}"#] {
            if let Ok(s) = serde_json::from_str::<Session>(junk) {
                assert!(
                    s.open.is_empty() && s.active.is_none() && s.layout.is_none(),
                    "{junk:?} restored {:?}",
                    s.open
                );
            }
        }
    }

    // ---- Note names -------------------------------------------------------

    #[test]
    fn ordinary_note_names_are_accepted() {
        for name in [
            "note.md",
            "Untitled-1.md",
            "two words.txt",
            "acentuação.md",
            "日本語.md",
            "no-extension",
            "weird!@#$%^&()name.md",
            // in a subfolder, any depth
            "backlogs/parker.md",
            "a/b/c/deep.md",
            "a..b.md", // ".." inside a segment is just a name
        ] {
            assert!(validate_note_name(name).is_ok(), "{name:?} should be a valid note name");
        }
    }

    // The webview can ask for any name it likes; none of these may resolve to
    // a file outside the notes folder.
    #[test]
    fn names_that_could_escape_the_notes_folder_are_refused() {
        for name in [
            "",
            "..",
            "../secret",
            "../../etc/passwd",
            "/etc/passwd",
            "notes/../../etc/passwd",
            "sub/../note.md",
            "sub\\note.md",
            ".ssh",
            ".hidden.md",
            "sub/.hidden.md",
            ".git/config",
            "a//b.md",
            "sub/",
        ] {
            assert!(validate_note_name(name).is_err(), "{name:?} should be refused");
        }
    }

    #[test]
    fn dotfiles_and_our_own_temp_files_are_not_notes() {
        assert!(is_listed_note("note.md"));
        assert!(is_listed_note("Untitled-1.txt"));
        assert!(!is_listed_note(".DS_Store"));
        assert!(!is_listed_note(".gitignore"));
        assert!(!is_listed_note("note.md.parker-tmp"));
        assert!(!is_listed_note("note.parker-tmp"));
        assert!(is_listed_note("backlogs/parker.md"));
        assert!(!is_listed_note(".git/HEAD"));
        assert!(!is_listed_note("sub/.DS_Store"));
        assert!(!is_listed_note("sub/note.md.parker-tmp"));
    }

    #[test]
    fn a_new_notes_extension_is_always_a_usable_one() {
        assert_eq!(note_ext(None), "md");
        assert_eq!(note_ext(Some("txt".into())), "txt");
        assert_eq!(note_ext(Some("MD".into())), "MD");
        assert_eq!(note_ext(Some("".into())), "md");
        assert_eq!(note_ext(Some("!!!".into())), "md");
        assert_eq!(note_ext(Some("../evil".into())), "evil");
        assert_eq!(note_ext(Some(".md".into())), "md");
    }

    // ---- Atomic writes ----------------------------------------------------

    #[test]
    fn a_write_lands_whole_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        atomic_write(&path, "first").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        atomic_write(&path, "second, shorter").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second, shorter");

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".parker-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
    }

    #[test]
    fn an_empty_note_overwrites_a_full_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        atomic_write(&path, "some text").unwrap();
        atomic_write(&path, "").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
    }

    #[test]
    fn notes_that_differ_only_by_extension_do_not_share_a_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let md = temp_path(&dir.path().join("notes.md"));
        let txt = temp_path(&dir.path().join("notes.txt"));
        assert_ne!(md, txt, "autosaving both at once would clobber one of them");
        assert!(md.to_string_lossy().ends_with(".parker-tmp"));
    }

    // ---- Git output parsing ----------------------------------------------

    #[test]
    fn numstat_counts_lines_and_spots_binaries() {
        let out = parse_numstat("3\t1\tnote.md\n0\t7\told.md\n-\t-\timage.png\n");
        assert_eq!(out.get("note.md"), Some(&(3, 1, false)));
        assert_eq!(out.get("old.md"), Some(&(0, 7, false)));
        assert_eq!(out.get("image.png"), Some(&(0, 0, true)));
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn numstat_ignores_lines_that_carry_no_path() {
        let out = parse_numstat("\n3\t1\n\t\t\ngarbage\n");
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn numstat_keeps_paths_with_spaces_intact() {
        let out = parse_numstat("1\t0\tmy notes/a b.md\n");
        assert_eq!(out.get("my notes/a b.md"), Some(&(1, 0, false)));
    }

    #[test]
    fn a_status_line_yields_its_code_and_path() {
        assert_eq!(
            parse_status_line(" M note.md"),
            Some((" M".into(), "note.md".into()))
        );
        assert_eq!(
            parse_status_line("?? Untitled-1.md"),
            Some(("??".into(), "Untitled-1.md".into()))
        );
        assert_eq!(
            parse_status_line("A  staged.md"),
            Some(("A ".into(), "staged.md".into()))
        );
        assert_eq!(
            parse_status_line(" M two words.md"),
            Some((" M".into(), "two words.md".into()))
        );
    }

    // A rename is reported against the file that exists now, not the one that
    // doesn't — the UI lists it, and count_lines would read the wrong path.
    #[test]
    fn a_rename_is_reported_against_its_destination() {
        assert_eq!(
            parse_status_line("R  old name.md -> new name.md"),
            Some(("R ".into(), "new name.md".into()))
        );
    }

    #[test]
    fn a_quoted_path_comes_back_unquoted() {
        assert_eq!(
            parse_status_line(r#" M "note with \"quotes\".md""#),
            Some((" M".into(), r#"note with \"quotes\".md"#.into()))
        );
    }

    #[test]
    fn a_status_line_with_no_room_for_a_path_is_skipped() {
        for line in ["", " ", "??", "?? ", " M "] {
            assert_eq!(parse_status_line(line), None, "{line:?}");
        }
    }

    // Note names are the user's prose: `core.quotepath=false` keeps them
    // literal, so the parser has to handle multi-byte paths without slicing
    // through a character.
    #[test]
    fn a_status_line_handles_a_non_ascii_path() {
        assert_eq!(
            parse_status_line(" M anotação.md"),
            Some((" M".into(), "anotação.md".into()))
        );
    }

    #[test]
    fn a_log_line_splits_into_its_four_fields() {
        assert_eq!(
            parse_log_line("abc123full\tabc123\tFix the thing\t2 hours ago"),
            Some(("abc123full", "abc123", "Fix the thing", "2 hours ago"))
        );
    }

    // The date is taken from the end, so a subject containing a tab doesn't
    // push the date into the subject.
    #[test]
    fn a_log_subject_may_contain_a_tab() {
        assert_eq!(
            parse_log_line("full\tshort\tsubject\twith tab\t3 days ago"),
            Some(("full", "short", "subject\twith tab", "3 days ago"))
        );
    }

    #[test]
    fn a_log_line_without_a_date_still_yields_a_commit() {
        assert_eq!(
            parse_log_line("full\tshort\tjust a subject"),
            Some(("full", "short", "just a subject", ""))
        );
    }

    #[test]
    fn a_log_line_that_is_not_a_commit_is_skipped() {
        for line in ["", "onefield", "full\t", "\t\tsubject"] {
            assert_eq!(parse_log_line(line), None, "{line:?}");
        }
    }

    // ---- Commit messages --------------------------------------------------

    #[test]
    fn a_commit_message_is_trimmed_before_it_is_used() {
        assert_eq!(validate_commit_message("  notes  ").unwrap(), "notes");
    }

    #[test]
    fn an_empty_commit_message_is_refused() {
        for msg in ["", "   ", "\n\t "] {
            assert!(validate_commit_message(msg).is_err(), "{msg:?}");
        }
    }

    #[test]
    fn a_commit_message_is_measured_in_characters_not_bytes() {
        // 500 emoji is 2000 bytes and exactly at the limit; 501 is over it.
        assert!(validate_commit_message(&"🙂".repeat(500)).is_ok());
        assert!(validate_commit_message(&"🙂".repeat(501)).is_err());
        assert!(validate_commit_message(&"a".repeat(500)).is_ok());
        assert!(validate_commit_message(&"a".repeat(501)).is_err());
    }
}
