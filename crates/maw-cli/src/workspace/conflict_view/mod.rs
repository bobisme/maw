//! What `maw ws conflicts` shows about a workspace that conflicts with main
//! (bn-2xei4): for every place, what each side changed there and with which commit.
//!
//! The same before a sync, when only the replay has the conflict, and after it, when
//! its text is in the files. The layout was tested with agents, see
//! `notes/conflict-output/README.md`: they need both diffs against the version
//! before, and the commits. That says why a side has its change.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Result;
use maw_core::merge::materialize::{EPOCH_SIDE, looks_text};
use maw_core::merge::types::ConflictTree;
use maw_core::model::conflict::{Conflict, ConflictSide};
use maw_core::model::types::GitOid as BlobOid;
use maw_core::refs as manifold_refs;
use maw_git::changes::Budget;
use maw_git::{GitOid, GitRepo as _, GixRepo};

use super::conflict_state;
use super::sync::{checks, links, preview, rebase};

mod history;
mod json;
mod places;
mod text;

use history::History;
use places::{MAX_BYTES, Place, lines_of};

pub use json::ViewJson;
pub use text::shown;

/// One of the two versions of a file with a conflict.
const MAIN: usize = 0;
const OWN: usize = 1;

/// In how many commits that touched a file to look for the one that moved it.
const MAX_MOVES: usize = 20;

/// For comparing all versions of all files. See [`Budget`]. When it is used up, files
/// are shown as a whole.
const WORK: u64 = 500_000_000;

/// For each file, also if the ones before used up all. Enough for some thousand lines.
const WORK_PER_FILE: u64 = 1_000_000;

/// A workspace that conflicts with main.
pub struct View {
    workspace: String,
    dir: PathBuf,
    /// A sync has written the conflicts into the files.
    synced: bool,
    /// Before a sync: files with uncommitted changes. It refuses these.
    uncommitted: Vec<PathBuf>,
    files: Vec<File>,
    /// Files with an open conflict of which maw does not have the versions.
    unrecorded: Vec<PathBuf>,
    /// Before a sync: files that have the text of a conflict from an earlier one.
    old_text: Vec<PathBuf>,
    /// Files whose conflict is resolved on disk, but not committed.
    resolved: Vec<PathBuf>,
    /// An advance that left conflicts with uncommitted changes.
    advance: Option<Advance>,
}

struct Advance {
    paths: Vec<PathBuf>,
    /// How to finish it.
    instructions: String,
}

struct File {
    path: PathBuf,
    kind: Kind,
    base: Option<Content>,
    /// Of main and of the workspace.
    sides: [Side; 2],
    /// Where the text conflicts. Empty if the conflict is about the whole file, or if
    /// it is too long.
    places: Vec<Place>,
    /// Text that is too long to compare the versions line by line.
    too_long: bool,
    /// How all lines end: before, and of the sides. `None` if not all in the same way.
    line_ends: [Option<&'static str>; 3],
    /// Where one side has a file and the other a directory: the file itself, or a
    /// directory that it is in.
    clash: Option<PathBuf>,
    /// The markers are gone from the file on disk, the lines that maw wrote at the
    /// top are not.
    only_header: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Binary,
    /// One side deleted it, or has something else there.
    Gone,
}

/// A version of a file.
struct Content {
    oid: GitOid,
    size: usize,
    is_text: bool,
    /// `None` if it is binary or too long to be compared. It is not kept if only the
    /// places are shown.
    text: Option<Vec<u8>>,
}

impl Content {
    fn new(oid: GitOid, file: Vec<u8>) -> Self {
        let is_text = looks_text(&file);
        Self {
            oid,
            size: file.len(),
            is_text,
            text: (is_text && file.len() <= MAX_BYTES).then_some(file),
        }
    }

    fn at(repo: &GixRepo, commit: GitOid, path: &Path) -> Result<Option<Self>> {
        let Some(path) = path.to_str() else {
            return Ok(None);
        };
        let file = repo.read_blob_at_path(commit, path)?;
        Ok(file.map(|(_mode, oid, file)| Self::new(oid, file)))
    }

    /// Of no file: nothing. `None` if it is not there to be compared.
    fn text(file: Option<&Self>) -> Option<&[u8]> {
        file.map_or(Some(&[]), |file| file.text.as_deref())
    }
}

/// What one side did to a file.
struct Side {
    /// `None` if it deleted the file.
    content: Option<Content>,
    /// The commits that touched the file, the newest first.
    commits: Vec<Rc<Commit>>,
    /// If it moved the file: where it is now, and what is in it there.
    moved_to: Option<(PathBuf, Content)>,
    /// If it deleted the file: what the same commit did to others. If it moved it:
    /// only those that got a part of it.
    with_deletion: Vec<Rc<OtherFile>>,
    /// How many more files that commit changed.
    more_others: usize,
    /// If it has a directory in place of the file: the files in there.
    below: Vec<String>,
}

struct OtherFile {
    path: String,
    is_new: bool,
    /// The lines it got.
    added: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Commit {
    id: String,
    subject: String,
    /// The workspaces it was merged from.
    merged_from: Option<String>,
}

/// What [`View::of`] gets the conflicts from.
struct Source {
    tree: ConflictTree,
    /// The newest commit of main that is in the conflict.
    main: GitOid,
    synced: bool,
}

impl View {
    /// `None` if the workspace has no conflict with main.
    ///
    /// # Errors
    ///
    /// Returns an error if the workspace or its history cannot be read.
    pub fn of(
        root: &Path,
        ws_name: &str,
        ws_path: &Path,
        epoch: &str,
        default_ws: &str,
    ) -> Result<Option<Self>> {
        let state = conflict_state::effective_conflict_state(root, ws_name, ws_path)?;
        let open = state.unresolved_paths();
        let repo = GixRepo::open(ws_path)?;
        let source = Self::source(root, ws_name, ws_path, epoch, &repo, &open)?;
        let synced = source.as_ref().is_none_or(|source| source.synced);
        let mut budget = Budget::new(WORK);
        let in_files = conflict_state::conflicts_in_files(root, ws_name, ws_path, &state);
        let in_files: BTreeSet<PathBuf> = in_files.into_iter().collect();
        let (in_files, old_text) = if synced {
            (in_files, BTreeSet::new())
        } else {
            (BTreeSet::new(), in_files)
        };

        let mut files = Vec::new();
        if let Some(source) = &source {
            let of_interest: Vec<(&PathBuf, &Conflict)> = source
                .tree
                .conflicts
                .iter()
                .filter(|(path, _)| !synced || in_files.contains(*path))
                .collect();
            let paths: Vec<&Path> = of_interest.iter().map(|(p, _)| p.as_path()).collect();
            let own = links::own_commits(ws_name, &repo, source.main, &paths)?;
            let mut history = History::new(root, ws_path, &repo, source.main, default_ws, &own);
            for (path, conflict) in of_interest {
                let Some(&own) = own.get(path) else {
                    continue;
                };
                budget.allow(WORK_PER_FILE);
                history.budget.allow(WORK_PER_FILE);
                let file = File::read(&repo, &mut history, path, conflict, own, &mut budget)?;
                if let Some(mut file) = file {
                    file.find_on_disk(ws_name, ws_path, synced, &mut budget);
                    files.push(file);
                }
            }
        }
        let resolved: Vec<PathBuf> = open
            .into_iter()
            .filter(|path| synced && !in_files.contains(path))
            .collect();
        let shown = files.iter().map(|file| &file.path);
        let known: BTreeSet<&PathBuf> = shown.chain(&state.advance_paths).collect();
        let unrecorded: Vec<PathBuf> = in_files
            .into_iter()
            .filter(|path| !known.contains(path))
            .collect();
        let advance = super::advance_conflicts::read(ws_path)?
            .filter(|_| !state.advance_paths.is_empty())
            .map(|record| Advance {
                instructions: super::advance_conflicts::instructions(ws_name, &record),
                paths: state.advance_paths,
            });
        if files.is_empty() && unrecorded.is_empty() && resolved.is_empty() && advance.is_none() {
            return Ok(None);
        }
        let uncommitted = if synced {
            Vec::new()
        } else {
            let changes = checks::dirty_status_entries(ws_path)?.into_iter();
            changes.map(|change| PathBuf::from(change.path)).collect()
        };
        Ok(Some(Self {
            workspace: ws_name.to_owned(),
            dir: ws_path.to_owned(),
            synced,
            uncommitted,
            files,
            unrecorded,
            old_text: old_text.into_iter().collect(),
            resolved,
            advance,
        }))
    }

    /// The replay if a sync would do one, else what the last sync recorded.
    fn source(
        root: &Path,
        ws_name: &str,
        ws_path: &Path,
        epoch: &str,
        repo: &GixRepo,
        open: &[PathBuf],
    ) -> Result<Option<Source>> {
        let head = repo.rev_parse("HEAD")?;
        let base = manifold_refs::read_ref(root, &manifold_refs::workspace_epoch_ref(ws_name))?
            .map_or_else(|| head.to_string(), |oid| oid.as_str().to_owned());
        let is_behind = base != epoch && preview::is_behind(repo, &base, head, epoch)?;
        if is_behind && (open.is_empty() || links::can_replace(root, ws_name, ws_path, open)) {
            let replay = rebase::replay(root, ws_name, &base, epoch, ws_path, false)?;
            return Ok(replay.into_conflict_tree().map(|tree| Source {
                tree,
                main: epoch.parse().unwrap_or(head),
                synced: false,
            }));
        }
        let tree = super::resolve_structured::read_conflict_tree_sidecar(root, ws_name);
        Ok(tree.map(|tree| Source {
            tree,
            main: base.parse().unwrap_or(head),
            synced: true,
        }))
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    /// One line: how many files, and which.
    pub fn summary(&self) -> String {
        let (paths, what) = if self.is_resolved() {
            (self.all_paths(), "resolved, but not committed")
        } else {
            let resolved: Vec<String> = self.resolved.iter().map(|path| shown_path(path)).collect();
            let mut open = self.all_paths();
            open.retain(|path| !resolved.contains(path));
            (open, "conflict with main")
        };
        let names = preview::name_some(&paths);
        format!(
            "{}: {} file(s) {what}: {names}",
            self.workspace,
            paths.len()
        )
    }

    /// The first command of the way out.
    pub fn next_command(&self) -> String {
        let ws = &self.workspace;
        if self.is_resolved() {
            super::resolve_structured::commit_command(ws)
        } else if !self.uncommitted.is_empty() {
            format!(
                "maw exec {ws} -- git add -A && maw exec {ws} -- git commit -m \"<what changed>\""
            )
        } else if self.synced || self.paths().is_empty() {
            format!("maw ws resolve {ws} --list")
        } else {
            format!("maw ws sync {ws}")
        }
    }

    /// Only this file. `false` if it does not conflict.
    pub fn keep_only(&mut self, path: &Path) -> bool {
        let path = path.strip_prefix(&self.dir).unwrap_or(path);
        let path = path.strip_prefix(".").unwrap_or(path);
        self.advance = None;
        self.resolved.clear();
        self.files.retain(|file| file.path == path);
        self.unrecorded.retain(|other| other == path);
        self.old_text.retain(|other| other == path);
        !self.files.is_empty() || !self.unrecorded.is_empty()
    }

    /// All files that conflict in commits, and are not resolved.
    pub fn paths(&self) -> Vec<String> {
        let files = self.files.iter().map(|file| &file.path);
        files
            .chain(&self.unrecorded)
            .map(|path| shown_path(path))
            .collect()
    }

    /// All files for which a merge is refused: those resolved but not committed, and
    /// those of an advance too.
    pub fn all_paths(&self) -> Vec<String> {
        let advance = self.advance.iter().flat_map(|advance| &advance.paths);
        let more = self
            .resolved
            .iter()
            .chain(advance)
            .map(|path| shown_path(path));
        let paths: BTreeSet<String> = self.paths().into_iter().chain(more).collect();
        paths.into_iter().collect()
    }
}

fn shown_path(path: &Path) -> String {
    path.display().to_string()
}

impl File {
    /// `None` for a conflict between more than two versions: its text in the file
    /// says more than two diffs would.
    fn read(
        repo: &GixRepo,
        history: &mut History,
        path: &Path,
        conflict: &Conflict,
        own: GitOid,
        budget: &mut Budget,
    ) -> Result<Option<Self>> {
        let Some(Versions {
            mut base,
            contents,
            blobs,
            clash,
        }) = Versions::of(repo, conflict)?
        else {
            return Ok(None);
        };
        let from = repo.merge_base(own, history.main)?;
        let tips = [history.main, own];
        if let (Some(_), Some(from)) = (&clash, from) {
            base = Content::at(repo, from, path)?;
        }
        let mut sides = Vec::new();
        for ((tip, content), blob) in tips.into_iter().zip(contents).zip(blobs) {
            // Without the file, a side has the other thing there.
            let clash = clash.as_deref().filter(|_| content.is_none());
            let commits = history.touching(from, tip, clash.unwrap_or(path), blob);
            let below = match clash {
                Some(region) if region == path => history.files_below(tip, region),
                _ => Vec::new(),
            };
            let mut moved_to = None;
            let (mut with_deletion, mut more_others) = (Vec::new(), 0);
            if let (None, Some(newest)) = (&content, commits.first()) {
                // Newer commits can have changed what a directory in its place has.
                let (mut commit, mut new) = (newest, None);
                for older in commits.iter().take(MAX_MOVES) {
                    new = history.moved_by(older, path)?;
                    if new.is_some() {
                        commit = older;
                        break;
                    }
                }
                (with_deletion, more_others) = history.others_of(commit, path)?;
                if let Some(new) = new
                    && let Some(now) = Content::at(repo, tip, &new)?
                {
                    let texts = Content::text(base.as_ref()).zip(now.text.as_deref());
                    with_deletion = texts.map_or_else(Vec::new, |(before, now)| {
                        history.parts_of(&with_deletion, before, &new, now)
                    });
                    more_others = 0;
                    moved_to = Some((new, now));
                }
            }
            sides.push(Side {
                content,
                commits,
                moved_to,
                with_deletion,
                more_others,
                below,
            });
        }
        let Ok(mut sides) = <[Side; 2]>::try_from(sides) else {
            return Ok(None);
        };

        let [main, own] = [MAIN, OWN].map(|side| sides[side].content.as_ref());
        let versions = [base.as_ref(), main, own];
        let line_ends = versions.map(|file| line_ends(file?.text.as_deref()));
        let kind = if main.is_none() || own.is_none() {
            Kind::Gone
        } else if versions.iter().flatten().all(|file| file.is_text) {
            Kind::Text
        } else {
            Kind::Binary
        };
        let mut places = Vec::new();
        if let (Kind::Text, [Some(before), Some(main), Some(own)]) =
            (kind, versions.map(Content::text))
        {
            places = places::split(before, main, own, budget);
            for place in &mut places {
                for (side, file) in [(MAIN, main), (OWN, own)] {
                    let lines = place.at[side].clone();
                    place.commits[side] =
                        history.of_lines(from, tips[side], path, file, lines, &sides[side].commits);
                }
            }
        }
        if !places.is_empty() {
            // They have all that is shown. There can be many files.
            let [main, own] = &mut sides;
            let files = [&mut base, &mut main.content, &mut own.content];
            for file in files.into_iter().flatten() {
                file.text = None;
            }
        }
        Ok(Some(Self {
            path: path.to_owned(),
            too_long: kind == Kind::Text && places.is_empty(),
            line_ends,
            kind,
            base,
            sides,
            places,
            clash,
            only_header: false,
        }))
    }

    /// Set where the places are in the file as it is on disk, and drop those that
    /// somebody has resolved there.
    fn find_on_disk(&mut self, ws_name: &str, ws_path: &Path, synced: bool, budget: &mut Budget) {
        if self.kind != Kind::Text || (!synced && self.places.is_empty()) {
            return;
        }
        let on_disk = ws_path.join(&self.path);
        if !on_disk.symlink_metadata().is_ok_and(|file| file.is_file()) {
            return;
        }
        let Ok(file) = std::fs::read(on_disk) else {
            return;
        };
        if !synced {
            places::find_lines(&mut self.places, &lines_of(&file), budget);
            return;
        }
        if conflict_state::has_marker_of_maw(&file, ws_name) {
            places::find_markers(&mut self.places, &lines_of(&file), budget);
        } else {
            self.only_header = true;
        }
    }
}

/// The versions of a file with a conflict between two.
struct Versions<'a> {
    base: Option<Content>,
    /// Of main and of the workspace. `None` if that side deleted it.
    contents: [Option<Content>; 2],
    blobs: [Option<&'a BlobOid>; 2],
    /// See [`File::clash`]. The conflict does not have the version before then.
    clash: Option<PathBuf>,
}

impl<'a> Versions<'a> {
    fn of(repo: &GixRepo, conflict: &'a Conflict) -> Result<Option<Self>> {
        let blob = |oid: &BlobOid| -> Result<Content> {
            let oid = oid.as_str().parse()?;
            Ok(Content::new(oid, repo.read_blob(oid)?))
        };
        match conflict {
            Conflict::Content { sides, .. } | Conflict::AddAdd { sides, .. } => {
                let Some([main, own]) = two_sides(sides) else {
                    return Ok(None);
                };
                let base = match conflict {
                    Conflict::Content { base, .. } => base.as_ref().map(blob).transpose()?,
                    _ => None,
                };
                Ok(Some(Self {
                    base,
                    contents: [Some(blob(&main.content)?), Some(blob(&own.content)?)],
                    blobs: [Some(&main.content), Some(&own.content)],
                    clash: None,
                }))
            }
            Conflict::ModifyDelete {
                modifier,
                deleter,
                df_hint,
                ..
            } => {
                let kept = (Some(blob(&modifier.content)?), Some(&modifier.content));
                let (main, own) = if deleter.workspace == EPOCH_SIDE {
                    ((None, None), kept)
                } else {
                    (kept, (None, None))
                };
                let before = df_hint.is_none().then_some(&deleter.content);
                Ok(Some(Self {
                    base: before.map(blob).transpose()?,
                    contents: [main.0, own.0],
                    blobs: [main.1, own.1],
                    clash: df_hint.clone(),
                }))
            }
            Conflict::DivergentRename { .. } => Ok(None),
        }
    }
}

/// How all lines of a file end. `None` if not all in the same way.
fn line_ends(file: Option<&[u8]>) -> Option<&'static str> {
    let file = file?;
    let mut last = 0;
    let (mut lf, mut crlf) = (false, false);
    for &byte in file {
        if byte == b'\n' {
            *if last == b'\r' { &mut crlf } else { &mut lf } = true;
        }
        last = byte;
    }
    match (lf, crlf) {
        (true, false) => Some("LF"),
        (false, true) => Some("CRLF"),
        _ => None,
    }
}

/// The sides of main and of the workspace, if there are no others.
fn two_sides(sides: &[ConflictSide]) -> Option<[&ConflictSide; 2]> {
    match sides {
        [a, b] if a.workspace == EPOCH_SIDE => Some([a, b]),
        [a, b] if b.workspace == EPOCH_SIDE => Some([b, a]),
        _ => None,
    }
}
