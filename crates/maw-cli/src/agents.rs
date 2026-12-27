use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use clap::Subcommand;

/// Agents subcommands for `AGENTS.md` management
#[derive(Subcommand)]
pub enum AgentsCommands {
    /// Generate or update AGENTS.md with maw workflow instructions
    ///
    /// Creates or updates the AGENTS.md file with instructions for AI agents
    /// on how to use maw workspaces. If AGENTS.md already exists, this will
    /// append or update the maw section.
    Init {
        /// Overwrite existing maw section if present
        #[arg(short, long)]
        force: bool,
    },

    /// Print the maw section that would be added to AGENTS.md
    Show,
}

/// # Errors
///
/// Returns an error if the requested agent metadata operation fails.
pub fn run(cmd: &AgentsCommands) -> Result<()> {
    match cmd {
        AgentsCommands::Init { force } => init(*force),
        AgentsCommands::Show => show(),
    }
}

const MAW_SECTION_START: &str = "<!-- maw-agent-instructions-v1 -->";
const MAW_SECTION_END: &str = "<!-- end-maw-agent-instructions -->";

fn maw_instructions() -> String {
    format!(
        r#"{MAW_SECTION_START}

## Multi-Agent Workspaces with maw

This project uses maw for coordinating multiple agents with isolated git workspaces.
Each agent gets an independent working copy under `.maw/workspaces/<name>/` so edits
can happen concurrently without stomping each other.

### Quick Start

```bash
maw ws create <your-name> --from main  # Creates workspace from the local trunk
# Edit files using the absolute workspace path shown by create
# Save your work in your workspace:
maw exec <your-name> -- git add -A
maw exec <your-name> -- git commit -m "feat: what you did"
maw ws status                  # See all agent work
```

### Quick Reference

| Task | Command |
|------|---------|
| Create workspace | `maw ws create <name> --from main` |
| Check status | `maw ws status` |
| Sync stale workspace | `maw ws sync` |
| Run command in workspace | `maw exec <name> -- <command>` |
| Check a merge (dry run) | `maw ws merge <name> --into default --check` |
| Merge work | `maw ws merge <name> --into default --destroy --message "feat: ..."` |
| List conflicts | `maw ws resolve <name> --list` |
| Destroy workspace | `maw ws destroy <name>` |

**Note:** Always run commands through `maw exec <name> -- ...` in sandboxed environments
where `cd` does not persist.

### Merging

`--message` is required when stdin is not a terminal (agents, scripts, CI); without
it the merge refuses. Check first, then merge:

```bash
maw ws merge <name> --into default --check
maw ws merge <name> --into default --destroy --message "feat: what you did"
```

If your project uses an orchestrator (e.g. edict), merge through it; it runs the merge
for you after its checks.

### Session Start

Always run at the beginning of a session:

```bash
maw ws sync                    # Handle stale workspace (safe if not stale)
maw ws status                  # See all agent work
```

### During Work

```bash
maw exec <name> -- git status
maw exec <name> -- git add -A
maw exec <name> -- git commit -m "feat: ..."
```

`maw exec` runs any command in the workspace directory. Use this instead of `cd .maw/workspaces/<name> && ...` — it works reliably in sandboxed environments where cd doesn't persist.

### When Main Moves On

Merges of other workspaces never change yours. Being behind main ("stale") is
normal. Your workspace takes main's changes when you want them, or with your next
git command if that is clean and nothing is uncommitted; maw then names the files
that changed, so re-read them before editing:

```bash
maw ws sync <name>
maw ws sync <name> --undo      # back to before that sync; nothing is lost
```

If your commits conflict with main, every `maw exec <name> -- ...` prints a line
that starts with `CONFLICT:` until you resolve it. It names the files and the
command to run. You can sync again with the conflict open: it is then the one with
main as it is now, or gone if main took its change back.

A merge brings a workspace that is behind up to date first. It refuses, with
nothing changed, if that conflicts or if the workspace has uncommitted changes.

### Conflicts

Conflicts are state, not failure. List them, then pick a side with `--keep`
(a workspace name, `epoch`, `both`, or `union`; `PATH=NAME` resolves one file):

```bash
maw ws conflicts <name>                 # conflicts with main, or between workspaces
maw ws sync <name>                      # writes a conflict with main into the files
maw ws resolve <name> --list            # conflicted files in the workspace
maw ws resolve <name> --keep main       # or: --keep <name> | --keep both | --keep union
```

Then retry the merge.

### Pushing to Remote (Lead / Orchestrator)

Pushing is done by the lead or orchestrator, not by individual workers.
After merging workspaces:

```bash
maw push                       # Push branch to origin (handles bookmarks automatically)
```

If you committed directly (not via merge), advance the branch first:

```bash
maw push --advance             # Move branch to parent of working copy, then push
```

For tagged releases:

```bash
maw release v1.2.3             # Tag + push branch + push tag in one step
```

**IMPORTANT**: When maw says "Changes to push to origin:", the push is ALREADY DONE.
This reports what was pushed, not what will be pushed.
Do NOT run `git push` afterwards.

{MAW_SECTION_END}
"#
    )
}

fn init(force: bool) -> Result<()> {
    let agents_path = Path::new("AGENTS.md");
    let section = maw_instructions();

    if agents_path.exists() {
        let content = fs::read_to_string(agents_path).context("Failed to read AGENTS.md")?;

        // Check if section already exists
        if content.contains(MAW_SECTION_START) {
            if force {
                // Replace existing section
                let start_idx = content
                    .find(MAW_SECTION_START)
                    .expect("operation should succeed");
                let end_idx = content
                    .find(MAW_SECTION_END)
                    .map_or(content.len(), |i| i + MAW_SECTION_END.len());

                let new_content = format!(
                    "{}{}{}",
                    &content[..start_idx],
                    section.trim(),
                    &content[end_idx..]
                );

                fs::write(agents_path, new_content).context("Failed to write AGENTS.md")?;
                println!("Updated maw section in AGENTS.md");
            } else {
                println!("maw section already exists in AGENTS.md");
                println!("Use --force to overwrite");
                return Ok(());
            }
        } else {
            // Append section
            let new_content = format!("{content}\n{section}");
            fs::write(agents_path, new_content).context("Failed to write AGENTS.md")?;
            println!("Added maw section to AGENTS.md");
        }
    } else {
        // Create new file
        let content = format!("# Agent Guide\n\n{section}");
        fs::write(agents_path, content).context("Failed to create AGENTS.md")?;
        println!("Created AGENTS.md with maw instructions");
    }

    Ok(())
}

#[allow(clippy::unnecessary_wraps)]
fn show() -> Result<()> {
    print!("{}", maw_instructions());
    Ok(())
}
