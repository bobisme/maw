# Conflicts that never nest: replay from the original commits

Design for bn-1c0yx (part of bn-2xsnt). Agreed with Bob on 2026-12-26. Steps 1 and
2 (bn-2n1lm) are built: `crates/maw-cli/src/workspace/sync/links.rs` and `rebase.rs`.

## The problem

A sync that conflicts commits files with conflict markers. The next sync would
take these markers for the user's text and put markers into markers. Since
1.0.0-pre.23 maw avoids that by refusing: a workspace with an open conflict is
not synced again until it is resolved. So an open conflict blocks the workspace,
and it stays even if main has taken its change back.

In jj neither happens. We want the same:

1. Any number of syncs with an open conflict gives one conflict: the one between
   the workspace's own change and main as it is now.
2. If main stops disagreeing, the conflict is gone.
3. You can commit on top of an open conflict.
4. A resolution survives later syncs.

## The idea

**A replayed commit remembers which commit it was made from, and the next sync
starts from that one again.** The files with markers are only the display. They
are never the input of a merge.

    base ---- S            S:   the user's commit
        \
         E1 ---- S'        S':  S replayed onto main E1. Has markers.
           \
            E2 ---- S''    S'': S replayed onto main E2. Not S' replayed.

jj stores the parts of a conflict in the commit. Rebasing an open conflict from
E1 to E2 is then, in jj's notation, `E2 + (S' - E1) = E2 + ((E1 + (S - base)) -
E1)`, and jj simplifies that to `E2 + (S - base)`: a normal three-way merge that
does not mention E1 ([jj, conflict
simplification](https://docs.jj-vcs.dev/latest/technical/conflicts/)). That is
what maw's replay already computes, if it is given S instead of S'.

So maw needs no new kind of merge and no new format for conflicts, only the link
from S' to S.

### Checked

`maw ws sync --undo` (bn-ohrj3) followed by `maw ws sync` is a replay from the
original commits. A workspace with two commits changes a line that main changes
three times:

| | markers in the file | file in both commits |
|---|---|---|
| undo + sync after each of main's changes | 1, 1, 1 | the same blobs as below |
| one sync at the end | 1 | |
| main puts the line back, then undo + sync | 0 | the workspace's version |

## What is stored

One ref for each sync that leaves a conflict, `refs/manifold/conflicts/<S'>`, where
S' is the last commit that it made. It points to a commit that has a table, and as
parents the original commits, so that `git gc` keeps them:

    { "<S'>": { "source": "<S>", "open": ["src/a.rs"] } }

- If a sync leaves a conflict in any commit, there is an entry for every commit it
  made. `open` is empty for those without one. Were some of them normal commits,
  the next sync would start from another place in the middle of the history, and
  could follow renames differently than one sync at the end. If a sync leaves no
  conflict, its commits are normal ones.
- The key is a commit id. An entry says what a commit was made from, and that
  never becomes wrong. If somebody amends or rebases S' with git, the result has
  another id and no entry, and maw does not guess (see "Unknown markers").
- `source` is always a commit that maw did not make, or one on top of an open
  conflict that somebody made. Never S'.
- The base needs no entry. It is the newest commit of main that the source
  contains, which is how the replay finds it since bn-1f3ga.
- The ref is written before HEAD moves. If maw is killed in between, there is an
  entry too many, which does nothing.
- `--undo` goes back to a state that can have an open conflict. So the record of a
  sync has the files that say which are open (`conflict-tree.json` and so on) as
  they were.
- A table is written once and never changed. All tables are read, so it does not
  matter which workspace has the commit now: a restored one with another name, or one
  that was undone. `maw gc --recovery-snapshots` removes a table when `git gc` has
  deleted all commits that the sync made. So git decides whether somebody can still get
  at one of them (any ref, any reflog, any worktree), and maw does not have to know all
  the ways. Until then the table keeps the original commits.
- The files that say which conflicts are open belong to one version of main. If a
  sync or an undo was interrupted and that is not the version the workspace is based
  on, `maw ws resolve --keep` and `--list` refuse and say how to finish the sync.

## The replay

For each commit `c` of the workspace, oldest first, onto the new main `E2`. `E1`
is the main that `c` is based on.

| `c` | result |
|---|---|
| has an entry | replay its source |
| no entry, and no file with an open conflict from its parent | as today: main `E2` plus what `c` changed since `E1` |
| no entry, and some files of its parent's open conflict are as they were | the parent's result, plus what `c` changed in the other files |
| no entry, and it changed such a file but left markers in it | refuse (see "Half-resolved files") |

Only the last commit decides about the last row. If it is a commit in between, what
is below the last one does not matter for the files, and it can have markers inside
markers. It is replayed from its original too, so that does not grow.

**Row 3.** What `c` changed itself is not `c` minus its parent: main may have
taken back since what the parent's files have of it (bn-1f3ga). It is the difference
between two replays by row 2, one of the parent S' and one of `c`, both with the
markers taken for text and both based on `E1`:

    result(c) = result(S)  +  (row2(c) - row2(S'))

What comes of the markers is the same in both, so it is no difference and never gets
into a result. For a path that differs, the version of `row2(c)` is taken as it is,
merged with main or in a conflict of its own. If a file that `c` left as the sync
wrote it is among them after all, the sync refuses.

`c` counts as on top of S' as long as one of the files with a conflict is still, to
the byte, what the sync wrote. The replay of `c` gets an entry with source `c`. The
commit S' below that is not in the workspace any more then, but `c` keeps it, and with
it its own table: the next sync finds the way from `c` to S' to S.

If a merge brought two different open conflicts together, there is no one commit below
that has both. That is refused like the last row.

The second row is why a resolution survives. A file that somebody resolved to X
is a normal file on `E1`, so the result is `E2 + (X - E1)`: X, if main did not
touch these lines again. If it did, that is a new conflict, between X and main.

A safety net under all of it: the replay refuses if the workspace's side of a
conflict begins with a header that maw writes. A mistake here then stops a sync and
does not nest a conflict.

### Unknown markers

Files with markers but without an entry are possible: from an older maw, from
`git merge`, or after an amend that left markers. These are treated as today:
maw reports the conflict and does not sync the workspace until it is resolved.
Workspaces that already have nested markers are bn-17he1.

### Half-resolved files

A commit that resolves one of two conflicts in a file and leaves the other. jj
reads the markers back and works out the parts. I propose to refuse at first:
"src/a.rs is half resolved; finish it, then sync". It can come later, as step 3:
split the file by its markers into three versions and merge each.

## What changes for the user

- `maw ws sync` works with an open conflict. It says which conflicts are still
  open and which are gone.
- `maw exec <ws> -- git ...` syncs by itself under the same rule as today, only
  if the result has no conflict. So it also takes away a conflict that main has
  taken back.
- `maw ws merge` does not change: no open conflict gets into main. A workspace
  whose conflict main has taken back can be merged without another step.
- The `CONFLICT:` line and the git hook stay as they are.

## Steps

Each is useful by itself and is reviewed by itself.

1. **The links, rows 1 and 2.** An open conflict that nobody has committed on
   top of is synced any number of times. A resolved one is replayed without
   markers in the commits below it. (Built: bn-1c0yx.)
2. **Row 3.** Commits on top of an open conflict. (Built: bn-2n1lm.)
3. **Half-resolved files**, if it turns out that people do that (bn-5vqqd).

Then bn-17he1 (old nested markers) and bn-2xei4 (show both changes with their
commits), which gets simpler: the original commit is known.

## How we know that it is right

The replay oracle (bn-1f3ga) gets random histories that keep conflicts open: main
moves, moves back, renames and deletes; the workspace commits on top, resolves,
undoes. Checked after each step:

- **The way does not matter.** Syncing after each of main's changes gives the
  same files and the same conflicts as one sync at the end. This is the strongest
  check, and it needs no expected values.
- No file has nested markers.
- If main is back at the base version of a file, the workspace's version is there
  without a conflict.
- A resolution that main did not touch again is there unchanged.
- Nothing is lost: the checks of today.
- **jj as the reference.** The same history in jj 0.48 has conflicts in the same
  files, and the same content in the others. Known differences (rename detection)
  are listed, not skipped silently.

And killed at every step, as for sync and `--undo` today.

## Risks

- **The replay is the most delicate code in maw.** bn-1f3ga lost work in it. The
  change is where a commit is read from, not how files are merged, and step 1
  leaves workspaces without open conflicts on the path they are on today.
- Tests that pin today's refusal have to change:
  `open_markers_are_not_replayed` (bn-1gy5s) and `sync_loud_conflicts` (bn-mq6j).
- An older maw does not know the ref. It sees the markers and refuses, as today.

## Not chosen

- **The parts in the commit, as jj does.** Works for any number of sides, but
  needs a new kind of value in the merge engine, in every reader of a commit and
  in the resolver. maw's conflicts have two sides, main and the workspace, and
  for those the source commit says the same.
- **Read the parts back from the markers.** Not possible for binary files and
  deleted files, and wrong as soon as somebody edits near them.
- **A header in the replayed commit.** `git commit --amend` copies such headers,
  so an amended commit would claim to be the replay of something it is not, and
  the next sync would drop the amendment.
- **`--undo` and sync, automatically.** That is step 1 without the table. It ends
  with the first commit on top.
