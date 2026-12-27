//! After a plain `git commit` in a workspace that conflicts with main, git says
//! so (bn-25kuv). For people who do not go through `maw exec`, which says it
//! before every command.
//!
//! It is a hook in the repository's git config, which git has since 2.54. It
//! runs next to the hooks the user has, and no hook file is touched. It runs
//! after the commit and cannot stop it.
//!
//! The command names the maw that registered it by its path. A `maw` that git
//! finds on the PATH can be a file of the project. maw adds the event, which
//! makes git run the command, only if git's config has this very command.
//!
//! `git config hook.maw-conflicts.enabled false` switches it off. maw never
//! writes that setting.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

use crate::workspace;

/// The first git that runs hooks from its config. An older one ignores them.
pub const NEEDS_GIT: (u32, u32, u32) = (2, 54, 0);

/// The command that switches the hook off.
pub const SWITCH_OFF: &str = "git config hook.maw-conflicts.enabled false";

/// `maw exec` puts the conflict line that it has printed here, so that the hook
/// of a commit it runs does not repeat it.
pub const SAID: &str = "MAW_CONFLICT_SAID";

const COMMAND_KEY: &str = "hook.maw-conflicts.command";
const EVENT_KEY: &str = "hook.maw-conflicts.event";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Registered,
    /// The user does not want it.
    Off,
    Missing,
    /// Git runs it, but not with the command of this maw: another maw
    /// registered it, or somebody changed it.
    Other,
}

/// What git is to run, for the maw at this path. Says nothing if that is gone,
/// or is one without `maw hook`. Git shows what a hook writes to its standard
/// output.
///
/// The hook starts no other program, not even git: any directory of the PATH can
/// be one of the project, also the first, which git takes from `GIT_EXEC_PATH`.
/// So there is no PATH for it.
fn command_of(maw: &Path) -> Result<String> {
    let Some(maw) = maw.to_str().filter(|_| maw.is_absolute()) else {
        bail!("cannot name this maw in git's config: {}", maw.display());
    };
    let maw = format!("'{}'", maw.replace('\'', r"'\''"));
    Ok(format!(
        "test -x {maw} && PATH=/dev/null {maw} hook post-commit 2>/dev/null || true"
    ))
}

fn this_maw() -> Result<PathBuf> {
    std::env::current_exe().context("cannot tell where this maw is")
}

/// What git's config has about our hook, from all its files: the user can switch
/// it off for all repositories. Later values come last.
fn settings(root: &Path) -> Result<Vec<(String, String)>> {
    let out = git(root)
        .args(["config", "--null", "--get-regexp"])
        .arg(r"^hook\.(maw-conflicts|post-commit)\.")
        .output()
        .context("failed to run git config")?;
    // 1: there is none.
    if !out.status.success() && out.status.code() != Some(1) {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let settings = String::from_utf8_lossy(&out.stdout).into_owned();
    Ok(settings
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            // A switch without a value is on.
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            (key.to_owned(), value.to_owned())
        })
        .collect())
}

fn git(root: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(root);
    git
}

/// The value that counts: the last one.
fn last<'a>(settings: &'a [(String, String)], key: &str) -> Option<&'a str> {
    let mut values = settings.iter().rev().filter(|(k, _)| k == key);
    values.next().map(|(_, value)| value.as_str())
}

/// `command` is the one of this maw.
fn state_of(settings: &[(String, String)], command: &str) -> State {
    let is_off = |key: &str| {
        last(settings, key)
            .map(str::to_ascii_lowercase)
            .is_some_and(|v| ["false", "no", "off", "0", ""].contains(&v.as_str()))
    };
    if is_off("hook.maw-conflicts.enabled") || is_off("hook.post-commit.enabled") {
        State::Off
    } else if last(settings, EVENT_KEY) != Some("post-commit") {
        State::Missing
    } else if last(settings, COMMAND_KEY) != Some(command) {
        State::Other
    } else {
        State::Registered
    }
}

/// # Errors
///
/// Returns an error if git's config cannot be read.
pub fn state(root: &Path) -> Result<State> {
    Ok(state_of(&settings(root)?, &command_of(&this_maw()?)?))
}

/// Register the hook of this maw unless it is there or switched off. Returns
/// whether git had none before.
///
/// # Errors
///
/// Returns an error if git's config cannot be read or written, if one of its
/// files has another command that wins, or if this maw is a file of the
/// repository.
pub fn register(root: &Path) -> Result<bool> {
    let maw = this_maw()?;
    let command = command_of(&maw)?;
    let before = state_of(&settings(root)?, &command);
    if matches!(before, State::Off | State::Registered) {
        return Ok(false);
    }
    if maw.starts_with(root.canonicalize()?) {
        bail!(
            "this maw is a file of the repository itself ({}), which git must not run by itself",
            maw.display()
        );
    }
    let set = |key: &str, value: &str| -> Result<()> {
        let args = ["config", "--local", "--replace-all", key, value];
        let out = git(root).args(args).output();
        let out = out.context("failed to run git config")?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    };
    // The command first: with an event and no command, git refuses to commit.
    // And no event for a command that is not ours.
    set(COMMAND_KEY, &command)?;
    let now = settings(root)?;
    if last(&now, COMMAND_KEY) != Some(&command) {
        bail!(
            "another file of git's config sets {COMMAND_KEY}, and that wins\n  \
             To see which: git config --show-origin --get-all {COMMAND_KEY}"
        );
    }
    set(EVENT_KEY, "post-commit")?;
    Ok(before == State::Missing)
}

/// [`register`] on the way of another command: say so if it is new. A failure is
/// only logged, for example if another maw writes the config now; the next `maw
/// ws create` tries again.
pub fn register_and_say(root: &Path) {
    match register(root) {
        Ok(true) if crate::doctor::get_git_version().is_some_and(|v| v >= NEEDS_GIT) => eprintln!(
            "NOTE: from now on git warns after a commit in a workspace that conflicts with main \
             (hook 'maw-conflicts' in this repository's git config).\n  \
             To switch it off: {SWITCH_OFF}"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "could not register the git hook"),
    }
}

/// What git runs after a commit: say that this workspace conflicts with main, if
/// it does.
///
/// # Errors
///
/// Returns an error if that cannot be told.
pub fn post_commit() -> Result<()> {
    let ws_path = std::env::current_dir()?;
    let repo = maw_git::GixRepo::open(&ws_path)?;
    let root = workspace::root_of(&repo.common_dir().canonicalize()?)?;
    if let Some(line) = workspace::sync::conflict_after_commit(&root, &ws_path)?
        && std::env::var(SAID).as_deref() != Ok(&line)
    {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_goes_by_the_last_value() {
        let of = |settings: &[(&str, &str)]| {
            let settings: Vec<_> = settings
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            state_of(&settings, "x")
        };
        let command = (COMMAND_KEY, "x");
        let event = (EVENT_KEY, "post-commit");
        let enabled = "hook.maw-conflicts.enabled";
        assert_eq!(of(&[]), State::Missing);
        assert_eq!(of(&[command]), State::Missing);
        assert_eq!(of(&[command, event]), State::Registered);
        assert_eq!(of(&[command, (EVENT_KEY, "pre-push")]), State::Missing);
        let other = (COMMAND_KEY, "X");
        assert_eq!(of(&[other]), State::Missing);
        assert_eq!(of(&[other, event]), State::Other);
        assert_eq!(of(&[command, event, other]), State::Other);
        assert_eq!(of(&[other, event, command]), State::Registered);
        for off in ["false", "No", "off", "0", ""] {
            assert_eq!(of(&[command, event, (enabled, off)]), State::Off);
            assert_eq!(of(&[(enabled, off)]), State::Off, "before it is there");
            let on_again = [command, event, (enabled, off), (enabled, "true")];
            assert_eq!(of(&on_again), State::Registered);
        }
        let all_off = ("hook.post-commit.enabled", "false");
        assert_eq!(of(&[command, event, all_off]), State::Off);
    }

    #[test]
    fn the_command_names_a_path() {
        assert_eq!(
            command_of(Path::new("/a b/$(x)/it's/maw")).expect("command"),
            r"test -x '/a b/$(x)/it'\''s/maw' && PATH=/dev/null '/a b/$(x)/it'\''s/maw' hook post-commit 2>/dev/null || true"
        );
        for relative in ["maw", "./maw", "tools/maw"] {
            assert!(command_of(Path::new(relative)).is_err(), "{relative}");
        }
    }
}
