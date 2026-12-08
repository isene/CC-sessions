//! cc-sessions — shared plumbing for the cc / cl / cc-bookmark binaries.
//!
//! Bookmarks live in ~/.cc-sessions/bookmarks.json as
//! `{"version": 2, "sessions": {"<session-id>": {"path": "...", "tags": [...]}}}`.
//! Session ids are Claude Code transcript ids (the *.jsonl basename under
//! ~/.claude/projects/<encoded-path>/); entries whose transcript could
//! never be found are keyed `path:<dir>` and resumed with `claude -c`.
//!
//! Rust port of the original Ruby scripts (v1.x). Design notes:
//! * JSON maps keep insertion order (serde_json preserve_order) — the
//!   file order IS the picker order; J/K reorder persists by rewriting.
//! * No subprocess spawns for process discovery: /proc is read directly.
//! * Terminal input uses termios VMIN/VTIME — never O_NONBLOCK, which
//!   (leaked by the old Ruby read_nonblock) once killed the parent
//!   shell and its terminal window.

use crust::seq;
use crust::style;
use crust::Crust;
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into()))
}
pub fn config_dir() -> PathBuf { home().join(".cc-sessions") }
pub fn bookmarks_file() -> PathBuf { config_dir().join("bookmarks.json") }
pub fn resume_dir() -> PathBuf { config_dir().join("resumed") }
pub fn claude_projects() -> PathBuf { home().join(".claude/projects") }

/// ~/.claude/projects encodes a directory path with every non-alnum
/// byte replaced by '-'.
pub fn encode_path(p: &str) -> String {
    p.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Walk up from `cwd` until a directory whose encoding exists under
/// ~/.claude/projects is found; that's the session's launch dir.
pub fn resolve_session_dir(cwd: &str) -> String {
    let mut path = PathBuf::from(cwd);
    loop {
        let enc = encode_path(&path.to_string_lossy());
        if claude_projects().join(&enc).is_dir() {
            return path.to_string_lossy().into_owned();
        }
        match path.parent() {
            Some(p) if p != path => path = p.to_path_buf(),
            _ => break,
        }
    }
    cwd.to_string()
}

/// Newest transcript id in the project dir for `session_dir`, optionally
/// excluding one id (used to find "the NEW session" after continuation).
pub fn detect_session_id(session_dir: &str, exclude: Option<&str>) -> Option<String> {
    let dir = claude_projects().join(encode_path(session_dir));
    let mut newest: Option<(std::time::SystemTime, String)> = None;
    for e in fs::read_dir(&dir).ok()? {
        let e = e.ok()?;
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".jsonl") else { continue };
        if exclude == Some(stem) { continue; }
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file() { continue; }
        let mt = md.modified().unwrap_or(std::time::UNIX_EPOCH);
        if newest.as_ref().map(|(t, _)| mt > *t).unwrap_or(true) {
            newest = Some((mt, stem.to_string()));
        }
    }
    newest.map(|(_, id)| id)
}

/// Locate a session's transcript anywhere under ~/.claude/projects.
pub fn find_transcript(session_id: &str) -> Option<PathBuf> {
    for e in fs::read_dir(claude_projects()).ok()? {
        let p = e.ok()?.path().join(format!("{}.jsonl", session_id));
        if p.is_file() { return Some(p); }
    }
    None
}

/// The directory a session was launched from — the first `cwd` value in
/// its transcript (authoritative; shell cwd drifts during a session).
pub fn session_launch_dir(session_id: &str) -> Option<String> {
    let path = find_transcript(session_id)?;
    let f = fs::File::open(path).ok()?;
    let mut r = io::BufReader::new(f);
    let mut line = String::new();
    for _ in 0..50 {
        line.clear();
        if io::BufRead::read_line(&mut r, &mut line).ok()? == 0 { break; }
        if let Ok(v) = serde_json::from_str::<Value>(&line) {
            if let Some(cwd) = v.get("cwd").and_then(|c| c.as_str()) {
                return Some(cwd.to_string());
            }
        }
    }
    None
}

pub fn session_file_exists(session_id: &str, session_dir: &str) -> bool {
    claude_projects()
        .join(encode_path(session_dir))
        .join(format!("{}.jsonl", session_id))
        .is_file()
}

// ------------------------------------------------------------------ //
// Bookmarks

/// Load the bookmarks. A missing file is an empty set. A file that exists
/// but can't be read or parsed stops the program instead of being treated
/// as empty, so the next save can't silently replace it.
pub fn load_bookmarks() -> Map<String, Value> {
    try_load_bookmarks().unwrap_or_else(|msg| die(&msg))
}

/// Print an error and exit. Never call this while a RawGuard is alive:
/// exit skips its Drop and leaves the terminal in raw mode.
pub fn die(msg: &str) -> ! {
    eprintln!("cc-sessions: {}", msg);
    std::process::exit(1);
}

pub fn try_load_bookmarks() -> Result<Map<String, Value>, String> {
    let path = bookmarks_file();
    let bad = |what: String| format!(
        "{}: {}. Not changing anything; fix or move the file, then retry.",
        path.display(), what);
    // Readers don't take the lock, and a write that falls back to in-place
    // (see write_atomic) is briefly half-done. Retry before calling the
    // file damaged; a really damaged file still fails after ~0.2 s.
    let mut attempt = 0;
    let v = loop {
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(fresh()),
            Err(e) => return Err(bad(format!("can't read it ({})", e))),
        };
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) => break v,
            Err(_) if attempt < 4 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(bad(format!("not valid JSON ({})", e))),
        }
    };
    let obj = v.as_object().ok_or_else(|| bad("not a JSON object".into()))?;
    if obj.contains_key("version") {
        if !obj.get("sessions").map(|s| s.is_object()).unwrap_or(false) {
            return Err(bad("\"sessions\" is missing or not an object".into()));
        }
        return Ok(obj.clone());
    }
    // v1 migration: {path: [tags]} keyed by directory. Done in memory; the
    // next locked save persists it.
    let mut sessions = Map::new();
    for (path, tags) in obj {
        let key = detect_session_id(path, None)
            .unwrap_or_else(|| format!("path:{}", path));
        sessions.insert(key, json!({ "path": path, "tags": tags }));
    }
    let mut new = Map::new();
    new.insert("version".into(), json!(2));
    new.insert("sessions".into(), Value::Object(sessions));
    Ok(new)
}

/// Persist the v1 → v2 upgrade that try_load_bookmarks does in memory, so
/// v1 bookmarks are pinned to a session id once instead of re-guessed (as
/// "newest transcript in the directory") on every load. Call at startup,
/// before this process takes the lock anywhere else: a second flock from
/// the same process on another descriptor would block.
pub fn upgrade_v1_file() {
    let Ok(raw) = fs::read_to_string(bookmarks_file()) else { return };
    let is_v1 = serde_json::from_str::<Value>(&raw).ok()
        .and_then(|v| v.as_object().map(|o| !o.contains_key("version")))
        .unwrap_or(false);
    if !is_v1 { return; }
    let Ok(_lock) = try_lock_bookmarks() else { return };
    // Loaded again under the lock, in case another process upgraded it.
    if let Ok(b) = try_load_bookmarks() { let _ = try_save_bookmarks(&b); }
}

/// Exclusive lock on the bookmarks file, released when dropped. Hold it
/// across every load → modify → save so concurrent writers can't lose each
/// other's changes.
pub struct BookmarksLock(#[allow(dead_code)] fs::File);

pub fn lock_bookmarks() -> BookmarksLock {
    try_lock_bookmarks().unwrap_or_else(|msg| die(&msg))
}

/// Locks ~/.cc-sessions itself, opened read-only, so no lock file is needed
/// and a directory the user can't write (left root-owned by an old sudo
/// run) still locks. Gives up after 10 s rather than hang: `cl` waits in
/// raw mode, where ^C doesn't work.
pub fn try_lock_bookmarks() -> Result<BookmarksLock, String> {
    use std::os::unix::io::AsRawFd;
    let dir = config_dir();
    ensure_dir(&dir);
    let file = fs::File::open(&dir)
        .map_err(|e| format!("can't open {} to lock it: {}", dir.display(), e))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(BookmarksLock(file));
        }
        let err = io::Error::last_os_error();
        let busy = err.kind() == io::ErrorKind::WouldBlock
            || err.kind() == io::ErrorKind::Interrupted;
        if !busy {
            return Err(format!("can't lock {}: {}", dir.display(), err));
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("{} stayed locked by another cc-sessions process for 10 s; \
                                try again", dir.display()));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Follow a symlink chain to the file it ends at, even when that file
/// doesn't exist yet (a dangling link), so the link itself is never
/// replaced.
fn resolve_links(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        match fs::read_link(&p) {
            Ok(t) if t.is_absolute() => p = t,
            Ok(t) => p = p.parent().map(|d| d.join(&t)).unwrap_or(t),
            Err(_) => break,
        }
    }
    p
}

/// Replace `path` with `contents` atomically: write a temp file in the
/// same directory, then rename it over the target. Readers see the old or
/// the new file, never a truncated one.
/// * A symlink (even a dangling one) is written through; the link stays.
/// * An existing file we may not write (e.g. chmod 444) is refused, as a
///   plain write would be.
/// * The old file's mode carries over, and its owner where we may set it
///   (under sudo). The temp file is created 0600, so a private file's
///   contents are never briefly world-readable.
/// * Three cases fall back to writing in place, as the code before this
///   did: a hard-linked file (a rename would split it from its other
///   names), a directory we can't create the temp file in, and a target
///   the rename may not replace (e.g. a macOS "deny delete" ACL). A
///   crash mid-write can then leave the file truncated; the bookmarks
///   loader refuses such a file rather than treating it as empty.
/// * The rename path does not carry over extended attributes or ACLs.
pub fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    let target = resolve_links(path);
    let existing = fs::metadata(&target).ok();
    if existing.is_some() {
        // Probe write permission without truncating.
        fs::OpenOptions::new().write(true).open(&target)?;
    }
    let in_place = || -> io::Result<()> {
        let mut f = fs::OpenOptions::new().write(true).truncate(true).open(&target)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()
    };
    if existing.as_ref().map(|md| md.nlink() > 1).unwrap_or(false) {
        return in_place();
    }
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = target.with_file_name(format!(".{}.tmp.{}", name, std::process::id()));
    let _ = fs::remove_file(&tmp); // leftover from a killed run with our pid
    let mode = if existing.is_some() { 0o600 } else { 0o666 }; // umask applies
    let mut f = match fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && existing.is_some() => {
            return in_place();
        }
        Err(e) => return Err(e),
    };
    let result = (|| {
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        if let Some(md) = &existing {
            // Through the open handle, not the path, so a swapped temp
            // path can't redirect the chmod/chown.
            f.set_permissions(md.permissions())?;
            // Keep the owner (matters under sudo). Fails harmlessly when
            // we aren't allowed to; the file is then ours.
            unsafe { libc::fchown(f.as_raw_fd(), md.uid(), md.gid()); }
        }
        fs::rename(&tmp, &target)
    })();
    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            let refused = e.kind() == io::ErrorKind::PermissionDenied
                || e.raw_os_error() == Some(libc::EPERM);
            if refused && existing.is_some() { in_place() } else { Err(e) }
        }
    }
}

/// Create ~/.cc-sessions (or a subdirectory) and, under sudo, hand it to
/// the real user, so later non-sudo runs can still create temp files in it.
/// Directories left root-owned by older versions are handled by the
/// in-place fallback in write_atomic.
pub fn ensure_dir(dir: &Path) {
    if fs::create_dir_all(dir).is_ok() { fix_ownership(dir); }
}

fn fresh() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("version".into(), json!(2));
    m.insert("sessions".into(), Value::Object(Map::new()));
    m
}

pub fn sessions(b: &Map<String, Value>) -> &Map<String, Value> {
    // load_bookmarks() always installs the key; a hand-built map that
    // lacks it is a programming error.
    b.get("sessions").and_then(|s| s.as_object())
        .expect("bookmarks map missing 'sessions'")
}
pub fn sessions_mut(b: &mut Map<String, Value>) -> &mut Map<String, Value> {
    if !b.get("sessions").map(|s| s.is_object()).unwrap_or(false) {
        b.insert("sessions".into(), Value::Object(Map::new()));
    }
    b.get_mut("sessions").unwrap().as_object_mut().unwrap()
}

/// Write the bookmarks. Call only while holding `lock_bookmarks()`, with a
/// map loaded under that same lock.
pub fn save_bookmarks(b: &Map<String, Value>) {
    try_save_bookmarks(b).unwrap_or_else(|msg| die(&msg))
}

pub fn try_save_bookmarks(b: &Map<String, Value>) -> Result<(), String> {
    ensure_dir(&config_dir());
    let path = bookmarks_file();
    let s = serde_json::to_string_pretty(&Value::Object(b.clone()))
        .map_err(|e| format!("couldn't encode bookmarks: {}", e))?;
    write_atomic(&path, &s)
        .map_err(|e| format!("couldn't save {}: {}", path.display(), e))?;
    fix_ownership(&path);
    Ok(())
}

/// When running under sudo, keep files owned by the real user.
pub fn fix_ownership(path: &Path) {
    if unsafe { libc::geteuid() } != 0 { return; }
    let Ok(user) = std::env::var("SUDO_USER") else { return };
    let Ok(cname) = std::ffi::CString::new(user) else { return };
    unsafe {
        let pw = libc::getpwnam(cname.as_ptr());
        if pw.is_null() { return; }
        let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else { return };
        libc::chown(cpath.as_ptr(), (*pw).pw_uid, (*pw).pw_gid);
    }
}

pub struct TagMatch { pub id: String, pub path: String }

/// A tag as typed, without the '#' people write in front ("#pa" → "pa").
/// fleet's config reads '#' as a comment, so a stored "#pa" can never get
/// a workspace or colour, and the bus would need a "#pa" folder.
pub fn clean_tag(t: &str) -> String { t.trim_start_matches('#').to_string() }

/// Every bookmark carrying `tag`, in file order.
pub fn sessions_with_tag(b: &Map<String, Value>, tag: &str) -> Vec<TagMatch> {
    let tag = clean_tag(tag);
    sessions(b).iter()
        .filter(|(_, entry)| entry_tags(entry).iter().any(|t| *t == tag))
        .map(|(id, entry)| TagMatch {
            id: id.clone(),
            path: entry.get("path").and_then(|p| p.as_str()).unwrap_or("").to_string(),
        })
        .collect()
}

pub fn entry_tags(entry: &Value) -> Vec<String> {
    entry.get("tags").and_then(|t| t.as_array())
        .map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

// ------------------------------------------------------------------ //
// Process discovery — /proc, no forks.

/// Session ids of currently running `claude` processes.
pub fn running_session_ids() -> Vec<String> {
    let mut ids = Vec::new();
    for (_, cwd) in running_claude_procs() {
        let dir = resolve_session_dir(&cwd);
        if let Some(id) = detect_session_id(&dir, None) {
            if !ids.contains(&id) { ids.push(id); }
        }
    }
    ids
}

/// (pid, cwd) for every running process whose comm is `claude`.
pub fn running_claude_procs() -> Vec<(i32, String)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else { return out };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        let comm = fs::read_to_string(e.path().join("comm")).unwrap_or_default();
        if comm.trim() != "claude" { continue; }
        if let Ok(cwd) = fs::read_link(e.path().join("cwd")) {
            out.push((pid, cwd.to_string_lossy().into_owned()));
        }
    }
    out.sort();
    out
}

// ------------------------------------------------------------------ //
// Terminal: raw mode + key reading (termios VMIN/VTIME only).

pub struct RawGuard { orig: libc::termios }

impl RawGuard {
    pub fn new() -> Option<Self> {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 { return None; }
            let orig = t;
            libc::cfmakeraw(&mut t);
            // Keep output post-processing so println! still produces CRLF.
            t.c_oflag |= libc::OPOST;
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Some(RawGuard { orig })
        }
    }
    fn set_vmin_vtime(&self, vmin: u8, vtime: u8) {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 { return; }
            t.c_cc[libc::VMIN] = vmin;
            t.c_cc[libc::VTIME] = vtime;
            libc::tcsetattr(0, libc::TCSANOW, &t);
        }
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.orig); }
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Key { Up, Down, MoveUp, MoveDown, Enter, Quit, Delete, Char(u8), None }

/// Read one key inside a RawGuard. ESC tails are collected with
/// VMIN=0/VTIME=1 (0.1 s) — raw termios timeouts, no fd flag games.
pub fn read_key(raw: &RawGuard) -> Key {
    let mut b = [0u8; 1];
    if io::stdin().read_exact(&mut b).is_err() { return Key::Quit; }
    let mut seq = vec![b[0]];
    if b[0] == 0x1b {
        raw.set_vmin_vtime(0, 1);
        let mut t = [0u8; 1];
        while seq.len() < 8 {
            match io::stdin().read(&mut t) {
                Ok(1) => seq.push(t[0]),
                _ => break,
            }
        }
        raw.set_vmin_vtime(1, 0);
    }
    match seq.as_slice() {
        b"\x1b[A" => Key::Up,
        b"\x1b[B" => Key::Down,
        b"\x1b[1;2A" => Key::MoveUp,
        b"\x1b[1;2B" => Key::MoveDown,
        [0x1b] => Key::Quit,
        [b'k'] => Key::Up,
        [b'j'] => Key::Down,
        [b'K'] => Key::MoveUp,
        [b'J'] => Key::MoveDown,
        [b'\r'] | [b'\n'] => Key::Enter,
        [b'q'] => Key::Quit,
        [b'd'] => Key::Delete,
        [c] => Key::Char(*c),
        _ => Key::None,
    }
}

// ------------------------------------------------------------------ //
// ANSI helpers

pub fn cyan(s: &str) -> String { style::styled(s, Some(6), None, "") }
pub fn green(s: &str) -> String { style::styled(s, Some(2), None, "") }
pub fn dim(s: &str) -> String { style::dim(s) }
pub fn red(s: &str) -> String { style::styled(s, Some(1), None, "") }

/// Emit OSC 7 so the terminal (wezterm / glass) tracks the cwd.
pub fn emit_osc7(path: &str) {
    let host = fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap_or_default().trim().to_string();
    Crust::set_cwd(&host, &path);
    let _ = io::stdout().flush();
}

// ------------------------------------------------------------------ //
// Interactive picker + resume (shared by the cc and cl binaries).

use std::os::unix::process::CommandExt;

struct Item { id: String, path: String, tags: Vec<String>, exists: bool, running: bool }

/// Interactive picker. Errors come back to the caller instead of exiting
/// here, so the terminal leaves raw mode before anything is printed.
pub fn list_bookmarks() -> Result<(), String> {
    let b = try_load_bookmarks()?;
    if sessions(&b).is_empty() {
        println!("No bookmarked sessions.");
        println!();
        println!("To bookmark a session, use '/bm tag1 tag2' in Claude Code.");
        return Ok(());
    }
    let running = running_session_ids();
    let mut items: Vec<Item> = sessions(&b).iter().map(|(id, e)| {
        let path = e.get("path").and_then(|p| p.as_str()).unwrap_or("").to_string();
        Item {
            id: id.clone(),
            exists: fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false),
            running: running.contains(id),
            tags: entry_tags(e),
            path,
        }
    }).collect();

    let mut index = 0usize;
    println!("Select session (\u{2191}/\u{2193}/j/k move, J/K reorder, Enter select, d delete, q quit):\n");
    print!("{}", seq::HIDE);
    let raw = RawGuard::new();
    let Some(raw) = raw else { print!("{}", seq::SHOW); return Ok(()) };
    let mut failure: Option<String> = None;

    let clear_line = format!("{}\r", seq::ERASE_LINE);
    let restore = |n: usize| {
        print!("{}", format!("{}\r\n", seq::ERASE_LINE).repeat(n));
        print!("{}", seq::up(n as u16));
    };

    loop {
        for (i, it) in items.iter().enumerate() {
            print!("{}", clear_line);
            let run = if it.running { green("\u{25cf}") } else { " ".to_string() };
            let status = if !it.exists { red(" [NOT FOUND]") } else { String::new() };
            let line = format!("{} {} \u{2192} {}{}", run, cyan(&it.tags.join(", ")), dim(&it.path), status);
            if i == index { println!("\u{25b8} {}", line); } else { println!("  {}", line); }
        }
        print!("{}", seq::up(items.len() as u16));
        let _ = std::io::stdout().flush();

        match read_key(&raw) {
            Key::Up => index = (index + items.len() - 1) % items.len(),
            Key::Down => index = (index + 1) % items.len(),
            Key::MoveUp => if index > 0 {
                items.swap(index, index - 1);
                index -= 1;
                if let Err(e) = save_order(&items) {
                    failure = Some(e); restore(items.len()); break;
                }
            },
            Key::MoveDown => if index < items.len() - 1 {
                items.swap(index, index + 1);
                index += 1;
                if let Err(e) = save_order(&items) {
                    failure = Some(e); restore(items.len()); break;
                }
            },
            Key::Delete => {
                let old_size = items.len();
                print!("{}{}", seq::down(old_size as u16), clear_line);
                print!("Delete '{}'? (y/n) ", items[index].tags.join(", "));
                let _ = std::io::stdout().flush();
                let confirm = matches!(read_key(&raw), Key::Char(b'y') | Key::Char(b'Y'));
                if confirm {
                    if let Err(e) = delete_saved(&items[index].id) {
                        print!("{}{}", clear_line, seq::up(old_size as u16));
                        failure = Some(e); restore(old_size); break;
                    }
                    items.remove(index);
                    if index >= items.len() && index > 0 { index = items.len() - 1; }
                    if items.is_empty() {
                        print!("{}", seq::up(old_size as u16));
                        restore(old_size + 1);
                        println!("All bookmarks deleted.");
                        break;
                    }
                    print!("{}{}", clear_line, seq::up(old_size as u16));
                    restore(old_size);
                } else {
                    print!("{}{}", clear_line, seq::up(old_size as u16));
                }
            }
            Key::Enter => {
                restore(items.len());
                let it = &items[index];
                if it.exists {
                    print!("{}", seq::SHOW);
                    let _ = std::io::stdout().flush();
                    drop(raw);
                    resume_session(&it.id, &it.path);
                } else {
                    println!("{}", red(&format!("Directory not found: {}", it.path)));
                }
                break;
            }
            Key::Quit => { restore(items.len()); break; }
            _ => {}
        }
    }
    print!("{}", seq::SHOW);
    let _ = std::io::stdout().flush();
    // `raw` drops when this returns, before the caller prints any error.
    failure.map_or(Ok(()), Err)
}

/// Persist the picker's order without trusting its snapshot of the file:
/// re-read under the lock, put the picker's ids first in its order, and
/// keep everything else (bookmarks added since the picker opened) after
/// them. Ids deleted on disk meanwhile stay deleted.
fn save_order(items: &[Item]) -> Result<(), String> {
    let _lock = try_lock_bookmarks()?;
    let mut b = try_load_bookmarks()?;
    let current = std::mem::take(sessions_mut(&mut b));
    let mut reordered = Map::new();
    for it in items {
        if let Some(e) = current.get(&it.id) {
            reordered.insert(it.id.clone(), e.clone());
        }
    }
    for (id, e) in current {
        if !reordered.contains_key(&id) { reordered.insert(id, e); }
    }
    *sessions_mut(&mut b) = reordered;
    try_save_bookmarks(&b)
}

/// Remove one bookmark, re-reading the file under the lock first.
fn delete_saved(id: &str) -> Result<(), String> {
    let _lock = try_lock_bookmarks()?;
    let mut b = try_load_bookmarks()?;
    sessions_mut(&mut b).shift_remove(id);
    try_save_bookmarks(&b)
}


pub fn resume_session(session_id: &str, path: &str) {
    if !fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false) {
        println!("Error: Directory not found: {}", path);
        std::process::exit(1);
    }
    // Always resume the bookmarked id. This used to switch to the newest
    // transcript in the directory when the bookmarked one wasn't found,
    // which picks an unrelated session whenever the directory holds
    // several, and re-pointed the bookmark at it for good. "Not found"
    // is also wrong when transcripts live elsewhere (CLAUDE_CONFIG_DIR).
    // If the session really is gone, claude says so. Continuations are
    // followed by cc-bookmark, which knows the running session's id.
    let entry = sessions(&load_bookmarks()).get(session_id).cloned();

    // Breadcrumb so cc-bookmark can track continuations after context resets.
    let tags = entry.as_ref().map(|e| entry_tags(e)).unwrap_or_default();
    if entry.is_some() && !session_id.starts_with("path:") {
        ensure_dir(&resume_dir());
        let crumb = resume_dir().join(format!("{}.json", session_id));
        if let Ok(s) = serde_json::to_string(&tags) {
            let _ = write_atomic(&crumb, &s);
            fix_ownership(&crumb);
        }
    }

    emit_osc7(path);
    println!("Resuming session in: {}", path);
    let _ = std::env::set_current_dir(path);
    let mut cmd = std::process::Command::new("claude");
    if session_id.starts_with("path:") {
        cmd.arg("-c");
    } else {
        cmd.arg("--resume").arg(&session_id);
    }
    cmd.env("CC_SESSION_ID", &session_id);
    if !tags.is_empty() {
        cmd.env("CC_RESUME_TAGS", tags.join(","));
    }
    let err = cmd.exec();
    eprintln!("Failed to exec claude: {}", err);
    std::process::exit(1);
}


#[cfg(test)]
mod tests {
    use super::clean_tag;

    #[test]
    fn tag_loses_leading_hash() {
        assert_eq!(clean_tag("#assistant"), "assistant");
        assert_eq!(clean_tag("##pa"), "pa");
        assert_eq!(clean_tag("ci"), "ci");
        assert_eq!(clean_tag("c#"), "c#");
        assert_eq!(clean_tag("#"), "");
    }
}
