//! Claude Code's diff panel, kept closed. In its full-screen view, Claude Code
//! opens a panel of the changes it made beside the conversation, once it has
//! changed files in a pane at least 144 columns wide; Raido's review (Ctrl-b v)
//! already shows them, beside the panes. Claude has no flag for the panel: whether
//! it opens is its own preference, `diffSidebarOpen` in `~/.claude.json`, which it
//! saves as you open or close the panel. Before starting Claude Code, Raido saves
//! it as closed when it isn't set, as closing the panel would. `/diff` in Claude
//! still opens the panel, and that choice is then yours to keep.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The preference: false keeps the panel closed until `/diff`.
const KEY: &str = "diffSidebarOpen";

/// Claude Code's own settings file: `$CLAUDE_CONFIG_DIR/.claude.json`, else
/// `~/.claude.json`. None in tests, so they never change yours.
fn file() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir).join(".claude.json")),
        None => directories::BaseDirs::new().map(|d| d.home_dir().join(".claude.json")),
    }
}

/// Before Raido starts Claude Code: save its diff panel as closed, unless the
/// preference is set already. Nothing happens without the file (Claude makes it
/// on its first run) or while Claude is saving it; the next start tries again.
pub fn close_diff_panel() {
    if let Some(file) = file() {
        let _ = close_diff_panel_in(&file);
    }
}

/// `close_diff_panel` on the settings file at `file`: whether it saved.
fn close_diff_panel_in(file: &Path) -> io::Result<bool> {
    // Checked unlocked first: this runs at every start, and is set after the first.
    if with_closed_panel(&fs::read_to_string(file)?).is_none() {
        return Ok(false);
    }
    // Claude's lock: the folder `<file>.lock`, which it makes while it saves.
    let lock = PathBuf::from(format!("{}.lock", file.display()));
    if fs::create_dir(&lock).is_err() {
        return Ok(false);
    }
    let saved = (|| {
        let text = fs::read_to_string(file)?;
        match with_closed_panel(&text) {
            Some(new) => replace(&fs::canonicalize(file)?, &text, &new).map(|()| true),
            None => Ok(false),
        }
    })();
    let _ = fs::remove_dir(&lock);
    saved
}

/// `text` with `"diffSidebarOpen": false` as its first key and every other byte
/// as it was; None when the key is there already or `text` is no JSON object.
fn with_closed_panel(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    if object.contains_key(KEY) {
        return None;
    }
    // JSON allows only whitespace before the object's `{`.
    let at = text.find('{')? + 1;
    let entry = if object.is_empty() {
        format!("\n  \"{KEY}\": false\n")
    } else {
        format!("\n  \"{KEY}\": false,")
    };
    let new = format!("{}{entry}{}", &text[..at], &text[at..]);
    // The same object, with only the key added.
    let mut back: serde_json::Value = serde_json::from_str(&new).ok()?;
    let added = back.as_object_mut()?.remove(KEY);
    (added == Some(serde_json::Value::Bool(false)) && back == value).then_some(new)
}

/// Replace `file`, which held `old`, with `new` in one step: a file written
/// beside it with its permissions, renamed over it unless it changed meanwhile.
fn replace(file: &Path, old: &str, new: &str) -> io::Result<()> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let temp = file.with_file_name(format!(".{name}.raido-{}.tmp", std::process::id()));
    let written = (|| {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        // It holds your Claude account's details: never readable by others.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut out = options.open(&temp)?;
        out.set_permissions(fs::metadata(file)?.permissions())?;
        out.write_all(new.as_bytes())?;
        out.sync_all()?;
        if fs::read_to_string(file)? != old {
            return Err(io::Error::other("Claude Code changed it meanwhile"));
        }
        fs::rename(&temp, file)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As Claude Code writes it: two-space indents, account details included.
    const SAVED: &str = "{\n  \"numStartups\": 412,\n  \"theme\": \"dark\",\n  \
                         \"oauthAccount\": {\n    \"emailAddress\": \"you@example.com\"\n  },\n  \
                         \"projects\": {\n    \"/src/app\": {\n      \"allowedTools\": []\n    }\n  }\n}\n";

    #[test]
    fn the_panel_is_saved_closed_once_and_nothing_else_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        fs::write(&file, SAVED).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(close_diff_panel_in(&file).unwrap());
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(
            text,
            SAVED.replacen("{\n", "{\n  \"diffSidebarOpen\": false,\n", 1),
            "one line added, as Claude would write it"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "still yours alone");
        }
        // Set now: the next start leaves it, as it does your own choice.
        assert!(!close_diff_panel_in(&file).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
        let opened = SAVED.replacen("{\n", "{\n  \"diffSidebarOpen\": true,\n", 1);
        fs::write(&file, &opened).unwrap();
        assert!(!close_diff_panel_in(&file).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), opened);
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [".claude.json"], "no temporary file or lock left");
    }

    #[test]
    fn a_missing_broken_or_locked_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        assert!(close_diff_panel_in(&file).is_err(), "Claude hasn't run yet");
        assert!(!file.exists());
        for text in ["", "{\"theme\": ", "[1, 2]", "\"text\"", "\u{feff}{}"] {
            fs::write(&file, text).unwrap();
            assert!(!close_diff_panel_in(&file).unwrap_or(false), "{text:?}");
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
        // Claude Code is saving it: the next start tries again.
        fs::write(&file, SAVED).unwrap();
        let lock = dir.path().join(".claude.json.lock");
        fs::create_dir(&lock).unwrap();
        assert!(!close_diff_panel_in(&file).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), SAVED);
        assert!(lock.is_dir(), "Claude's lock is Claude's to remove");
        fs::remove_dir(&lock).unwrap();
        assert!(close_diff_panel_in(&file).unwrap());
    }

    #[test]
    fn any_json_object_gets_the_key_and_keeps_the_rest() {
        assert_eq!(
            with_closed_panel("{}").as_deref(),
            Some("{\n  \"diffSidebarOpen\": false\n}")
        );
        assert_eq!(
            with_closed_panel(" {\"a\":1}\n").as_deref(),
            Some(" {\n  \"diffSidebarOpen\": false,\"a\":1}\n")
        );
        // A `{` inside a value isn't where the key goes.
        let braces = "{\"tip\": \"{ not here\", \"n\": [1, {\"x\": 2}]}";
        let new = with_closed_panel(braces).unwrap();
        assert!(new.starts_with("{\n  \"diffSidebarOpen\": false,\"tip\""));
        assert_eq!(with_closed_panel("{\"diffSidebarOpen\": false}"), None);
    }

    #[test]
    fn tests_never_touch_your_claude_settings() {
        assert_eq!(file(), None);
    }

    #[test]
    fn a_symlinked_file_is_changed_where_it_lives() {
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("dotfiles-claude.json");
            fs::write(&real, SAVED).unwrap();
            let link = dir.path().join(".claude.json");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(close_diff_panel_in(&link).unwrap());
            assert!(fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(fs::read_to_string(&real)
                .unwrap()
                .contains("\"diffSidebarOpen\": false"));
        }
    }
}
