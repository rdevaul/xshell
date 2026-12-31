//! Drafts: what the person typed into a session's input line and has not
//! sent. Kept for each session (by its id; "local" without a session host),
//! so a draft is still there after switching sessions and coming back, and
//! in xshell's state directory, so it survives a restart. Sending the line
//! clears it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The key for input that belongs to no session host's session.
pub(crate) const LOCAL: &str = "local";

/// Drafts this process has read or written, by session.
static DRAFTS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn directory() -> Option<PathBuf> {
    Some(crate::util::state_dir()?.join("drafts"))
}

/// The draft for `key`, if there is one.
pub(crate) fn get(key: &str) -> Option<String> {
    if let Ok(mut drafts) = DRAFTS.lock() {
        let drafts = drafts.get_or_insert_with(HashMap::new);
        if let Some(text) = drafts.get(key) {
            return (!text.is_empty()).then(|| text.clone());
        }
        let text = directory()
            .and_then(|directory| load_in(&directory, key))
            .unwrap_or_default();
        drafts.insert(key.to_owned(), text.clone());
        return (!text.is_empty()).then_some(text);
    }
    None
}

/// Keep `text` as the draft for `key`; empty text clears it.
pub(crate) fn set(key: &str, text: &str) {
    let text = text.trim_end_matches(['\n', '\r']);
    if let Ok(mut drafts) = DRAFTS.lock() {
        let drafts = drafts.get_or_insert_with(HashMap::new);
        if drafts.get(key).map(String::as_str) == Some(text) {
            return;
        }
        drafts.insert(key.to_owned(), text.to_owned());
    }
    if let Some(directory) = directory() {
        // A draft that cannot be written is still kept for this process.
        let _ = save_in(&directory, key, text);
    }
}

/// The line was sent: its draft goes.
pub(crate) fn clear(key: &str) {
    set(key, "");
}

/// The file name for `key`: a session id as it is, anything else as hex.
fn file_name(key: &str) -> String {
    if key.is_empty() {
        return "_".to_owned();
    }
    if key.len() <= 128
        && key.len() <= 128
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        key.to_owned()
    } else {
        key.bytes().map(|byte| format!("{byte:02x}")).collect()
    }
}

fn load_in(directory: &Path, key: &str) -> Option<String> {
    std::fs::read_to_string(directory.join(file_name(key))).ok()
}

/// Write the draft readable by its owner only, or remove it when empty.
fn save_in(directory: &Path, key: &str, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let path = directory.join(file_name(key));
    if text.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let staged = directory.join(format!(".{}.tmp", file_name(key)));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staged)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(staged, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_draft_is_kept_per_session_on_disk_and_removed_when_empty() {
        let directory =
            std::env::temp_dir().join(format!("xshell-drafts-{}", uuid::Uuid::new_v4()));
        save_in(&directory, "session-1", "half a thought").unwrap();
        save_in(&directory, LOCAL, "another").unwrap();
        assert_eq!(load_in(&directory, "session-1").unwrap(), "half a thought");
        assert_eq!(load_in(&directory, LOCAL).unwrap(), "another");
        let mode = std::fs::metadata(directory.join("session-1"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        save_in(&directory, "session-1", "").unwrap();
        assert!(load_in(&directory, "session-1").is_none());
        // Removing a draft that is not there is not an error.
        save_in(&directory, "session-1", "").unwrap();
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn keys_that_are_not_ids_become_safe_file_names() {
        assert_eq!(file_name("3f2a-bc_9"), "3f2a-bc_9");
        assert_eq!(file_name("../x"), "2e2e2f78");
        assert_eq!(file_name(""), "_");
    }
}
