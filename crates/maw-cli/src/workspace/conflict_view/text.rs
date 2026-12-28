//! The view as text. Conflicts are grouped by the two commits that meet, because
//! that is how they are understood; of places that collide in the same way, one is
//! shown.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use maw_core::merge::materialize::main_side;
use maw_git::changes::{Budget, changes};

use super::places::{Place, Way, lines_of, way};
use super::{Commit, Content, File, Kind, MAIN, OWN, OtherFile, Side, View};
use crate::workspace::merge::shell_quote_path;
use crate::workspace::resolve_structured::commit_command;

/// For comparing what is shown. See [`Budget`].
const WORK: u64 = 200_000_000;

/// For each change that is shown, also if the ones before used up all.
const WORK_PER_ITEM: u64 = 100_000;

/// Of how many files, and how many numbers of each, to name where else a conflict is.
const MAX_NAMES: usize = 40;

/// How much to show of each. Everything with `--file`.
struct Limits {
    /// Changed lines of a side.
    lines: usize,
    /// Ways to collide, for two commits.
    ways: usize,
    /// Commits of a side.
    commits: usize,
    /// Lines that the commit that deleted a file added to another one.
    added: usize,
    /// Characters of a line.
    width: usize,
    /// Pairs of commits.
    groups: usize,
    /// Files in the first line.
    files: usize,
    /// Files with uncommitted changes.
    uncommitted: usize,
}

const SOME: Limits = Limits {
    lines: 10,
    ways: 3,
    commits: 3,
    added: 6,
    width: 160,
    groups: 15,
    files: 40,
    uncommitted: 5,
};

const ALL: Limits = Limits {
    lines: usize::MAX,
    ways: usize::MAX,
    commits: usize::MAX,
    added: usize::MAX,
    width: usize::MAX,
    groups: usize::MAX,
    files: usize::MAX,
    uncommitted: 5,
};

/// A place, or a file that conflicts as a whole.
#[derive(Clone, Copy)]
struct Item<'a> {
    file: &'a File,
    place: Option<&'a Place>,
}

struct Writer<'a> {
    view: &'a View,
    limits: Limits,
    budget: Budget,
    out: String,
}

impl View {
    /// `only`: of how many files this is one, if it is only about one.
    pub fn to_text(&self, only: Option<usize>) -> String {
        let limits = if only.is_some() { ALL } else { SOME };
        let mut writer = Writer {
            view: self,
            limits,
            budget: Budget::new(WORK),
            out: String::new(),
        };
        if self.is_resolved() {
            writer.resolved();
            return writer.out;
        }
        if !self.paths().is_empty() {
            writer.head(only);
        }
        writer.groups();
        writer.rest();
        writer.how_to_resolve(only.is_some());
        writer.out
    }

    /// Only a commit is missing.
    pub const fn is_resolved(&self) -> bool {
        self.files.is_empty() && self.unrecorded.is_empty() && self.advance.is_none()
    }

    /// The name for the workspace's side.
    fn own_name(&self) -> &str {
        if self.workspace == "main" {
            "workspace"
        } else {
            &self.workspace
        }
    }
}

impl<'a> Writer<'a> {
    fn line(&mut self, line: &str) {
        self.out.push_str(line);
        self.out.push('\n');
    }

    fn head(&mut self, only: Option<usize>) {
        let paths = self.view.paths();
        let paths: Vec<String> = paths.iter().map(|path| shown(Path::new(path))).collect();
        let n = only.unwrap_or(paths.len());
        let ws = &self.view.workspace;
        let head = format!("{ws} conflicts with main in {n} file{}", plural(n));
        if only.is_some() {
            self.line(&format!("{head}. This is all about {}.", paths.join(", ")));
        } else if n == 1 {
            self.line(&format!("{head}: {}", paths.join(", ")));
        } else {
            self.line(&format!("{head}:"));
            let paths = few(paths, self.limits.files).join(", ");
            self.line(&format!("  {paths}"));
        }
    }

    fn resolved(&mut self) {
        let ws = &self.view.workspace;
        let list = join(&self.view.resolved, shown, ", ");
        self.line(&format!(
            "The conflicts of {ws} with main are resolved in the files, but not committed: {list}"
        ));
        self.line(&format!("To commit: {}", commit_command(ws)));
        self.line("With that commit the conflicts are resolved. Nothing else is needed.");
    }

    fn groups(&mut self) {
        let mut groups: Vec<Vec<Item<'a>>> = Vec::new();
        let mut known: HashMap<Vec<&OsStr>, usize> = HashMap::new();
        for file in self.view.files.iter().filter(|file| !file.only_header) {
            let mut add = |key: Vec<&'a OsStr>, item: Item<'a>| {
                let n = *known.entry(key).or_insert(groups.len());
                if n == groups.len() {
                    groups.push(Vec::new());
                }
                groups[n].push(item);
            };
            for place in &file.places {
                let ids = |side: usize| place.commits[side].iter().map(|(c, _)| c.id.as_ref());
                let key = ids(MAIN).chain(["with".as_ref()]).chain(ids(OWN));
                let key = key.collect();
                add(
                    key,
                    Item {
                        file,
                        place: Some(place),
                    },
                );
            }
            if file.places.is_empty() {
                let key = vec!["file".as_ref(), file.path.as_os_str()];
                add(key, Item { file, place: None });
            }
        }
        groups.sort_by_key(|items| std::cmp::Reverse(items.len()));
        let shown = groups.len().min(self.limits.groups);
        for (n, items) in groups[..shown].iter().enumerate() {
            self.group(n + 1, items);
        }
        if groups.len() > shown {
            let names = names(&groups[shown..].concat());
            self.line("");
            self.line(&format!("More places, from other commits: {names}"));
        }
    }

    fn group(&mut self, n: usize, items: &[Item<'a>]) {
        let number = format!("{n}. ");
        let pad = " ".repeat(number.len());
        self.line("");
        let first = items[0];
        let commits = [MAIN, OWN].map(|side| self.commits(first, side));
        self.sides(&number, &pad, &commits);

        let mut ways: Vec<Vec<Item<'a>>> = Vec::new();
        let mut known: HashMap<[Way; 2], usize> = HashMap::new();
        let budget = &mut self.budget;
        for item in items {
            // With `--file`, every place is shown.
            let key = item
                .place
                .filter(|_| self.limits.ways < usize::MAX && items.len() > 1)
                .and_then(|place| {
                    let path = &item.file.path;
                    let mut way = |side: usize| way(path, &place.base, &place.sides[side], budget);
                    Some([way(MAIN)?, way(OWN)?])
                });
            let n = key.map_or(ways.len(), |key| *known.entry(key).or_insert(ways.len()));
            if n == ways.len() {
                ways.push(Vec::new());
            }
            ways[n].push(*item);
        }
        if self.limits.ways < usize::MAX {
            ways.sort_by_key(|items| std::cmp::Reverse(items.len()));
        }
        // One more takes no more room than to say that there is one.
        let shown = if ways.len() <= self.limits.ways.saturating_add(1) {
            ways.len()
        } else {
            self.limits.ways
        };
        for items in &ways[..shown] {
            self.item(&pad, items[0]);
            if items.len() > 1 {
                let names = names(&items[1..]);
                self.line(&format!("{pad}  In the same way: {names}"));
            }
        }
        if ways.len() > shown {
            let names = names(&ways[shown..].concat());
            self.line(&format!("{pad}Also, in other ways: {names}"));
        }
    }

    fn item(&mut self, pad: &str, item: Item<'a>) {
        let what = match (item.place, item.file.kind) {
            (Some(place), _) => place
                .inside
                .as_ref()
                .map(|line| format!(", in: {}", shown_line(line, 90)))
                .unwrap_or_default(),
            (None, Kind::Binary) => ", binary".to_owned(),
            (None, _) if item.file.too_long => ", too long to compare line by line".to_owned(),
            _ => String::new(),
        };
        self.line(&format!("{pad}{}{what}", name(item)));
        self.budget.allow(WORK_PER_ITEM);
        let sides = [MAIN, OWN].map(|side| {
            let Some(place) = item.place else {
                return self.whole_file(item.file, side);
            };
            let mut diff = self.short_diff(&place.base, &place.sides[side]);
            let [before, sides @ ..] = item.file.line_ends;
            let now = sides[side].filter(|_| before != sides[side]);
            if let (Some(_), Some(now)) = (before, now) {
                diff.push(format!("and all lines of the file end with {now} now"));
            }
            diff
        });
        let inner = format!("{pad}  ");
        self.sides(&inner, &inner, &sides);
    }

    /// Main's lines and the workspace's, each after its name.
    fn sides(&mut self, first: &str, pad: &str, sides: &[Vec<String>; 2]) {
        let names = ["main", self.view.own_name()];
        let width = names
            .iter()
            .map(|name| name.chars().count())
            .max()
            .unwrap_or(0)
            + 1;
        let names = names.map(|name| format!("{:width$} ", format!("{name}:")));
        let blank = " ".repeat(width + 1);
        for (side, lines) in sides.iter().enumerate() {
            for (n, line) in lines.iter().enumerate() {
                let start = if side == MAIN && n == 0 { first } else { pad };
                let name = if n == 0 { &names[side] } else { &blank };
                self.line(&format!("{start}{name}{line}"));
            }
        }
    }

    fn commits(&self, item: Item<'a>, side: usize) -> Vec<String> {
        let commits: Vec<(&Rc<Commit>, usize)> = item.place.map_or_else(
            || {
                item.file.sides[side]
                    .commits
                    .iter()
                    .map(|c| (c, 0))
                    .collect()
            },
            |place| place.commits[side].iter().map(|(c, n)| (c, *n)).collect(),
        );
        if commits.is_empty() {
            return vec!["(maw did not find the commit)".to_owned()];
        }
        let many = commits.iter().filter(|(_, lines)| *lines > 0).count() > 1;
        let texts = commits.into_iter().map(|(commit, lines)| {
            let subject = shown_line(&commit.subject, self.limits.width);
            let mut text = format!("{} \"{subject}\"", &commit.id[..7.min(commit.id.len())]);
            if let Some(from) = &commit.merged_from {
                let _ = write!(text, " (merged from {from})");
            }
            if many && lines > 0 {
                let _ = write!(text, ": {lines} line{}", plural(lines));
            }
            text
        });
        few(texts.collect(), self.limits.commits)
    }

    /// What one side did, for a file that conflicts as a whole.
    fn whole_file(&mut self, file: &File, side: usize) -> Vec<String> {
        let Side {
            content,
            moved_to,
            with_deletion,
            more_others,
            below,
            ..
        } = &file.sides[side];
        if let (Some(clash), None, None) = (&file.clash, content, moved_to) {
            let clash = shown(clash);
            if below.is_empty() {
                return vec![format!("has a file at {clash}")];
            }
            let mut lines = vec![format!("has a directory at {clash}, with")];
            let below = below.iter().map(|path| shown(Path::new(path)));
            lines.extend(few(below.collect(), self.limits.added));
            return lines;
        }
        let Some(content) = content else {
            return match moved_to {
                Some(to) => self.moved(file, to, with_deletion),
                None => self.deletion(with_deletion, *more_others),
            };
        };
        let (Some(before), Some(now)) = (Content::text(file.base.as_ref()), &content.text) else {
            let verb = if file.base.is_some() {
                "changed"
            } else {
                "added"
            };
            return vec![format!("{verb} it, {} now", size(content.size))];
        };
        self.short_diff(&lines_of(before), &lines_of(now))
    }

    /// `parts`: what other files got of it.
    fn moved(
        &mut self,
        file: &File,
        (path, now): &(PathBuf, Content),
        parts: &[Rc<OtherFile>],
    ) -> Vec<String> {
        let path = shown(path);
        let before = file.base.as_ref();
        if before.is_some_and(|before| before.oid == now.oid) {
            return vec![format!("moved the file to {path}")];
        }
        let mut lines = vec![format!("moved the file to {path}, and changed it:")];
        if let (Some(before), Some(now)) = (Content::text(before), &now.text) {
            let diff = self.short_diff(&lines_of(before), &lines_of(now));
            lines.extend(diff.into_iter().map(|line| format!("  {line}")));
        } else {
            lines[0] = format!(
                "moved the file to {path}, and changed it, {} now",
                size(now.size)
            );
        }
        if !parts.is_empty() {
            lines.push("and moved a part of it, in the same commit".to_owned());
            lines.extend(self.others(parts, 0));
        }
        lines
    }

    fn deletion(&self, others: &[Rc<OtherFile>], more: usize) -> Vec<String> {
        let also = if others.is_empty() {
            ""
        } else {
            ", and in the same commit"
        };
        let mut lines = vec![format!("deleted the file{also}")];
        lines.extend(self.others(others, more));
        lines
    }

    /// `more`: how many there are besides these.
    fn others(&self, others: &[Rc<OtherFile>], more: usize) -> Vec<String> {
        let mut lines = Vec::new();
        for other in others.iter().take(3) {
            let verb = if other.is_new { "added" } else { "changed" };
            let colon = if other.added.is_empty() { "" } else { ":" };
            lines.push(format!("{verb} {}{colon}", shown(Path::new(&other.path))));
            let added = other.added.iter().map(|l| shown_line(l, self.limits.width));
            let added = few_lines(added.collect(), self.limits.added);
            lines.extend(added.into_iter().map(|line| format!("  + {line}")));
        }
        let more = more + others.len().saturating_sub(3);
        if more > 0 {
            lines.push(format!("and changed {more} more file{}", plural(more)));
        }
        lines
    }

    /// The changed lines with `-` and `+`, not more than the limit: rather whole
    /// changes than the start of all.
    fn short_diff(&mut self, old: &[String], new: &[String]) -> Vec<String> {
        let Some(changed) = changes(old, new, &mut self.budget) else {
            let (old, new) = (old.len(), new.len());
            return vec![format!("changed it, from {old} lines to {new}")];
        };
        let hunks: Vec<(&[String], &[String])> = changed
            .into_iter()
            .map(|(from, to)| (&old[from], &new[to]))
            .collect();
        if hunks.is_empty() {
            return vec!["changed only how lines end".to_owned()];
        }
        let is_same = |(a, b): (&String, &String)| a.trim_end() == b.trim_end();
        if hunks
            .iter()
            .all(|(a, b)| a.len() == b.len() && a.iter().zip(*b).all(is_same))
        {
            return vec!["changed only spaces at the end of lines, or how lines end".to_owned()];
        }
        let show = |sign: char, line: &String| {
            let line = shown_line(line, self.limits.width);
            if line.is_empty() {
                return sign.to_string();
            }
            format!("{sign} {line}")
        };
        let minus =
            |lines: &[String]| -> Vec<String> { lines.iter().map(|l| show('-', l)).collect() };
        let plus =
            |lines: &[String]| -> Vec<String> { lines.iter().map(|l| show('+', l)).collect() };
        let whole = |hunk: &(&[String], &[String])| [minus(hunk.0), plus(hunk.1)].concat();
        let limit = self.limits.lines;
        if hunks.iter().map(|(a, b)| a.len() + b.len()).sum::<usize>() <= limit {
            return hunks.iter().flat_map(whole).collect();
        }

        let all_minus = minus(
            &hunks
                .iter()
                .flat_map(|(a, _)| a.to_vec())
                .collect::<Vec<_>>(),
        );
        let all_plus = plus(
            &hunks
                .iter()
                .flat_map(|(_, b)| b.to_vec())
                .collect::<Vec<_>>(),
        );
        let (removed, added) = (all_minus.len(), all_plus.len());
        let start = |lines: &[String], sign: char, n: usize| {
            let mut start = lines[..n].to_vec();
            start.push(format!("{sign} ... and {} more lines", lines.len() - n));
            start
        };
        if removed == 0 {
            return start(&all_plus, '+', limit - 3);
        }
        if added == 0 {
            return start(&all_minus, '-', limit - 3);
        }
        if added <= limit - 3 {
            return [start(&all_minus, '-', 1), all_plus].concat();
        }
        if removed <= limit - 3 {
            return [all_minus, start(&all_plus, '+', 1)].concat();
        }
        if removed == added {
            // Lines that were changed one by one.
            let pairs = all_minus.iter().zip(&all_plus).take(3);
            let mut lines: Vec<String> = pairs.flat_map(|(a, b)| [a.clone(), b.clone()]).collect();
            lines.push(format!("... and {} more lines changed", removed - 3));
            return lines;
        }
        let mut lines = Vec::new();
        let mut shown = 0;
        for hunk in &hunks {
            if lines.len() + hunk.0.len() + hunk.1.len() > limit - 3 {
                break;
            }
            lines.extend(whole(hunk));
            shown += 1;
        }
        if shown == 0 {
            let all = whole(&hunks[0]);
            let more = removed + added - (limit - 3);
            lines = all[..limit - 3].to_vec();
            lines.push(format!("... and {more} more lines"));
        } else {
            let more: usize = hunks[shown..]
                .iter()
                .map(|(a, b)| a.len().max(b.len()))
                .sum();
            lines.push(format!("... and {more} more changed lines"));
        }
        lines
    }

    /// Files that have no place to show.
    fn rest(&mut self) {
        let header: Vec<&Path> = self
            .view
            .files
            .iter()
            .filter(|file| file.only_header)
            .map(|file| file.path.as_path())
            .collect();
        if !header.is_empty() {
            let ws = &self.view.workspace;
            let list = join(&header, shown, ", ");
            let args = join(&header, shell_quote_path, " ");
            self.line("");
            self.line(&format!(
                "Without conflict markers, but still with the lines that maw wrote at the top: {list}"
            ));
            self.line(&format!(
                "  Delete these lines, or: maw ws resolve {ws} --accept-current -- {args}"
            ));
        }
        if !self.view.unrecorded.is_empty() {
            let list = join(&self.view.unrecorded, shown, ", ");
            self.line("");
            self.line(&format!(
                "What maw knows of these is only the conflict text in them: {list}"
            ));
        }
        if !self.view.resolved.is_empty() {
            let list = join(&self.view.resolved, shown, ", ");
            self.line("");
            self.line(&format!("Resolved, but not committed: {list}"));
        }
        if let Some(advance) = &self.view.advance {
            if !self.out.is_empty() {
                self.line("");
            }
            let ws = &self.view.workspace;
            let n = advance.paths.len();
            self.line(&format!(
                "Uncommitted changes in {ws} conflict with main in {n} file{}, since maw ws advance:",
                plural(n)
            ));
            self.line(advance.instructions.trim_end());
        }
    }

    /// What the numbers are, and what an earlier sync left.
    fn about_the_files(&mut self, has_places: bool, only: bool) {
        let view = self.view;
        let ws = &view.workspace;
        let of = view.own_name();
        self.line("");
        if has_places {
            let all = if only {
                String::new()
            } else {
                format!(" All about one file: maw ws conflicts {ws} --file <file>")
            };
            let until = if view.synced { "" } else { ", before the sync" };
            self.line(&format!(
                "The numbers are lines of {of}'s files as they are now{until}.{all}"
            ));
        }
        if !view.old_text.is_empty() {
            let list = join(&view.old_text, shown, ", ");
            self.line(&format!(
                "Conflict markers of an earlier sync are still in: {list}. The next sync replaces them."
            ));
        }
        if has_places || !view.old_text.is_empty() {
            self.line("");
        }
    }

    /// How to resolve a file that conflicts as a whole.
    fn for_whole_file(&self, file: &File) -> Option<String> {
        let ws = &self.view.workspace;
        let of = self.view.own_name();
        let main = main_side(ws);
        let arg = shell_quote_path(&file.path);
        if file.kind == Kind::Binary {
            return Some(format!(
                "binary, take one side: maw ws resolve {ws} --keep {main} {arg} (or --keep {ws})"
            ));
        }
        if file.kind != Kind::Gone {
            return None;
        }
        let (gone, who, other, keep, other_keep) = if file.sides[MAIN].content.is_none() {
            (MAIN, "main", of, main, ws.as_str())
        } else {
            (OWN, of, "main", ws.as_str(), main)
        };
        let command = format!("maw ws resolve {ws} --keep {keep} {arg}");
        let side = &file.sides[gone];
        let moved_to = side.moved_to.as_ref().map(|(new, _)| shown(new));
        let clash = file.clash.as_ref().map(|clash| {
            let (has, other_has) = if *clash == file.path {
                ("directory", "file")
            } else {
                ("file", "directory")
            };
            (shown(clash), has, other_has)
        });
        Some(match (clash, moved_to) {
            (Some((clash, has, _)), Some(new)) => format!(
                "{who} moved it to {new}, and has a {has} at {clash}. First take that: {command}. {other}'s change is not in there yet, also if maw says that all is resolved: put it into {new}."
            ),
            (Some((clash, has, other_has)), None) => format!(
                "at {clash}, {who} has a {has} and {other} a {other_has}. {who}'s: {command}. {other}'s: --keep {other_keep} instead. To have both, first put {other}'s file under another name."
            ),
            (None, Some(new)) => format!(
                "{who} moved it to {new}. Put what you want of {other}'s change there, then: {command}"
            ),
            (None, None) if side.with_deletion.is_empty() => {
                format!("{who} deleted it. If that is right: {command}")
            }
            (None, None) => format!(
                "{who} deleted it. If that is right, first put what you want of {other}'s change where it belongs now. Then: {command}"
            ),
        })
    }

    fn how_to_resolve(&mut self, only: bool) {
        let view = self.view;
        let ws = &view.workspace;
        let of = view.own_name();
        let open: Vec<&File> = view.files.iter().filter(|file| !file.only_header).collect();
        if open.is_empty() && view.unrecorded.is_empty() {
            if view.advance.is_none() {
                self.line("");
                self.line(&format!("Then commit: {}", commit_command(ws)));
            }
            return;
        }
        let has_places = open.iter().any(|file| !file.places.is_empty());
        self.about_the_files(has_places, only);
        self.line("To resolve:");
        let mut step = 0;
        let mut next = || {
            step += 1;
            step
        };
        if !view.uncommitted.is_empty() {
            let files = view.uncommitted.iter().map(|path| shown(path)).collect();
            let files = few(files, self.limits.uncommitted).join(", ");
            self.line(&format!("  {}. Commit what is not committed ({files}): maw exec {ws} -- git add -A && maw exec {ws} -- git commit -m \"<what changed>\"", next()));
        }
        if !view.synced {
            self.line(&format!("  {}. maw ws sync {ws}", next()));
            self.line(&format!("     Takes in all of main and replays {of}'s commits. The files above then have conflict markers. (To go back: maw ws sync {ws} --undo)"));
        }
        self.line(&format!(
            "  {}. Edit the files so that they have what both sides want. They are in {}",
            next(),
            view.dir.display()
        ));
        // The others are resolved with a command.
        let is_edited = |file: &&File| {
            let is_elsewhere = file.sides.iter().any(|side| side.moved_to.is_some());
            file.kind != Kind::Binary && file.clash.is_none() && !is_elsewhere
        };
        if open.iter().any(is_edited) || !view.unrecorded.is_empty() {
            self.line(&format!(
                "     Between the markers are main's version, the one before (\"base\") and {of}'s."
            ));
            self.line("     Delete the markers, and the lines that maw puts at the top of the file (\"# ... conflict at ...\" and those below it with ids).");
        }
        self.line("     If something belongs into another file now, put it there, also if that file has no conflict.");
        let main = main_side(ws);
        for file in &open {
            if let Some(how) = self.for_whole_file(file) {
                self.line(&format!("     {}: {how}", shown(&file.path)));
            }
        }
        if has_places {
            self.line(&format!("     To take one side in all places of a file: maw ws resolve {ws} --keep {main} <file> (or --keep {ws}). It drops what the other side did there."));
        }
        self.line(&format!("  {}. {}", next(), commit_command(ws)));
        self.line("     With that commit the conflicts are resolved. Nothing else is needed.");
    }
}

/// A path in the text: no control characters. Commands have it with
/// [`shell_quote_path`].
pub fn shown(path: &Path) -> String {
    shown_line(&path.display().to_string(), usize::MAX)
}

fn join<T: AsRef<Path>>(paths: &[T], show: impl Fn(&Path) -> String, separator: &str) -> String {
    let paths: Vec<String> = paths.iter().map(|path| show(path.as_ref())).collect();
    paths.join(separator)
}

/// `path:12-14`
fn name(item: Item<'_>) -> String {
    let path = shown(&item.file.path);
    numbers(item).map_or_else(|| path.clone(), |lines| format!("{path}:{lines}"))
}

fn numbers(item: Item<'_>) -> Option<String> {
    let (first, last) = item.place?.on_disk?;
    Some(if first == last {
        first.to_string()
    } else {
        format!("{first}-{last}")
    })
}

/// `a.py:12,30-31, b.py:4`
fn names(items: &[Item<'_>]) -> String {
    let mut files: Vec<(&Path, Vec<String>)> = Vec::new();
    let mut known: HashMap<&Path, usize> = HashMap::new();
    for item in items {
        let path = item.file.path.as_path();
        let n = *known.entry(path).or_insert(files.len());
        if n == files.len() {
            files.push((path, Vec::new()));
        }
        files[n].1.extend(numbers(*item));
    }
    let files = files.into_iter().map(|(path, lines)| {
        let path = shown(path);
        if lines.is_empty() {
            path
        } else {
            format!("{path}:{}", few(lines, MAX_NAMES).join(","))
        }
    });
    few(files.collect(), MAX_NAMES).join(", ")
}

/// The first `n`, and how many more there are. One more is shown too.
fn few(mut items: Vec<String>, n: usize) -> Vec<String> {
    if items.len() > n.saturating_add(1) {
        let more = items.len() - n;
        items.truncate(n);
        items.push(format!("and {more} more"));
    }
    items
}

fn few_lines(mut lines: Vec<String>, n: usize) -> Vec<String> {
    if lines.len() > n.saturating_add(1) {
        let more = lines.len() - n;
        lines.truncate(n);
        lines.push(format!("... and {more} more line{}", plural(more)));
    }
    lines
}

const fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn size(bytes: usize) -> String {
    if bytes < 1000 {
        format!("{bytes} bytes")
    } else {
        format!("{}.{} kB", bytes / 1000, bytes % 1000 / 100)
    }
}

/// A line of a file, for a terminal: no control characters, and not too long.
fn shown_line(line: &str, width: usize) -> String {
    let line = line.trim_end_matches('\r');
    let mut shown = String::new();
    for c in line.chars().take(width) {
        if c.is_control() && c != '\t' {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    let more = line.chars().count().saturating_sub(width);
    if more > 0 {
        let _ = write!(shown, "... and {more} more characters");
    }
    shown
}
