//! cl — shorthand for `cc -l` (interactive bookmark list).
fn main() {
    cc_sessions::upgrade_v1_file();
    if let Err(msg) = cc_sessions::list_bookmarks() {
        cc_sessions::die(&msg);
    }
}
