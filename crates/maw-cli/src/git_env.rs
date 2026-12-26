//! maw works on the repository of the current directory, whatever git's own
//! variables say (bn-1gy5s).
//!
//! Git sets `GIT_DIR`, `GIT_INDEX_FILE` and others for its hooks. A `maw ws
//! merge` that a hook of one workspace ran then wrote the index of the
//! repository root into that workspace: every git command maw runs, and there
//! are hundreds, took them over.

use std::process::Command;

/// What makes git use another repository, worktree, index or object store. The
/// list of `git rev-parse --local-env-vars`, which git itself clears before it
/// works on another repository, without the `GIT_CONFIG*` ones: those carry
/// settings of the user.
pub(crate) const VARIABLES: [&str; 12] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// If one of these variables is set, start this command again without them.
/// Returns if there is none; exits if that fails, since the command must not go
/// on then.
///
/// A new process, because removing a variable from a running one is `unsafe`.
pub fn restart_without_git_variables() {
    if VARIABLES.iter().all(|v| std::env::var_os(v).is_none()) {
        return;
    }
    let error = std::env::current_exe().map_or_else(|e| e, |exe| restart(Command::new(exe)));
    eprintln!("Error: {}", refusal(&error));
    std::process::exit(1);
}

/// Returns only if it failed.
fn restart(mut command: Command) -> std::io::Error {
    command.args(std::env::args_os().skip(1));
    for variable in VARIABLES {
        command.env_remove(variable);
    }
    #[cfg(unix)]
    return std::os::unix::process::CommandExt::exec(&mut command);
    #[cfg(not(unix))]
    match command.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => e,
    }
}

fn refusal(error: &std::io::Error) -> String {
    let set: Vec<&str> = VARIABLES
        .into_iter()
        .filter(|v| std::env::var_os(v).is_some())
        .collect();
    format!(
        "{} set, as in a git hook, and maw could not start again without: {error}\n  \
         To fix: env -u {} maw ...",
        set.join(", "),
        set.join(" -u ")
    )
}
