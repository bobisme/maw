//! The [`GitRepo`] trait — the single abstraction boundary between maw and git.
//!
//! All maw crates interact with git exclusively through this trait. The trait
//! is object-safe so callers can use `dyn GitRepo` or `Box<dyn GitRepo>`.
//!
//! Method groups correspond to the git operation categories identified in the
//! maw capability assessment (~398 call sites):
//!
//! | Group        | Approx. calls | Methods                                     |
//! |-------------|---------------|---------------------------------------------|
//! | Refs         | ~60           | `read_ref`, `write_ref`, `delete_ref`, ...  |
//! | Rev-parse    | ~80           | `rev_parse`, `rev_parse_opt`                |
//! | Object read  | ~80           | `read_blob`, `read_tree`, `read_commit`     |
//! | Object write | ~40           | `write_blob`, `write_tree`, `create_commit` |
//! | Tree editing | ~20           | `edit_tree`                                 |
//! | Index        | ~15           | `read_index`, `write_index`                 |
//! | Checkout     | ~15           | `checkout_tree`                             |
//! | Status       | ~15           | `is_dirty`, `status`                        |
//! | Diff         | ~20           | `diff_trees`                                |
//! | Worktrees    | ~20           | `worktree_add/remove/list`                  |
//! | Stash        | ~15           | `stash_create`, `stash_apply`               |
//! | Push         | ~17           | `push_branch`, `push_tag`                   |
//! | Config       | ~15           | `read_config`, `write_config`               |
//! | Ancestry     | ~10           | `is_ancestor`, `merge_base`                 |

use std::path::Path;

use crate::diff_impl::NameStatusPairs;
use crate::error::GitError;
use crate::last_commit::KeptCommit;
use crate::types::{
    CommitInfo, DiffEntry, GitOid, IndexEntry, RefEdit, RefName, StatusEntry, TreeEdit, TreeEntry,
    WorktreeInfo,
};

/// The git abstraction trait used by all maw crates.
///
/// Implementations may be backed by gix (the preferred backend), a git CLI
/// shim (for gradual migration), or a test double.
///
/// # Object safety
///
/// This trait is object-safe: no generic methods, no `Self` in return position
/// outside of `Result`. Callers may use `&dyn GitRepo` or `Box<dyn GitRepo>`.
pub trait GitRepo {
    // -----------------------------------------------------------------------
    // Refs (~60 call sites)
    //
    // Replaces: git rev-parse, git update-ref, git update-ref -d,
    //           git update-ref --stdin, git for-each-ref
    // -----------------------------------------------------------------------

    /// Resolve a ref to its OID, returning `None` if the ref does not exist.
    ///
    /// Replaces: `git rev-parse <ref>` (when used to resolve a known ref name).
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn read_ref(&self, name: &RefName) -> Result<Option<GitOid>, GitError>;

    /// Create or overwrite a ref unconditionally.
    ///
    /// Replaces: `git update-ref <name> <oid>`.
    ///
    /// `log_message` is written to the reflog entry. Pass an empty string if
    /// no reflog message is needed.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn write_ref(&self, name: &RefName, oid: GitOid, log_message: &str) -> Result<(), GitError>;

    /// Delete a ref. No-op if the ref does not exist.
    ///
    /// Replaces: `git update-ref -d <name>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn delete_ref(&self, name: &RefName) -> Result<(), GitError>;

    /// Delete a ref only if it currently points at `expected` (compare-and-
    /// swap delete).
    ///
    /// Replaces: `git update-ref -d <name> <expected>`.
    ///
    /// # Errors
    /// Returns [`GitError::RefConflict`] if the ref is missing or points
    /// elsewhere (nothing is deleted), or another `GitError` if the backend
    /// operation fails.
    fn delete_ref_cas(&self, name: &RefName, expected: GitOid) -> Result<(), GitError>;

    /// Atomically apply a batch of ref updates with compare-and-swap semantics.
    ///
    /// All updates succeed or all fail. Each [`RefEdit`] carries an expected
    /// old OID; if any ref's current value differs, the entire transaction is
    /// aborted and [`GitError::RefConflict`] is returned.
    ///
    /// Replaces: `git update-ref --stdin` with `start`/`prepare`/`commit`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn atomic_ref_update(&self, edits: &[RefEdit]) -> Result<(), GitError>;

    /// List refs matching a prefix (e.g., `"refs/manifold/"`, `"refs/heads/"`).
    ///
    /// Returns `(ref_name, oid)` pairs sorted by ref name. The prefix is
    /// matched literally.
    ///
    /// Replaces: `git for-each-ref --format=... refs/some/prefix/`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn list_refs(&self, prefix: &str) -> Result<Vec<(RefName, GitOid)>, GitError>;

    // -----------------------------------------------------------------------
    // Rev-parse (~80 call sites)
    //
    // Replaces: git rev-parse <spec>
    // -----------------------------------------------------------------------

    /// Resolve a revision specification to an OID.
    ///
    /// Supports the same syntax as `git rev-parse`: commit-ish references,
    /// `HEAD~3`, `@{u}`, etc.
    ///
    /// Returns [`GitError::NotFound`] if the spec cannot be resolved.
    ///
    /// Replaces: `git rev-parse <spec>` (general revspec resolution).
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn rev_parse(&self, spec: &str) -> Result<GitOid, GitError>;

    /// Like [`rev_parse`](Self::rev_parse) but returns `None` instead of an
    /// error when the spec cannot be resolved.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn rev_parse_opt(&self, spec: &str) -> Result<Option<GitOid>, GitError>;

    // -----------------------------------------------------------------------
    // Object read (~80 call sites)
    //
    // Replaces: git cat-file blob, git ls-tree, git cat-file commit,
    //           git cat-file -t, git cat-file -p
    // -----------------------------------------------------------------------

    /// Read the contents of a blob object.
    ///
    /// Returns the raw byte content.
    ///
    /// Replaces: `git cat-file blob <oid>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn read_blob(&self, oid: GitOid) -> Result<Vec<u8>, GitError>;

    /// Read the entries of a tree object.
    ///
    /// Returns the flat list of entries (one level deep, not recursive).
    ///
    /// Replaces: `git ls-tree <oid>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn read_tree(&self, oid: GitOid) -> Result<Vec<TreeEntry>, GitError>;

    /// Read a commit object's metadata.
    ///
    /// Replaces: `git cat-file commit <oid>` / `git log -1 --format=...`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn read_commit(&self, oid: GitOid) -> Result<CommitInfo, GitError>;

    // -----------------------------------------------------------------------
    // Object write (~40 call sites)
    //
    // Replaces: git hash-object -w, git mktree, git commit-tree
    // -----------------------------------------------------------------------

    /// Write a blob to the object store and return its OID.
    ///
    /// Replaces: `git hash-object -w --stdin` / writing a blob via the
    /// object database.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn write_blob(&self, data: &[u8]) -> Result<GitOid, GitError>;

    /// Write a blob, with the repo-relative path that governs attribute-
    /// driven filters (currently: LFS clean).
    ///
    /// If `rel_path` matches a `filter=lfs` rule in `.gitattributes` AND
    /// `data` is not already an LFS pointer, this method stores the content
    /// in `.git/lfs/objects/` and returns the OID of the *pointer blob*.
    /// Otherwise it is equivalent to [`write_blob`].
    ///
    /// Always safe to call in place of `write_blob` when the caller has a
    /// repo-relative path at hand.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn write_blob_with_path(&self, data: &[u8], rel_path: &str) -> Result<GitOid, GitError> {
        let _ = rel_path;
        self.write_blob(data)
    }

    /// Write a tree object from a list of entries and return its OID.
    ///
    /// Replaces: `git mktree`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn write_tree(&self, entries: &[TreeEntry]) -> Result<GitOid, GitError>;

    /// Create a commit object and optionally update a ref to point to it.
    ///
    /// If `update_ref` is `Some`, the given ref is updated to the new commit
    /// OID after the commit is written.
    ///
    /// Replaces: `git commit-tree` + optional `git update-ref`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn create_commit(
        &self,
        tree: GitOid,
        parents: &[GitOid],
        message: &str,
        update_ref: Option<&RefName>,
    ) -> Result<GitOid, GitError>;

    // -----------------------------------------------------------------------
    // Tree editing (~20 call sites)
    //
    // Replaces: sequences of git ls-tree + git mktree for path-based edits
    // -----------------------------------------------------------------------

    /// Apply a set of edits to an existing tree and return the OID of the new tree.
    ///
    /// Edits may insert, update, or remove entries at arbitrary paths
    /// (including nested paths like `"src/lib.rs"`). Intermediate trees are
    /// created or updated as needed.
    ///
    /// Replaces: manual tree traversal + `git mktree` pipelines.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn edit_tree(&self, base: GitOid, edits: &[TreeEdit]) -> Result<GitOid, GitError>;

    // -----------------------------------------------------------------------
    // Index (~15 call sites)
    //
    // Replaces: git ls-files, git read-tree, git update-index
    // -----------------------------------------------------------------------

    /// Read the current index (staging area) entries.
    ///
    /// Replaces: `git ls-files --stage`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn read_index(&self) -> Result<Vec<IndexEntry>, GitError>;

    /// Replace the index with the given entries.
    ///
    /// Replaces: `git read-tree` + `git update-index`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn write_index(&self, entries: &[IndexEntry]) -> Result<(), GitError>;

    // -----------------------------------------------------------------------
    // Checkout (~15 call sites)
    //
    // Replaces: git checkout <branch>, git checkout <oid> -- .,
    //           git read-tree + checkout-index
    // -----------------------------------------------------------------------

    /// Check out a tree into the working directory.
    ///
    /// Materializes the tree at `oid` into `workdir`, updating the index
    /// to match. Existing working-tree files not in the tree are removed.
    ///
    /// Replaces: `git checkout <oid> -- .` / `git read-tree -u <oid>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn checkout_tree(&self, oid: GitOid, workdir: &Path) -> Result<(), GitError>;

    /// [`checkout_tree`](Self::checkout_tree), returning what it left undone
    /// on purpose: a directory holding ignored or untracked content where
    /// the target has a file is kept, not replaced (bn-13aze).
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn checkout_tree_report(
        &self,
        oid: GitOid,
        workdir: &Path,
    ) -> Result<crate::types::CheckoutReport, GitError>;

    // -----------------------------------------------------------------------
    // Status (~15 call sites)
    //
    // Replaces: git status --porcelain, git diff --quiet,
    //           git diff --cached --quiet
    // -----------------------------------------------------------------------

    /// Returns `true` if the working tree or index has uncommitted changes.
    ///
    /// Replaces: `git diff --quiet && git diff --cached --quiet` (exit code check).
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn is_dirty(&self) -> Result<bool, GitError>;

    /// Return the list of changed files with their statuses.
    ///
    /// Replaces: `git status --porcelain`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn status(&self) -> Result<Vec<StatusEntry>, GitError>;

    /// Net working-tree status **relative to HEAD**, including *staged*
    /// changes — the true `git status --porcelain` semantics.
    ///
    /// Unlike [`status()`](Self::status) (index → worktree only), this also
    /// folds in the HEAD → index (staged) diff, so a file that was
    /// `git add`-ed but whose worktree copy still equals the staged blob
    /// is reported. Required by safety-critical callers that must not lose
    /// staged work (recovery snapshots, merge snapshot, restore gating).
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn status_head_to_worktree(&self) -> Result<Vec<StatusEntry>, GitError>;

    /// Fast status: only check tracked files (index vs worktree), skip dirwalk.
    ///
    /// Much faster than [`status()`](Self::status) for large repos because it
    /// skips the directory walk for untracked files. Returns only modifications,
    /// deletions, and type changes to tracked files.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn status_tracked_only(&self) -> Result<Vec<StatusEntry>, GitError>;

    /// List untracked files (paths not in the index, not ignored).
    ///
    /// Returns repo-relative paths discovered by the directory walk that are
    /// not currently tracked. Files filtered by `.gitignore` are not included.
    ///
    /// Replaces: `git ls-files --others --exclude-standard`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn list_untracked(&self) -> Result<Vec<String>, GitError>;

    /// Count dirty tracked files using index stat cache comparison.
    ///
    /// The fastest dirty check: reads the index once, does one `stat()` per
    /// entry comparing mtime + size. No content hashing, no gix status pipeline.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn count_dirty_tracked(&self) -> Result<usize, GitError>;

    /// Read a file's blob content at a path within a commit's tree.
    ///
    /// Resolves `commit_spec` via `rev_parse` (accepts hex OIDs, refs, or any
    /// other rev spec the backend supports), descends into the commit's tree
    /// to `rel_path`, and returns the blob bytes.
    ///
    /// Returns `Ok(None)` if the path does not exist, the commit cannot be
    /// resolved, or the entry at the path is not a blob/symlink. This mirrors
    /// the `git show <commit>:<path>` behavior of "missing → None".
    ///
    /// Symlinks return their target text (matching `git show` semantics).
    ///
    /// Replaces: `git show <commit>:<path>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails for reasons other
    /// than the path or commit being missing.
    fn read_file_at_commit(
        &self,
        commit_spec: &str,
        rel_path: &Path,
    ) -> Result<Option<Vec<u8>>, GitError>;

    /// Look up the blob OID at `rel_path` within `commit`'s tree, without
    /// reading the blob's content.
    ///
    /// Returns `Ok(None)` if the commit cannot be resolved, the path does
    /// not exist at that commit, or the path resolves to a non-blob entry
    /// (tree/submodule). Mirrors [`read_file_at_commit`](Self::read_file_at_commit)
    /// semantics but is far cheaper for OID-only comparisons since no blob
    /// content is loaded — used by the merge-time "pure rewind" detector
    /// (bn-39zu), which performs a bounded walk over many ancestor commits
    /// and only needs OID equality, not bytes.
    ///
    /// Replaces: `git rev-parse <commit>:<path>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails for reasons other
    /// than the path or commit being missing.
    fn blob_oid_at_commit(
        &self,
        commit: GitOid,
        rel_path: &Path,
    ) -> Result<Option<GitOid>, GitError>;

    // -----------------------------------------------------------------------
    // Diff (~20 call sites)
    //
    // Replaces: git diff-tree --no-commit-id -r, git diff --name-status
    // -----------------------------------------------------------------------

    /// Diff two trees and return the list of changed files.
    ///
    /// If `old` is `None`, the diff is against an empty tree (i.e., all files
    /// in `new` appear as additions).
    ///
    /// Replaces: `git diff-tree -r <old> <new>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn diff_trees(&self, old: Option<GitOid>, new: GitOid) -> Result<Vec<DiffEntry>, GitError>;

    /// Diff two trees with rename detection.
    ///
    /// Like [`diff_trees`](Self::diff_trees) but matching delete+add pairs
    /// with similarity >= `similarity_pct` are collapsed into a single
    /// [`ChangeType::Renamed`] entry, preserving the original path in
    /// `from`.
    ///
    /// `similarity_pct` is clamped to `0..=100`. `100` requires exact content
    /// match (pure renames / mode-only changes). A value of `50` mirrors
    /// git's built-in rename-threshold default.
    ///
    /// Replaces: `git diff-tree -M<similarity> -r <old> <new>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn diff_trees_with_renames(
        &self,
        old: Option<GitOid>,
        new: GitOid,
        similarity_pct: u32,
    ) -> Result<Vec<DiffEntry>, GitError>;

    /// Categorized add/modify/delete pairs between a commit (or tree) and
    /// the current working tree, including untracked files.
    ///
    /// Mirrors the union of:
    /// - `git diff --name-status <base>` (committed + uncommitted vs base)
    /// - `git ls-files --others --exclude-standard` (untracked files)
    ///
    /// Used by the workspace backend's `snapshot()` to detect changes relative
    /// to a workspace's base epoch without parsing porcelain text.
    ///
    /// # Errors
    /// Returns a `GitError` if either the tree diff or worktree status fails.
    fn diff_name_status_pairs(&self, base: GitOid) -> Result<NameStatusPairs, GitError>;

    // -----------------------------------------------------------------------
    // Worktrees (~20 call sites)
    //
    // Replaces: git worktree add, git worktree remove, git worktree list
    // -----------------------------------------------------------------------

    /// Create a new linked worktree.
    ///
    /// Creates a worktree at `path` with HEAD detached at `target`.
    ///
    /// Replaces: `git worktree add --detach <path> <target>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn worktree_add(&self, name: &str, target: GitOid, path: &Path) -> Result<(), GitError>;

    /// Remove a linked worktree by name.
    ///
    /// Replaces: `git worktree remove --force <name>`. If its HEAD is a commit
    /// that nothing else has, that goes on a recovery ref first, which is
    /// returned (bn-2rwzt).
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails, or the commit cannot
    /// be kept; the worktree is still there then.
    fn worktree_remove(&self, name: &str) -> Result<Option<KeptCommit>, GitError>;

    /// Put the last commit of a worktree on a recovery ref if nothing else has
    /// it, and return that. `None` if it needs none. [`Self::worktree_add`] (over
    /// an older record of that name), [`Self::worktree_remove`] and
    /// [`Self::worktree_prune`] do this themselves.
    ///
    /// # Errors
    /// Returns [`GitError::NotFound`] if git has no record of such a worktree,
    /// and another `GitError` if the commit is not known or cannot be kept. The
    /// worktree must not be removed then.
    fn worktree_keep_last_commit(&self, name: &str) -> Result<Option<KeptCommit>, GitError>;

    /// Make sure that `commit` stays when the worktree `name` goes: returns the
    /// recovery ref it is on, `None` if a branch or a tag has it.
    ///
    /// # Errors
    /// Returns a `GitError` if the commit does not exist or cannot be kept.
    fn keep_commit(&self, name: &str, commit: GitOid) -> Result<Option<KeptCommit>, GitError>;

    /// List all worktrees (main + linked).
    ///
    /// Replaces: `git worktree list --porcelain`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn worktree_list(&self) -> Result<Vec<WorktreeInfo>, GitError>;

    /// Remove stale linked-worktree admin directories.
    ///
    /// Walks `<common-git-dir>/worktrees/<name>/` and removes each admin
    /// directory whose `gitdir` file points to a `.git` link that no longer
    /// exists on disk (e.g., the linked worktree was deleted out of band).
    ///
    /// Replaces: `git worktree prune`. As in [`Self::worktree_remove`], commits
    /// that nothing else has go on a recovery ref first; these are returned.
    /// An entry whose commit cannot be kept stays.
    ///
    /// # Errors
    /// Returns a `GitError` if the worktrees directory cannot be enumerated.
    /// Individual prune failures are best-effort and do not abort the scan.
    fn worktree_prune(&self) -> Result<Vec<KeptCommit>, GitError>;

    // -----------------------------------------------------------------------
    // Stash (~15 call sites)
    //
    // Replaces: git stash create, git stash apply
    // -----------------------------------------------------------------------

    /// Create a stash commit from the current working tree and index state
    /// without modifying them.
    ///
    /// Returns `None` if there is nothing to stash (clean working tree).
    ///
    /// Replaces: `git stash create` (no stack push, just creates the object).
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn stash_create(&self) -> Result<Option<GitOid>, GitError>;

    /// Apply a stash commit to the working tree.
    ///
    /// Does not remove the stash object. Conflicts are left as merge markers
    /// in the working tree.
    ///
    /// Replaces: `git stash apply <oid>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn stash_apply(&self, oid: GitOid) -> Result<(), GitError>;

    /// Materialize the current working tree (including untracked files) into
    /// a detached commit, without modifying the index, the worktree, or any
    /// ref.
    ///
    /// Returns `None` for a clean worktree (no changes to capture).
    ///
    /// Unlike [`stash_create`](Self::stash_create), which only snapshots the
    /// index, this captures both working-tree modifications *and* untracked
    /// files — matching `git stash create` semantics. Used by the workspace
    /// backend to maintain the materialized workspace-state ref for git
    /// inspection.
    ///
    /// Replaces: `git stash create` (when the caller needs working-tree
    /// content, not just index state).
    ///
    /// # Errors
    /// Returns a `GitError` if HEAD is missing, the worktree cannot be
    /// scanned, or the commit cannot be written.
    fn worktree_state_commit(&self, message: &str) -> Result<Option<GitOid>, GitError>;

    /// Reset the index to match HEAD, unstaging all staged changes.
    ///
    /// Working tree files are not modified — only the index is reset.
    ///
    /// Replaces: `git reset HEAD`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn unstage_all(&self) -> Result<(), GitError>;

    // -----------------------------------------------------------------------
    // Push (~17 call sites)
    //
    // Replaces: git push origin <branch>, git push origin <tag>
    // -----------------------------------------------------------------------

    /// Push a local ref to a remote.
    ///
    /// If `force` is true, the push is a force-push (`git push --force`).
    ///
    /// Replaces: `git push <remote> <local_ref>:<remote_ref>` (or `--force`).
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn push_branch(
        &self,
        remote: &str,
        local_ref: &str,
        remote_ref: &str,
        force: bool,
    ) -> Result<(), GitError>;

    /// Push a single tag to a remote.
    ///
    /// Replaces: `git push <remote> <tag>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn push_tag(&self, remote: &str, tag: &str) -> Result<(), GitError>;

    // -----------------------------------------------------------------------
    // Config (~15 call sites)
    //
    // Replaces: git config <key>, git config <key> <value>
    // -----------------------------------------------------------------------

    /// Read a git config value. Returns `None` if the key is not set.
    ///
    /// Replaces: `git config --get <key>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn read_config(&self, key: &str) -> Result<Option<String>, GitError>;

    /// Set a git config value.
    ///
    /// Replaces: `git config <key> <value>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn write_config(&self, key: &str, value: &str) -> Result<(), GitError>;

    // -----------------------------------------------------------------------
    // Ancestry (~10 call sites)
    //
    // Replaces: git merge-base --is-ancestor, git merge-base
    // -----------------------------------------------------------------------

    /// Check if `ancestor` is an ancestor of `descendant`.
    ///
    /// Returns `true` if `ancestor` is reachable from `descendant` following
    /// parent links.
    ///
    /// Replaces: `git merge-base --is-ancestor <ancestor> <descendant>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn is_ancestor(&self, ancestor: GitOid, descendant: GitOid) -> Result<bool, GitError>;

    /// Find the best common ancestor (merge base) of two commits.
    ///
    /// Returns `None` if the commits have no common ancestor.
    ///
    /// Replaces: `git merge-base <a> <b>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn merge_base(&self, a: GitOid, b: GitOid) -> Result<Option<GitOid>, GitError>;

    /// Walk commits in the range `from..to`.
    ///
    /// Returns commits reachable from `to` that are NOT reachable from
    /// `from` — matching `git rev-list from..to` semantics. When
    /// `from == to`, the range is empty.
    ///
    /// `reverse = true` returns oldest-first (suitable for rebase replay
    /// order). `reverse = false` returns newest-first.
    ///
    /// Replaces: `git rev-list [--reverse] from..to`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn walk_commits(
        &self,
        from: GitOid,
        to: GitOid,
        reverse: bool,
    ) -> Result<Vec<GitOid>, GitError>;

    /// Count commits in the range `from..to`.
    ///
    /// Returns the number of commits reachable from `to` but not from `from`,
    /// matching `git rev-list --count from..to`. When `from == to`, returns 0.
    ///
    /// Replaces: `git rev-list --count from..to`.
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn count_commits_between(&self, from: GitOid, to: GitOid) -> Result<u32, GitError>;

    // -----------------------------------------------------------------------
    // HEAD manipulation
    // -----------------------------------------------------------------------

    /// Returns `true` if HEAD is in detached state (not pointing at a named
    /// branch reference).
    ///
    /// In normal maw operation all workspaces run in detached-HEAD mode.
    /// Change-branch workspaces (created with `--change`) may have a branch
    /// ref for HEAD; the ancestor-refusal pre-flight in `sync_worktree_to_epoch`
    /// skips non-detached workspaces because the branch ref protects the
    /// commits from being orphaned by `git checkout --detach <epoch>`.
    ///
    /// # Errors
    /// Returns a `GitError` if the HEAD reference cannot be read.
    fn head_is_detached(&self) -> Result<bool, GitError>;

    /// Set HEAD to point directly at `oid` (detached HEAD).
    ///
    /// Writes a detached-HEAD reference to the current working repository
    /// (for a linked worktree, this updates the worktree's own HEAD, not
    /// the common-dir HEAD).
    ///
    /// Does NOT update the working tree or the index — pair with
    /// [`checkout_tree`](Self::checkout_tree) if worktree materialization
    /// is required.
    ///
    /// Replaces: `git update-ref --no-deref HEAD <oid>` /
    /// `git checkout --detach <oid>` (without the worktree update).
    ///
    /// # Errors
    /// Returns a `GitError` if the backend operation fails.
    fn set_head(&self, oid: GitOid) -> Result<(), GitError>;
}
