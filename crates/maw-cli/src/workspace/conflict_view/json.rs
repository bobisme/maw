//! The view as JSON: all of it, not grouped or shortened.

use std::path::PathBuf;
use std::rc::Rc;

use serde::Serialize;

use super::places::Place;
use super::{Commit, File, Kind, MAIN, OWN, View};

/// A workspace that conflicts with main.
#[derive(Debug, Serialize)]
pub struct ViewJson {
    pub workspace: String,
    /// Where its files are.
    pub path: String,
    /// `true` if a sync has written the conflicts into the files, with markers.
    /// `false` if its files are as they were: `maw ws sync` is the first step.
    pub synced: bool,
    pub files: Vec<FileJson>,
    /// Before a sync: files with uncommitted changes, which it refuses.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub uncommitted: Vec<String>,
    /// Before a sync: files that have the text of a conflict from an earlier one. The
    /// next one replaces it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub old_conflict_text: Vec<String>,
    /// Files whose conflict is resolved on disk, but not committed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<String>,
    /// Files with the text of a conflict of which maw does not know the versions.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unrecorded: Vec<String>,
    /// Files with uncommitted changes that conflict with main since an advance.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advance: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct FileJson {
    pub path: String,
    /// `text`, `binary`, `deleted_by_main`, `deleted_by_workspace`, or
    /// `file_and_directory`: one side has a file where the other has a directory.
    pub kind: &'static str,
    /// Where the side that deleted the file has it now, if it moved it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<String>,
    /// For `file_and_directory`: where that is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clash: Option<String>,
    /// The conflict markers are gone, but not the lines that maw wrote at the top.
    pub only_header: bool,
    /// The commits of main that touched the file, the newest first.
    pub main_commits: Vec<CommitJson>,
    /// Those of the workspace.
    pub workspace_commits: Vec<CommitJson>,
    /// The file is too long to tell the places.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub too_long: bool,
    /// Where both changed the same lines. Empty if the conflict is about the whole
    /// file.
    pub places: Vec<PlaceJson>,
}

#[derive(Debug, Serialize)]
pub struct PlaceJson {
    /// The first and last line in the file on disk, from 1. After a sync: the line of
    /// the conflict marker.
    pub line: Option<usize>,
    pub end_line: Option<usize>,
    /// The lines before either side changed them.
    pub base: Vec<String>,
    pub main: SideJson,
    pub workspace: SideJson,
}

#[derive(Debug, Serialize)]
pub struct SideJson {
    pub lines: Vec<String>,
    /// The commits that these lines are from, and those that changed them earlier. The
    /// newest 20 that touched the file, if that cannot be told.
    pub commits: Vec<CommitJson>,
}

#[derive(Debug, Serialize)]
pub struct CommitJson {
    pub id: String,
    pub subject: String,
    /// The workspaces that main got it from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_from: Option<String>,
}

impl View {
    pub fn to_json(&self) -> ViewJson {
        let names = |paths: &[PathBuf]| paths.iter().map(|p| p.display().to_string()).collect();
        ViewJson {
            workspace: self.workspace.clone(),
            path: self.dir.display().to_string(),
            synced: self.synced,
            files: self.files.iter().map(FileJson::of).collect(),
            uncommitted: names(&self.uncommitted),
            old_conflict_text: names(&self.old_text),
            resolved: names(&self.resolved),
            unrecorded: names(&self.unrecorded),
            advance: names(self.advance.as_ref().map_or(&[], |a| &a.paths)),
        }
    }
}

impl FileJson {
    fn of(file: &File) -> Self {
        let commits = |side: usize| file.sides[side].commits.iter().map(CommitJson::of);
        Self {
            path: file.path.display().to_string(),
            kind: match file.kind {
                Kind::Text => "text",
                Kind::Binary => "binary",
                Kind::Gone if file.clash.is_some() => "file_and_directory",
                Kind::Gone if file.sides[MAIN].content.is_none() => "deleted_by_main",
                Kind::Gone => "deleted_by_workspace",
            },
            moved_to: file
                .sides
                .iter()
                .find_map(|side| side.moved_to.as_ref())
                .map(|(path, _)| path.display().to_string()),
            clash: file.clash.as_ref().map(|path| path.display().to_string()),
            only_header: file.only_header,
            main_commits: commits(MAIN).collect(),
            workspace_commits: commits(OWN).collect(),
            too_long: file.too_long,
            places: file.places.iter().map(PlaceJson::of).collect(),
        }
    }
}

impl PlaceJson {
    fn of(place: &Place) -> Self {
        let side = |side: usize| SideJson {
            lines: place.sides[side].clone(),
            commits: place.commits[side]
                .iter()
                .map(|(commit, _)| CommitJson::of(commit))
                .collect(),
        };
        Self {
            line: place.on_disk.map(|(first, _)| first),
            end_line: place.on_disk.map(|(_, last)| last),
            base: place.base.clone(),
            main: side(MAIN),
            workspace: side(OWN),
        }
    }
}

impl CommitJson {
    fn of(commit: &Rc<Commit>) -> Self {
        Self {
            id: commit.id.clone(),
            subject: commit.subject.clone(),
            merged_from: commit.merged_from.clone(),
        }
    }
}
