# Changelog

## [Unreleased]

### Fixed
- `/bm #pa` stored the tag as "#pa". fleet reads a '#' as a comment, so that
  session could never get a workspace or colour. cc-bookmark now drops a
  leading '#', and `cc #pa` / `cc -d #pa` find the plain tag.
- Bookmarks could be lost:
  - A damaged or empty `bookmarks.json` was read as empty and replaced on
    the next save. It is now left alone, with an error naming the file.
  - Two processes saving at once lost one's change. Every load-modify-save
    now holds an flock on `~/.cc-sessions` (waiting at most 10 s), and
    files are written atomically (temp file + rename). Writes fall back to
    in place, as before, for a hard-linked file, a directory the temp file
    can't be created in, or a file the rename may not replace (e.g. a
    macOS "deny delete" ACL). The atomic path doesn't keep extended
    attributes or ACLs. Readers retry briefly before calling a file
    damaged, since an in-place write is momentarily half-done.
  - `cl` saved the list it read on opening, erasing bookmarks added from
    other panes meanwhile. It now re-reads the file before each save.
  - `cc-bookmark` moved a bookmark to the running session whenever
    `CC_SESSION_ID` differed from `CLAUDE_CODE_SESSION_ID`, even when the
    old session still existed, and dropped it if the new id already had
    one. It now moves only when the old transcript is gone.
  - With `CLAUDE_CODE_SESSION_ID` set (Claude Code 2.1+), `/bm?` in an
    unbookmarked session no longer guesses: it used to copy the resumed
    session's tags onto the newest other transcript in the directory.
  - A continuation move (`/bm?`, or the automatic one) no longer replaces
    a bookmark the target session already has. Exception, unchanged:
    without `CLAUDE_CODE_SESSION_ID` (Claude Code before 2.1),
    `cc-bookmark` must guess the running session as the newest transcript,
    and `/bm <tags>` writes onto that guess.
  - With `CLAUDE_CONFIG_DIR` set, transcripts aren't under
    `~/.claude/projects`, so "old transcript gone" always holds and the
    move happens on every session switch, as before (it still never
    replaces an existing bookmark).
- `cc <tag>` no longer switches to the newest transcript in the directory
  when the bookmarked one isn't found (that picked unrelated sessions and
  re-pointed the bookmark). It resumes the bookmarked id; claude reports
  it if the session is gone.
- `cc <tag>` resumed the first of several bookmarks sharing the tag. It
  now lists them and resumes none; pick one in `cl`.
- An unreadable or invalid `~/.claude/settings.json` was replaced by a file
  holding only the `/bm` permission. It is now left alone, with a warning.
  Writes go through symlinks (dangling ones too) and hard links, keep the
  file's mode (and its owner under sudo), and still refuse, silently as
  before, a file the user can't write.
- `cc -d <tag>` deleted the first of several bookmarks sharing the tag. It
  now lists them and deletes none.
- Under sudo without `SUDO_USER`, files were chowned to a hard-coded user.
  Ownership is now fixed only for `SUDO_USER`, and `~/.cc-sessions` and
  `resumed/` created under sudo get it too (`~/.claude`,
  `~/.claude/commands` and `bm.md` still don't).

## [2.0.0] - 2026-07-22

### Changed
- Full Rust port: cc, cl and cc-bookmark are now single static binaries
  (was Ruby). Same commands, files and behavior; existing bookmarks
  carry over untouched. Joins the Fe2O3 suite.
- Process discovery reads /proc directly (no pgrep forks)
- Terminal input uses termios VMIN/VTIME only — the O_NONBLOCK leak
  class of bug (v1.5.x, killed the parent shell via EAGAIN-as-EOF)
  is structurally impossible now
- New themed logo (img/cc-sessions.svg) in the Fe2O3 style


## [1.5.2] - 2026-07-21

### Fixed
- Project dir encoding now matches Claude Code: all non-alphanumerics become `-`, not just `/`. Paths with dots (e.g. `NetHack-5.0`) previously missed their project dir, walked up to a parent, and resumed an unrelated session
- Resume auto-migrate only follows a newer session when the bookmarked session's transcript is gone, instead of unconditionally chasing the newest `.jsonl` in the dir
- Session detection now uses `CLAUDE_CODE_SESSION_ID` (exported by Claude Code 2.1+) instead of guessing from shell cwd and newest `.jsonl`. Fixes bookmarks landing on the wrong session or a `path:` fallback when the shell cwd drifts, or when the session was launched from a different directory than the work happens in
- Bookmark path is read from the session transcript's first `cwd` entry (the launch dir), so `cc <tag>` resumes from the directory that actually owns the transcript

### Added
- `session_launch_dir` helper: locates a session's transcript across all project dirs and extracts its launch directory
- `bin/cl`: shorthand for `cc -l` (interactive bookmark list)

## [1.5.1] - 2026-03-04

### Fixed
- Multiple sessions sharing a project dir no longer steal each other's bookmarks
- `detect_session_id` (newest `.jsonl`) no longer overrides `CC_SESSION_ID` when the original session file exists
- Query mode migration only triggers on true context continuation (original `.jsonl` gone), not when another session is simply newer
- Reserved words ("query", "?", "status", "show") now trigger query mode instead of being saved as tag names

### Added
- `session_file_exists?` helper to distinguish "context continuation" from "another active session"

## [1.5.0] - 2026-03-03

### Fixed
- Sessions no longer inherit bookmarks from unrelated sessions in the same directory
- Removed path-based sibling matching in `find_resume_breadcrumb` — now only matches exact session IDs
- Removed `find_tags_for_path` from `cc` — running session tags now resolved by session ID, not directory path
- Running indicator (green dot) in `cc -l` now matches by session ID instead of path

### Changed
- `find_resume_breadcrumb` takes a session ID only, not a directory — eliminates cross-contamination
- `cc -C` uses session-ID-based tag lookup instead of path matching

## [1.4.2] - 2026-03-03

### Fixed
- `cc-bookmark` now uses the bookmark's stored path (not bash cwd) for session detection when `CC_SESSION_ID` is set — prevents migration to wrong project when cwd drifts during a session

## [1.4.1] - 2026-03-03

### Fixed
- `cc-bookmark` query mode now proactively migrates bookmarks when a context continuation is detected (was only printing tags without migrating)
- Hook now detects new session IDs by comparing newest `.jsonl` against a stamp, instead of only running once per `CC_SESSION_ID`

### Changed
- Hook outputs "Bookmark auto-migrated" when migration happens during a continuation
- Migration prints "Bookmark migrated:" instead of "Current bookmark:" so the hook can distinguish migration from no-op

## [1.4.0] - 2026-03-03

### Fixed
- Resuming a session that had a context continuation now auto-follows to the latest session ID instead of jumping back to the old one
- Re-bookmarking (`/bm`) in a continued session now uses the detected (newest) session ID instead of the stale env var

### Changed
- `resume_session` detects newer `.jsonl` files and auto-migrates the bookmark before resuming
- `cc-bookmark` prefers detected session ID over `CC_SESSION_ID` env var in bookmark mode
- Old bookmarks and breadcrumbs cleaned up automatically during migration

## [1.3.0] - 2026-02-27

### Added
- Running session indicator (green `●`) in `cc -l` interactive list
- Resume breadcrumbs to track session continuations across context resets
- `CC_SESSION_ID` and `CC_RESUME_TAGS` env vars passed to resumed sessions
- `exclude_id` support in session detection for sibling session discovery

### Changed
- `cc-bookmark` now checks env vars first for reliable session identification
- `/bm?` auto-migrates bookmark to new session ID after context reset

## [1.2.0] - 2026-02-19

### Added
- Session ID-based bookmarks (v2 format) for reliable session resume
- Auto-migration from v1 path-based bookmarks to v2 session IDs
- OSC 7 escape sequence on session resume for wezterm CWD tracking
- Reorder bookmarks with J/K (Shift+j/k) in interactive list
- `--resume <session_id>` used for direct session resume

### Changed
- Bookmarks now keyed by session UUID instead of directory path
- `cc-bookmark` updated to detect and store session IDs
- Fallback to `path:<dir>` key when session ID unavailable

## [1.1.4] - 2025-02-10

### Fixed
- Bookmark path resolution when claude changes directory during session
- `cc -C` now resolves original session directory via ~/.claude/projects/

## [1.1.3] - 2025-02-04

### Added
- `cc -C` / `cc --current` to show currently running Claude Code sessions
- Shows PID, working directory, and tags for each running session

## [1.1.2] - 2025-01-23

### Added
- `/bm?` command to check current bookmark status

## [1.1.1] - 2025-01-23

### Changed
- Improved help text formatting
- Updated README with new features

## [1.1.0] - 2025-01-23

### Added
- Interactive session picker with `cc -l` (no external dependencies)
- Delete bookmarks with `d` key in list (with confirmation)
- Delete bookmarks from CLI with `cc -d <tag>`
- Vim-style navigation (j/k) in addition to arrow keys

### Changed
- `cc -l` now shows interactive list with hidden cursor
- Zero external dependencies (removed tty-prompt)

## [1.0.2] - 2025-01-23

### Added
- `cc-bookmark` helper script for reliable permission matching
- SVG logo

### Changed
- `/bm` command now uses `cc-bookmark` script (auto-accepts without prompts)
- Updated README with badges and proper logo placement

## [1.0.1] - 2025-01-23

### Added
- Auto-add permission for `/bm` command on first run (no confirmation prompt)

## [1.0.0] - 2025-01-23

### Added
- Initial release
- `cc` command to manage Claude Code sessions
- `/bm` slash command for bookmarking sessions with tags
- `cc <tag>` to resume session by tag
- `cc -l` to list all bookmarked sessions
- `cc -h` for help
- Auto-install of `/bm` command on first run
