//! Which commits made a change. If git cannot tell, the view does without.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;

use anyhow::Result;
use maw_core::merge::materialize::looks_text;
use maw_core::model::types::{GitOid as BlobOid, WorkspaceId};
use maw_core::oplog::read::walk_chain;
use maw_core::oplog::types::{OpPayload, Operation};
use maw_git::changes::{Budget, Change, changes};
use maw_git::{ChangeType, GitOid, GitRepo as _, GixRepo};

use super::places::{MAX_BYTES, lines_of};
use super::{Commit, OtherFile};
use crate::workspace::sync::links::file_at;

/// How many operations to look at for the workspaces that were merged.
const MAX_OPERATIONS: usize = 2_000;

/// How many commits of a file to follow a line through.
const MAX_STEPS: usize = 200;

/// How many commits to name for lines if it cannot be told which are theirs.
const MAX_NAMED: usize = 20;

/// Of how many files to say what a commit did to them.
const MAX_OTHERS: usize = 200;

/// For all versions of files that are read to tell what a commit did. See [`Budget`].
const WORK: u64 = 200_000_000;

/// The commit that each line of a file is from. `None`: from before the conflict.
type Blame = Rc<Vec<Option<Rc<str>>>>;

/// What each commit changed in a file, the newest first: where that was, and is.
type Steps = Rc<Vec<(Rc<Commit>, Vec<Change>)>>;

/// What a commit did to other files, and to how many more.
type Others = (Vec<Rc<OtherFile>>, usize);

pub struct History<'a> {
    repo: &'a GixRepo,
    ws_path: &'a Path,
    /// The newest commit of main that is in the conflict.
    pub main: GitOid,
    /// What a merge put on main -> the workspaces it is from.
    merged_from: HashMap<String, String>,
    commits: HashMap<String, Option<Rc<Commit>>>,
    blames: HashMap<(GitOid, PathBuf), Option<Blame>>,
    steps: HashMap<(GitOid, PathBuf), Steps>,
    /// Commit -> the files that it moved, from the old name to the new one.
    moved: HashMap<String, Rc<HashMap<PathBuf, PathBuf>>>,
    others: HashMap<String, Rc<Others>>,
    pub budget: Budget,
}

impl<'a> History<'a> {
    pub fn new(
        root: &Path,
        ws_path: &'a Path,
        repo: &'a GixRepo,
        main: GitOid,
        default_ws: &str,
        own: &BTreeMap<PathBuf, GitOid>,
    ) -> Self {
        let bases: HashSet<GitOid> = own
            .values()
            .filter_map(|own| repo.merge_base(*own, main).ok().flatten())
            .collect();
        Self {
            repo,
            ws_path,
            main,
            merged_from: merged_from(root, repo, default_ws, &bases),
            commits: HashMap::new(),
            blames: HashMap::new(),
            steps: HashMap::new(),
            moved: HashMap::new(),
            others: HashMap::new(),
            budget: Budget::new(WORK),
        }
    }

    fn git(&self, args: &[&OsStr]) -> Option<String> {
        let mut git = Command::new("git");
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
            git.env_remove(name);
        }
        let out = git
            .args(["--literal-pathspecs", "-c", "blame.ignoreRevsFile="])
            .args(args)
            .current_dir(self.ws_path)
            .stdin(Stdio::null())
            .output();
        match out {
            Ok(out) if out.status.success() => {
                Some(String::from_utf8_lossy(&out.stdout).into_owned())
            }
            Ok(out) => {
                let error = String::from_utf8_lossy(&out.stderr).into_owned();
                tracing::debug!(?args, error, "git failed");
                None
            }
            Err(error) => {
                tracing::debug!(?args, %error, "git did not start");
                None
            }
        }
    }

    fn commit(&mut self, id: &str) -> Option<Rc<Commit>> {
        if let Some(known) = self.commits.get(id) {
            return known.clone();
        }
        let commit = id
            .parse()
            .ok()
            .and_then(|oid| self.repo.read_commit(oid).ok())
            .map(|commit| {
                Rc::new(Commit {
                    id: id.to_owned(),
                    subject: commit.message.lines().next().unwrap_or_default().to_owned(),
                    merged_from: self.merged_from.get(id).cloned(),
                })
            });
        self.commits.insert(id.to_owned(), commit.clone());
        commit
    }

    /// The commits after `from`, up to `tip`, that touched the file. The newest first.
    /// If the side has it under another name: the one that made this `blob`.
    pub fn touching(
        &mut self,
        from: Option<GitOid>,
        tip: GitOid,
        path: &Path,
        blob: Option<&BlobOid>,
    ) -> Vec<Rc<Commit>> {
        let range = range(from, tip);
        let args = ["rev-list", &range, "--"].map(OsStr::new);
        let mut ids = self.git(&[&args[..], &[path.as_os_str()]].concat());
        if ids.as_ref().is_none_or(|ids| ids.trim().is_empty())
            && let Some(blob) = blob
        {
            let object = format!("--find-object={}", blob.as_str());
            let args = [
                "log",
                "--no-show-signature",
                "--format=%H",
                "-1",
                &object,
                &range,
            ];
            ids = self.git(&args.map(OsStr::new));
        }
        ids.iter()
            .flat_map(|ids| ids.lines())
            .filter_map(|id| self.commit(id))
            .collect()
    }

    /// The commits that `lines` of the file are from, and how many of the lines. With 0
    /// lines: those that changed them earlier. If that cannot be told, or a side has no
    /// lines there: the newest of all that touched the file.
    pub fn of_lines(
        &mut self,
        from: Option<GitOid>,
        tip: GitOid,
        path: &Path,
        file: &[u8],
        lines: Range<usize>,
        touching: &[Rc<Commit>],
    ) -> Vec<(Rc<Commit>, usize)> {
        let all = || {
            let newest = touching.iter().take(MAX_NAMED);
            newest.map(|c| (Rc::clone(c), 0)).collect()
        };
        if touching.len() == 1 || lines.is_empty() {
            return all();
        }
        let blame = self.blame(from, tip, path, file, touching.len());
        let blame = blame.and_then(|blame| blame.get(lines.clone()).map(<[_]>::to_vec));
        let mut found: HashMap<Rc<str>, usize> = HashMap::new();
        for id in blame.into_iter().flatten().flatten() {
            *found.entry(id).or_default() += 1;
        }
        if found.is_empty() {
            return all();
        }
        for commit in changed_by(&self.steps(tip, path, touching), lines) {
            found.entry(commit.id.as_str().into()).or_default();
        }
        // The newest first.
        let mut named = Vec::new();
        for commit in touching.iter().take(MAX_STEPS) {
            if let Some(n) = found.remove(commit.id.as_str()) {
                named.push((Rc::clone(commit), n));
            }
        }
        let mut rest: Vec<(Rc<str>, usize)> = found.into_iter().collect();
        rest.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (id, n) in rest {
            named.extend(self.commit(&id).map(|commit| (commit, n)));
        }
        named
    }

    /// What each of these commits changed in the file. Only as far as each has the
    /// next one's version before it: not beyond a merge of two histories.
    fn steps(&mut self, tip: GitOid, path: &Path, touching: &[Rc<Commit>]) -> Steps {
        let key = (tip, path.to_owned());
        if let Some(known) = self.steps.get(&key) {
            return Rc::clone(known);
        }
        let repo = self.repo;
        let lines_at = |commit: GitOid, budget: &mut Budget| {
            let file = file_at(repo, commit, path).ok().flatten();
            file.filter(|file| file.len() <= MAX_BYTES && budget.take(file.len() / 16))
                .map(|file| lines_of(&file))
        };
        let mut steps = Vec::new();
        let mut after = lines_at(tip, &mut self.budget);
        for commit in touching.iter().take(MAX_STEPS) {
            let Ok(id) = commit.id.parse() else { break };
            let is_next = lines_at(id, &mut self.budget) == after;
            let (Some(now), true) = (&after, is_next) else {
                break;
            };
            let parent = self.repo.read_commit(id).ok();
            let parent = parent.and_then(|commit| commit.parents.first().copied());
            let before = parent.and_then(|parent| lines_at(parent, &mut self.budget));
            let old = before.as_deref().unwrap_or_default();
            let Some(changed) = changes(old, now, &mut self.budget) else {
                break;
            };
            steps.push((Rc::clone(commit), changed));
            after = before;
        }
        let steps = Rc::new(steps);
        self.steps.insert(key, Rc::clone(&steps));
        steps
    }

    /// `None` if `file` is not what the commit has, or if it is too much work.
    /// `versions`: how many there are of it.
    fn blame(
        &mut self,
        from: Option<GitOid>,
        tip: GitOid,
        path: &Path,
        file: &[u8],
        versions: usize,
    ) -> Option<Blame> {
        let key = (tip, path.to_owned());
        if let Some(known) = self.blames.get(&key) {
            return known.clone();
        }
        let is_same = self.budget.take(file.len() / 16 * (versions + 1))
            && file_at(self.repo, tip, path).is_ok_and(|now| now.as_deref() == Some(file));
        let blame = is_same
            .then(|| {
                let range = range(from, tip);
                // Textconv would run a command from the config.
                let args = ["blame", "--no-textconv", "--porcelain", &range, "--"];
                let args = args.map(OsStr::new);
                self.git(&[&args[..], &[path.as_os_str()]].concat())
            })
            .flatten()
            .map(|text| Rc::new(parse_blame(&text)));
        self.blames.insert(key, blame.clone());
        blame
    }

    /// The trees before and after a commit.
    fn trees_of(&self, commit: &Commit) -> Result<(Option<GitOid>, GitOid)> {
        let commit = self.repo.read_commit(commit.id.parse()?)?;
        let parent = match commit.parents.first() {
            Some(parent) => Some(self.repo.read_commit(*parent)?.tree_oid),
            None => None,
        };
        Ok((parent, commit.tree_oid))
    }

    /// Where the commit that deleted `path` moved the file to. The same similarity
    /// counts as in a sync.
    pub fn moved_by(&mut self, commit: &Commit, path: &Path) -> Result<Option<PathBuf>> {
        if let Some(known) = self.moved.get(&commit.id) {
            return Ok(known.get(path).cloned());
        }
        let (before, after) = self.trees_of(commit)?;
        let mut moved = HashMap::new();
        for entry in self.repo.diff_trees_with_renames(before, after, 50)? {
            if let ChangeType::Renamed { from } = entry.change_type {
                // The first one, if there are more.
                moved
                    .entry(PathBuf::from(from))
                    .or_insert_with(|| PathBuf::from(entry.path));
            }
        }
        let new = moved.get(path).cloned();
        self.moved.insert(commit.id.clone(), Rc::new(moved));
        Ok(new)
    }

    /// The files that `commit` has in a directory.
    pub fn files_below(&self, commit: GitOid, dir: &Path) -> Vec<String> {
        let commit = commit.to_string();
        let args = [
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            "--full-tree",
            &commit,
            "--",
        ];
        let names = self.git(&[&args.map(OsStr::new)[..], &[dir.as_os_str()]].concat());
        let names = names.unwrap_or_default();
        let names = names.split('\0').filter(|name| !name.is_empty());
        names.map(str::to_owned).collect()
    }

    /// What a commit did to other files than `path`.
    pub fn others_of(&mut self, commit: &Commit, path: &Path) -> Result<Others> {
        let all = if let Some(known) = self.others.get(&commit.id) {
            Rc::clone(known)
        } else {
            let all = Rc::new(self.read_others(commit)?);
            self.others.insert(commit.id.clone(), Rc::clone(&all));
            all
        };
        let (files, more) = &*all;
        let others = files.iter().filter(|other| Path::new(&other.path) != path);
        Ok((others.cloned().collect(), *more))
    }

    fn read_others(&mut self, commit: &Commit) -> Result<Others> {
        let (before, after) = self.trees_of(commit)?;
        let mut entries = self.repo.diff_trees(before, after)?;
        entries.retain(|entry| !entry.new_oid.is_zero());
        let more = entries.len().saturating_sub(MAX_OTHERS);
        entries.truncate(MAX_OTHERS);
        let mut others = Vec::new();
        for entry in entries {
            let read = |oid: GitOid, budget: &mut Budget| {
                if oid.is_zero() {
                    return Some(Vec::new());
                }
                // A submodule has no content here.
                let size = usize::try_from(self.repo.object_size(oid).ok()?).ok()?;
                if size > MAX_BYTES || !budget.take(size / 16) {
                    return None;
                }
                self.repo
                    .read_blob(oid)
                    .ok()
                    .filter(|file| looks_text(file))
            };
            let mut added = Vec::new();
            let old = read(entry.old_oid, &mut self.budget);
            if let (Some(old), Some(new)) = (old, read(entry.new_oid, &mut self.budget)) {
                let (old, new) = (lines_of(&old), lines_of(&new));
                let changed = changes(&old, &new, &mut self.budget);
                for (_, lines) in changed.unwrap_or_default() {
                    added.extend(new[lines].iter().filter(|l| !l.trim().is_empty()).cloned());
                }
            }
            others.push(Rc::new(OtherFile {
                is_new: entry.old_oid.is_zero(),
                path: entry.path,
                added,
            }));
        }
        Ok((others, more))
    }

    /// Only what other files got of a file that is `now` at `new`, and lacks there.
    pub fn parts_of(
        &mut self,
        others: &[Rc<OtherFile>],
        before: &[u8],
        new: &Path,
        now: &[u8],
    ) -> Vec<Rc<OtherFile>> {
        let lines = others.iter().flat_map(|other| &other.added);
        let size: usize = lines.map(|line| line.len() + 1).sum();
        if !self.budget.take((size + before.len() + now.len()) / 16) {
            return Vec::new();
        }
        let trimmed = |file: &[u8]| -> HashSet<String> {
            let lines = lines_of(file).into_iter();
            lines.map(|line| line.trim().to_owned()).collect()
        };
        let (before, now) = (trimmed(before), trimmed(now));
        let is_part = |line: &&String| before.contains(line.trim()) && !now.contains(line.trim());
        let others = others.iter().filter(|other| Path::new(&other.path) != new);
        others
            .map(|other| OtherFile {
                path: other.path.clone(),
                is_new: other.is_new,
                added: other.added.iter().filter(is_part).cloned().collect(),
            })
            .filter(|other| !other.added.is_empty())
            .map(Rc::new)
            .collect()
    }
}

fn range(from: Option<GitOid>, tip: GitOid) -> String {
    from.map_or_else(|| tip.to_string(), |from| format!("{from}..{tip}"))
}

/// The commits that changed these lines, or what they were before.
fn changed_by(steps: &[(Rc<Commit>, Vec<Change>)], mut lines: Range<usize>) -> Vec<Rc<Commit>> {
    let mut found = Vec::new();
    for (commit, changed) in steps {
        if lines.is_empty() {
            break;
        }
        let first = changed.partition_point(|(_, new)| new.end <= lines.start);
        let end = changed.partition_point(|(_, new)| new.start < lines.end);
        let before = |line: usize, n: usize| match n.checked_sub(1).map(|n| &changed[n]) {
            Some((old, new)) => old.end + (line - new.end),
            None => line,
        };
        if first >= end {
            lines = before(lines.start, first)..before(lines.end, first);
            continue;
        }
        found.push(Rc::clone(commit));
        let (old, new) = &changed[first];
        let start = if new.start <= lines.start {
            old.start
        } else {
            before(lines.start, first)
        };
        let (old, new) = &changed[end - 1];
        let end = if new.end >= lines.end {
            old.end
        } else {
            before(lines.end, end)
        };
        lines = start..end;
    }
    found
}

/// The commit of every line, from `git blame --porcelain`.
fn parse_blame(text: &str) -> Vec<Option<Rc<str>>> {
    let mut lines = Vec::new();
    let mut before = HashSet::new();
    let mut known: HashMap<&str, Rc<str>> = HashMap::new();
    let mut commit = "";
    for line in text.lines() {
        if line.starts_with('\t') {
            lines.push(commit);
        } else if line == "boundary" {
            before.insert(commit);
        } else if let Some(id) = line
            .split(' ')
            .next()
            .filter(|id| matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            commit = id;
        }
    }
    lines
        .into_iter()
        .map(|id| {
            let is_new = !before.contains(id);
            is_new.then(|| Rc::clone(known.entry(id).or_insert_with(|| id.into())))
        })
        .collect()
}

/// What each merge after `bases` put on main, and the workspaces it is from.
fn merged_from(
    root: &Path,
    repo: &GixRepo,
    default_ws: &str,
    bases: &HashSet<GitOid>,
) -> HashMap<String, String> {
    let Ok(default_ws) = WorkspaceId::new(default_ws) else {
        return HashMap::new();
    };
    let is_older = |op: &Operation| match &op.payload {
        OpPayload::Merge { epoch_before, .. } => {
            epoch_before.as_str().parse().is_ok_and(|before| {
                bases
                    .iter()
                    .all(|base| repo.is_ancestor(before, *base).unwrap_or(false))
            })
        }
        _ => false,
    };
    let operations = walk_chain(root, &default_ws, Some(MAX_OPERATIONS), Some(&is_older))
        .inspect_err(|error| tracing::debug!(%error, "no merge history"))
        .unwrap_or_default();
    operations
        .into_iter()
        .filter_map(|(_, op)| match op.payload {
            OpPayload::Merge {
                sources,
                epoch_after,
                ..
            } => {
                let names: Vec<&str> = sources.iter().map(WorkspaceId::as_str).collect();
                Some((epoch_after.as_str().to_owned(), names.join(", ")))
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::{Commit, changed_by, parse_blame};

    #[test]
    fn lines_are_followed_through_the_commits() {
        let commit = |id: &str| {
            Rc::new(Commit {
                id: id.to_owned(),
                subject: String::new(),
                merged_from: None,
            })
        };
        // The newest first. c: line 5 is another one. b: two new lines at the top.
        // a: line 1 (3 after b) and lines 2 to 3 (4 to 5) are others.
        let steps = [
            (commit("c"), vec![(5..6, 5..6)]),
            (commit("b"), vec![(0..0, 0..2)]),
            (commit("a"), vec![(1..2, 1..2), (3..5, 3..4)]),
        ];
        let by = |lines| -> Vec<String> {
            let commits = changed_by(&steps, lines);
            commits.iter().map(|commit| commit.id.clone()).collect()
        };
        assert_eq!(by(5..6), ["c", "a"]);
        assert_eq!(by(3..4), ["a"]);
        assert_eq!(by(0..1), ["b"]);
        assert_eq!(by(1..4), ["b", "a"]);
        assert_eq!(by(2..3), [""; 0]);
        assert_eq!(by(4..5), [""; 0]);
        assert_eq!(by(9..12), [""; 0]);
        assert_eq!(by(0..12), ["c", "b", "a"]);
    }

    #[test]
    fn lines_from_before_have_no_commit() {
        let [old, new] = ["a".repeat(40), "b".repeat(40)];
        let text = format!(
            "{old} 1 1 1\nauthor A\nboundary\nfilename f\n\t{new} is not a header\n\
             {new} 2 2 2\nauthor B\nfilename f\n\tboundary\n{new} 3 3\n\t\n{old} 2 4 1\n\tlast\n"
        );
        let new = Some(Rc::from(new));
        assert_eq!(parse_blame(&text), [None, new.clone(), new, None]);
    }
}
