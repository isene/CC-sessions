//! Black-box tests for the data-loss fixes. Every test runs the real
//! binaries against a throwaway HOME under CARGO_TARGET_TMPDIR, with a fake
//! `claude` on PATH that only logs how it was called.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CC: &str = env!("CARGO_BIN_EXE_cc");
const CL: &str = env!("CARGO_BIN_EXE_cl");
const BM: &str = env!("CARGO_BIN_EXE_cc-bookmark");

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Env {
    home: PathBuf,
    fakebin: PathBuf,
}

fn encode(p: &Path) -> String {
    p.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

impl Env {
    fn new() -> Env {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("dl-{}-{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let fakebin = root.join("bin");
        fs::create_dir_all(home.join(".claude/projects")).unwrap();
        fs::create_dir_all(&fakebin).unwrap();
        let claude = fakebin.join("claude");
        fs::write(
            &claude,
            "#!/bin/sh\necho \"$PWD|$*\" >> \"$HOME/claude.log\"\n",
        )
        .unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        Env { home, fakebin }
    }

    /// A real project directory with transcripts for the given session ids.
    fn project(&self, name: &str, ids: &[&str]) -> PathBuf {
        let dir = self.home.join("work").join(name);
        fs::create_dir_all(&dir).unwrap();
        let pdir = self.home.join(".claude/projects").join(encode(&dir));
        fs::create_dir_all(&pdir).unwrap();
        for id in ids {
            fs::write(
                pdir.join(format!("{}.jsonl", id)),
                format!("{{\"cwd\":\"{}\"}}\n", dir.display()),
            )
            .unwrap();
        }
        dir
    }

    fn bookmarks_file(&self) -> PathBuf {
        self.home.join(".cc-sessions/bookmarks.json")
    }

    fn write_bookmarks(&self, entries: &[(&str, &Path, &[&str])]) {
        let mut sessions = serde_json::Map::new();
        for (id, path, tags) in entries {
            sessions.insert(
                id.to_string(),
                serde_json::json!({ "path": path.to_string_lossy(), "tags": tags }),
            );
        }
        let v = serde_json::json!({ "version": 2, "sessions": sessions });
        fs::create_dir_all(self.home.join(".cc-sessions")).unwrap();
        fs::write(self.bookmarks_file(), serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }

    /// Bookmark ids in file order.
    fn bookmark_ids(&self) -> Vec<String> {
        let raw = fs::read_to_string(self.bookmarks_file()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        v["sessions"].as_object().unwrap().keys().cloned().collect()
    }

    fn claude_log(&self) -> String {
        fs::read_to_string(self.home.join("claude.log")).unwrap_or_default()
    }

    fn cmd(&self, bin: &str, cwd: &Path) -> Command {
        let mut c = Command::new(bin);
        c.current_dir(cwd)
            .env("HOME", &self.home)
            .env("PATH", format!("{}:/usr/bin:/bin", self.fakebin.display()))
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CC_SESSION_ID")
            .env_remove("CC_RESUME_TAGS")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, bin: &str, cwd: &Path, args: &[&str], session: Option<&str>) -> Output {
        let mut c = self.cmd(bin, cwd);
        c.args(args);
        if let Some(s) = session {
            c.env("CLAUDE_CODE_SESSION_ID", s);
        }
        c.output().unwrap()
    }
}

// ------------------------------------------------------------------ //
// Happy paths that must keep working.

#[test]
fn bookmark_then_resume_by_tag() {
    let e = Env::new();
    let proj = e.project("a", &["s1"]);
    let out = e.run(BM, &proj, &["alpha"], Some("s1"));
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(e.bookmark_ids(), vec!["s1"]);

    let out = e.run(CC, &e.home, &["alpha"], None);
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(e.claude_log().trim(), format!("{}|--resume s1", proj.display()));
}

#[test]
fn delete_unique_tag_works() {
    let e = Env::new();
    let a = e.project("a", &["s1"]);
    let b = e.project("b", &["s2"]);
    e.write_bookmarks(&[("s1", &a, &["alpha"]), ("s2", &b, &["beta"])]);
    let out = e.run(CC, &e.home, &["-d", "alpha"], None);
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(e.bookmark_ids(), vec!["s2"]);
}

#[test]
fn valid_settings_get_permission_and_keep_other_keys() {
    let e = Env::new();
    let settings = e.home.join(".claude/settings.json");
    fs::write(&settings, r#"{"model":"opus","permissions":{"allow":["Read"]}}"#).unwrap();
    let out = e.run(CC, &e.home, &["-h"], None);
    assert!(out.status.success(), "{:?}", out);
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(v["model"], "opus");
    assert_eq!(v["permissions"]["allow"], serde_json::json!(["Read", "Bash(cc-bookmark:*)"]));
}

// ------------------------------------------------------------------ //
// Bug 1: a damaged bookmarks file must never be replaced.

#[test]
fn corrupt_bookmarks_file_is_not_overwritten() {
    let e = Env::new();
    let proj = e.project("a", &["s1"]);
    fs::create_dir_all(e.home.join(".cc-sessions")).unwrap();
    let damaged = "{\"version\": 2, \"sessions\": {\"s0\": {\"path\": \"/x\", \"tags\": [\"ke";
    fs::write(e.bookmarks_file(), damaged).unwrap();

    let out = e.run(BM, &proj, &["alpha"], Some("s1"));
    assert!(!out.status.success(), "should refuse: {:?}", out);
    assert_eq!(fs::read_to_string(e.bookmarks_file()).unwrap(), damaged);

    let out = e.run(CC, &e.home, &["-d", "ke"], None);
    assert!(!out.status.success(), "should refuse: {:?}", out);
    assert_eq!(fs::read_to_string(e.bookmarks_file()).unwrap(), damaged);
}

#[test]
fn empty_bookmarks_file_is_not_overwritten() {
    // A zero-byte file is what a crash between truncate and write leaves.
    let e = Env::new();
    let proj = e.project("a", &["s1"]);
    fs::create_dir_all(e.home.join(".cc-sessions")).unwrap();
    fs::write(e.bookmarks_file(), "").unwrap();
    let out = e.run(BM, &proj, &["alpha"], Some("s1"));
    assert!(!out.status.success(), "should refuse: {:?}", out);
    assert_eq!(fs::read_to_string(e.bookmarks_file()).unwrap(), "");
}

// ------------------------------------------------------------------ //
// Bug 2: an unparsable settings.json must never be replaced.

#[test]
fn unparsable_settings_json_is_not_overwritten() {
    let e = Env::new();
    let settings = e.home.join(".claude/settings.json");
    let broken = "{ \"model\": \"opus\", \"hooks\": ";
    fs::write(&settings, broken).unwrap();
    let _ = e.run(CC, &e.home, &["-h"], None);
    assert_eq!(fs::read_to_string(&settings).unwrap(), broken);
}

#[test]
fn symlinked_settings_json_stays_a_symlink() {
    // Dotfile managers often symlink settings.json; the atomic write must
    // update the target, not replace the link with a regular file.
    let e = Env::new();
    let real = e.home.join("dotfiles/claude-settings.json");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::write(&real, r#"{"model":"opus"}"#).unwrap();
    let link = e.home.join(".claude/settings.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let out = e.run(CC, &e.home, &["-h"], None);
    assert!(out.status.success(), "{:?}", out);
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&real).unwrap()).unwrap();
    assert_eq!(v["model"], "opus");
    assert_eq!(v["permissions"]["allow"], serde_json::json!(["Bash(cc-bookmark:*)"]));
}

#[test]
fn dangling_symlinked_settings_json_creates_target_and_keeps_link() {
    let e = Env::new();
    let real = e.home.join("dotfiles/claude-settings.json");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    let link = e.home.join(".claude/settings.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let out = e.run(CC, &e.home, &["-h"], None);
    assert!(out.status.success(), "{:?}", out);
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&real).unwrap()).unwrap();
    assert_eq!(v["permissions"]["allow"], serde_json::json!(["Bash(cc-bookmark:*)"]));
}

#[test]
fn read_only_settings_json_is_not_modified() {
    let e = Env::new();
    let settings = e.home.join(".claude/settings.json");
    let content = r#"{"model":"opus"}"#;
    fs::write(&settings, content).unwrap();
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o444)).unwrap();
    let out = e.run(CC, &e.home, &["-h"], None);
    assert_eq!(fs::read_to_string(&settings).unwrap(), content);
    // Deliberately read-only (e.g. a managed dotfile): no warning on every run.
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}

#[test]
fn settings_json_mode_carries_over() {
    let e = Env::new();
    let settings = e.home.join(".claude/settings.json");
    fs::write(&settings, "{}").unwrap();
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o640)).unwrap();
    let out = e.run(CC, &e.home, &["-h"], None);
    assert!(out.status.success(), "{:?}", out);
    assert!(fs::read_to_string(&settings).unwrap().contains("cc-bookmark"));
    assert_eq!(fs::metadata(&settings).unwrap().permissions().mode() & 0o777, 0o640);
}

#[cfg(target_os = "macos")]
#[test]
fn settings_json_with_deny_delete_acl_is_still_updated() {
    // macOS ACL "everyone deny delete" forbids replacing the file by
    // rename, but not writing it in place.
    let e = Env::new();
    let settings = e.home.join(".claude/settings.json");
    fs::write(&settings, r#"{"model":"opus"}"#).unwrap();
    let acl = |op: &str| {
        let st = Command::new("/bin/chmod").args([op, "everyone deny delete"])
            .arg(&settings).status().unwrap();
        assert!(st.success());
    };
    acl("+a");
    let out = e.run(CC, &e.home, &["-h"], None);
    acl("-a");
    assert!(out.status.success(), "{:?}", out);
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(v["model"], "opus");
    assert_eq!(v["permissions"]["allow"], serde_json::json!(["Bash(cc-bookmark:*)"]));
}

#[test]
fn hard_linked_settings_json_keeps_its_link() {
    let e = Env::new();
    let real = e.home.join("dotfiles/claude-settings.json");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::write(&real, r#"{"model":"opus"}"#).unwrap();
    let settings = e.home.join(".claude/settings.json");
    fs::hard_link(&real, &settings).unwrap();
    let out = e.run(CC, &e.home, &["-h"], None);
    assert!(out.status.success(), "{:?}", out);
    assert!(fs::read_to_string(&real).unwrap().contains("cc-bookmark"),
            "the other name for the file didn't get the change");
}

#[test]
fn saves_work_when_the_config_dir_is_not_writable() {
    // A first run under sudo used to leave ~/.cc-sessions root-owned with
    // a user-owned bookmarks.json inside. Saving in place must still work.
    let e = Env::new();
    let a = e.project("a", &["s1"]);
    let b = e.project("b", &["s2"]);
    e.write_bookmarks(&[("s1", &a, &["alpha"])]);
    let dir = e.home.join(".cc-sessions");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    let out_bm = e.run(BM, &b, &["beta"], Some("s2"));
    let out_del = e.run(CC, &e.home, &["-d", "alpha"], None);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(out_bm.status.success(), "{:?}", out_bm);
    assert!(out_del.status.success(), "{:?}", out_del);
    assert_eq!(e.bookmark_ids(), vec!["s2"]);
}

#[test]
fn private_settings_json_stays_private() {
    let e = Env::new();
    let settings = e.home.join(".claude/settings.json");
    fs::write(&settings, "{}").unwrap();
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o600)).unwrap();
    let out = e.run(CC, &e.home, &["-h"], None);
    assert!(out.status.success(), "{:?}", out);
    let mode = fs::metadata(&settings).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(fs::read_to_string(&settings).unwrap().contains("cc-bookmark"));
}

// ------------------------------------------------------------------ //
// Bug 3: concurrent writers must not lose each other's bookmarks.

#[test]
fn concurrent_bookmarks_are_all_kept() {
    let e = Env::new();
    let proj = e.project("a", &[]);
    e.write_bookmarks(&[]);
    let n = 40;
    let children: Vec<_> = (0..n)
        .map(|i| {
            let mut c = e.cmd(BM, &proj);
            c.arg(format!("t{}", i))
                .env("CLAUDE_CODE_SESSION_ID", format!("s{}", i))
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            c.spawn().unwrap()
        })
        .collect();
    for mut c in children {
        c.wait().unwrap();
    }
    assert_eq!(e.bookmark_ids().len(), n);
}

#[test]
fn concurrent_deletes_and_bookmarks_are_all_applied() {
    // Exercises the lock in `cc -d` alongside cc-bookmark's.
    let e = Env::new();
    let proj = e.project("a", &[]);
    let n = 20;
    let old: Vec<(String, String)> =
        (0..n).map(|i| (format!("old{}", i), format!("d{}", i))).collect();
    let entries: Vec<(&str, &Path, &[&str])> = Vec::new();
    e.write_bookmarks(&entries);
    {
        // Seed the old bookmarks.
        let mut sessions = serde_json::Map::new();
        for (id, tag) in &old {
            sessions.insert(id.clone(),
                serde_json::json!({ "path": proj.to_string_lossy(), "tags": [tag] }));
        }
        let v = serde_json::json!({ "version": 2, "sessions": sessions });
        fs::write(e.bookmarks_file(), serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }
    let mut children = Vec::new();
    for i in 0..n {
        let mut d = e.cmd(CC, &e.home);
        d.args(["-d", &format!("d{}", i)]).stdout(Stdio::null()).stderr(Stdio::null());
        children.push(d.spawn().unwrap());
        let mut b = e.cmd(BM, &proj);
        b.arg(format!("n{}", i)).env("CLAUDE_CODE_SESSION_ID", format!("new{}", i))
            .stdout(Stdio::null()).stderr(Stdio::null());
        children.push(b.spawn().unwrap());
    }
    for mut c in children { c.wait().unwrap(); }
    let mut ids = e.bookmark_ids();
    ids.sort();
    let mut want: Vec<String> = (0..n).map(|i| format!("new{}", i)).collect();
    want.sort();
    assert_eq!(ids, want);
}

// ------------------------------------------------------------------ //
// Bug 4: `cl` must not erase bookmarks added while it is open.

struct Pty {
    master: fs::File,
    out: Arc<Mutex<Vec<u8>>>,
    child: std::process::Child,
}

impl Pty {
    fn spawn(mut cmd: Command) -> Pty {
        let (mut m, mut s) = (0, 0);
        let rc = unsafe {
            libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(),
                          std::ptr::null_mut())
        };
        assert_eq!(rc, 0, "openpty failed");
        let slave = |fd| unsafe { Stdio::from_raw_fd(libc::dup(fd)) };
        cmd.stdin(slave(s)).stdout(slave(s)).stderr(slave(s));
        let child = cmd.spawn().unwrap();
        unsafe { libc::close(s) };
        let master = unsafe { fs::File::from_raw_fd(m) };
        let out = Arc::new(Mutex::new(Vec::new()));
        let mut reader = master.try_clone().unwrap();
        let sink = out.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 { break; }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Pty { master, out, child }
    }

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if String::from_utf8_lossy(&self.out.lock().unwrap()).contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for {:?}; got {:?}", needle,
               String::from_utf8_lossy(&self.out.lock().unwrap()));
    }

    fn send(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
        self.master.flush().unwrap();
        std::thread::sleep(Duration::from_millis(150));
    }

    fn finish(mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        panic!("cl did not exit");
    }
}

fn open_cl_then_bookmark_elsewhere(e: &Env) -> (Pty, PathBuf) {
    let a = e.project("a", &["sa"]);
    let b = e.project("b", &["sb"]);
    let c = e.project("c", &["sc"]);
    e.write_bookmarks(&[("sa", &a, &["alpha"]), ("sb", &b, &["beta"])]);
    let pty = Pty::spawn(e.cmd(CL, &e.home));
    pty.wait_for("Select session");
    // Another session bookmarks itself while cl is still open.
    let out = e.run(BM, &c, &["gamma"], Some("sc"));
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(e.bookmark_ids(), vec!["sa", "sb", "sc"]);
    (pty, c)
}

#[test]
fn cl_reorder_keeps_bookmark_added_while_open() {
    let e = Env::new();
    let (mut pty, _) = open_cl_then_bookmark_elsewhere(&e);
    pty.send("J"); // move alpha down one
    pty.send("q");
    pty.finish();
    assert_eq!(e.bookmark_ids(), vec!["sb", "sa", "sc"]);
}

#[test]
fn cl_delete_keeps_bookmark_added_while_open() {
    let e = Env::new();
    let (mut pty, _) = open_cl_then_bookmark_elsewhere(&e);
    pty.send("d");
    pty.send("y"); // delete alpha
    pty.send("q");
    pty.finish();
    assert_eq!(e.bookmark_ids(), vec!["sb", "sc"]);
}

#[test]
fn cl_refuses_to_save_over_file_damaged_while_open() {
    let e = Env::new();
    let a = e.project("a", &["sa"]);
    let b = e.project("b", &["sb"]);
    e.write_bookmarks(&[("sa", &a, &["alpha"]), ("sb", &b, &["beta"])]);
    let mut pty = Pty::spawn(e.cmd(CL, &e.home));
    pty.wait_for("Select session");
    let damaged = "{\"version\": 2, \"sessions\": {\"sa\"";
    fs::write(e.bookmarks_file(), damaged).unwrap();
    pty.send("J");
    let status = pty.finish(); // exits on its own, without needing 'q'
    assert!(!status.success());
    assert_eq!(fs::read_to_string(e.bookmarks_file()).unwrap(), damaged);
}

// ------------------------------------------------------------------ //
// Bug 5: a missing transcript must not silently re-point the bookmark.

#[test]
fn resume_with_missing_transcript_does_not_repoint_bookmark() {
    let e = Env::new();
    // "old" was bookmarked; its transcript isn't where we look (deleted, or
    // kept elsewhere via CLAUDE_CONFIG_DIR). "other" is an unrelated, newer
    // session in the same directory. Resume what was bookmarked; claude
    // reports it if it really is gone.
    let proj = e.project("a", &["other"]);
    e.write_bookmarks(&[("old", &proj, &["alpha"])]);
    let out = e.run(CC, &e.home, &["alpha"], None);
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(e.bookmark_ids(), vec!["old"]);
    assert_eq!(e.claude_log().trim(), format!("{}|--resume old", proj.display()));
}

#[test]
fn v1_bookmarks_keep_resuming_the_same_session() {
    let e = Env::new();
    let proj = e.project("a", &["x"]);
    fs::create_dir_all(e.home.join(".cc-sessions")).unwrap();
    fs::write(e.bookmarks_file(),
              format!("{{\"{}\": [\"alpha\"]}}", proj.display())).unwrap();
    let out = e.run(CC, &e.home, &["alpha"], None);
    assert!(out.status.success(), "{:?}", out);
    // A newer, unrelated session appears in the same directory.
    let pdir = e.home.join(".claude/projects").join(encode(&proj));
    let y = pdir.join("y.jsonl");
    fs::write(&y, "{}\n").unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(60);
    fs::File::options().write(true).open(&y).unwrap().set_modified(later).unwrap();
    let out = e.run(CC, &e.home, &["alpha"], None);
    assert!(out.status.success(), "{:?}", out);
    let log = e.claude_log();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "{}", log);
    assert!(lines.iter().all(|l| l.ends_with("--resume x")), "{}", log);
}

// ------------------------------------------------------------------ //
// cc-bookmark's continuation handling.

fn bookmark_with_env(e: &Env, cwd: &Path, args: &[&str], cc_id: &str, claude_id: &str) -> Output {
    let mut c = e.cmd(BM, cwd);
    c.args(args).env("CC_SESSION_ID", cc_id).env("CLAUDE_CODE_SESSION_ID", claude_id);
    c.output().unwrap()
}

#[test]
fn query_from_a_different_live_session_keeps_both_bookmarks() {
    // Resumed A with `cc`, then (e.g. /resume) switched to B in the same
    // process. A's transcript still exists, so this isn't a continuation.
    let e = Env::new();
    let a = e.project("a", &["A"]);
    let b = e.project("b", &["B"]);
    e.write_bookmarks(&[("A", &a, &["alpha"]), ("B", &b, &["beta"])]);
    let out = bookmark_with_env(&e, &b, &[], "A", "B");
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(e.bookmark_ids(), vec!["A", "B"]);
}

#[test]
fn bookmarking_a_different_live_session_keeps_the_original() {
    let e = Env::new();
    let a = e.project("a", &["A"]);
    let b = e.project("b", &["B"]);
    e.write_bookmarks(&[("A", &a, &["alpha"])]);
    let out = bookmark_with_env(&e, &b, &["beta"], "A", "B");
    assert!(out.status.success(), "{:?}", out);
    let raw = fs::read_to_string(e.bookmarks_file()).unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["sessions"]["A"]["tags"], serde_json::json!(["alpha"]), "{}", raw);
    assert_eq!(v["sessions"]["B"]["tags"], serde_json::json!(["beta"]), "{}", raw);
}

#[test]
fn query_in_unbookmarked_resumed_session_writes_nothing() {
    // `cc alpha` resumed A (CC_SESSION_ID=A, CC_RESUME_TAGS=alpha), then
    // /resume switched to B, which has no bookmark. A still exists. A
    // read-only /bm? must not copy A's tags onto some other session.
    let e = Env::new();
    let a = e.project("a", &["A"]);
    let b = e.project("b", &["S", "B"]);
    e.write_bookmarks(&[("A", &a, &["alpha"])]);
    let mut c = e.cmd(BM, &b);
    c.env("CC_SESSION_ID", "A").env("CLAUDE_CODE_SESSION_ID", "B")
        .env("CC_RESUME_TAGS", "alpha");
    let out = c.output().unwrap();
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(e.bookmark_ids(), vec!["A"]);
}

#[test]
fn pre_2_1_query_does_not_overwrite_an_existing_bookmark() {
    // Without CLAUDE_CODE_SESSION_ID (Claude Code before 2.1), A's
    // transcript is gone and S, the newest in the directory, already has
    // its own bookmark. /bm? must not replace S's tags with A's.
    let e = Env::new();
    let a = e.project("a", &["S"]);
    e.write_bookmarks(&[("A", &a, &["alpha"]), ("S", &a, &["keep"])]);
    let mut c = e.cmd(BM, &a);
    c.env("CC_SESSION_ID", "A");
    let out = c.output().unwrap();
    assert!(out.status.success(), "{:?}", out);
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(e.bookmarks_file()).unwrap()).unwrap();
    assert_eq!(v["sessions"]["S"]["tags"], serde_json::json!(["keep"]));
    assert_eq!(v["sessions"]["A"]["tags"], serde_json::json!(["alpha"]));
}

#[test]
fn continuation_never_replaces_the_new_sessions_bookmark() {
    // A's transcript is gone (a continuation), but B already has its own
    // bookmark: moving A onto B would replace B's tags.
    let e = Env::new();
    let a = e.project("a", &["B"]);
    e.write_bookmarks(&[("A", &a, &["alpha"]), ("B", &a, &["beta"])]);
    let out = bookmark_with_env(&e, &a, &[], "A", "B");
    assert!(out.status.success(), "{:?}", out);
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(e.bookmarks_file()).unwrap()).unwrap();
    assert_eq!(v["sessions"]["A"]["tags"], serde_json::json!(["alpha"]));
    assert_eq!(v["sessions"]["B"]["tags"], serde_json::json!(["beta"]));
}

#[test]
fn resume_with_ambiguous_tag_refuses() {
    // E.g. after re-bookmarking a continued session with the same tag:
    // resuming the first match silently would pick the old session.
    let e = Env::new();
    let a = e.project("a", &["s1"]);
    let b = e.project("b", &["s2"]);
    e.write_bookmarks(&[("s1", &a, &["alpha"]), ("s2", &b, &["alpha"])]);
    let out = e.run(CC, &e.home, &["alpha"], None);
    assert!(!out.status.success(), "should refuse: {:?}", out);
    assert_eq!(e.claude_log(), "");
}

#[test]
fn continuation_still_moves_the_bookmark() {
    // A's transcript is gone and the process now runs as B: a real
    // continuation, so the bookmark follows (the feature the README names).
    let e = Env::new();
    let a = e.project("a", &["B"]);
    e.write_bookmarks(&[("A", &a, &["alpha"])]);
    let out = bookmark_with_env(&e, &a, &[], "A", "B");
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(e.bookmark_ids(), vec!["B"]);
}

// ------------------------------------------------------------------ //
// Bug 6: deleting by an ambiguous tag must not pick one silently.

#[test]
fn delete_with_ambiguous_tag_refuses() {
    let e = Env::new();
    let a = e.project("a", &["s1"]);
    let b = e.project("b", &["s2"]);
    e.write_bookmarks(&[("s1", &a, &["rust", "cli"]), ("s2", &b, &["rust", "web"])]);
    let out = e.run(CC, &e.home, &["-d", "rust"], None);
    assert!(!out.status.success(), "should refuse: {:?}", out);
    assert_eq!(e.bookmark_ids(), vec!["s1", "s2"]);
}
