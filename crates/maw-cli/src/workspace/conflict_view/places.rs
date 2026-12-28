//! Where three versions of a text conflict, and where that is on disk.

use std::collections::HashSet;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;

use maw_core::merge::materialize::{MAIN_LABEL, OLD_MAIN_LABEL};
use maw_git::changes::{Budget, changes};
use maw_git::merge::{MergeResult, merge_text};

use super::{Commit, MAIN, OWN};

/// Longer files, in bytes, are not compared line by line.
pub const MAX_BYTES: usize = 4_000_000;

/// Of a file with more places than that, none is told.
const MAX_PLACES: usize = 10_000;

/// Longer changes, in bytes, are not compared with those of other places.
const MAX_WAY: usize = 20_000;

/// How much of the line that a function starts with to keep, in characters.
const MAX_INSIDE: usize = 200;

/// One place where both sides changed the same lines: the whole changes that meet
/// there. A sync can put less than that between the markers.
#[derive(Debug, Default)]
pub struct Place {
    pub base: Vec<String>,
    /// Of main and of the workspace.
    pub sides: [Vec<String>; 2],
    /// Where these lines are in the version of each side, counted from 0.
    pub at: [Range<usize>; 2],
    /// The commits that these lines are from, and how many of them.
    pub commits: [Vec<(Rc<Commit>, usize)>; 2],
    /// The first and last line on disk, counted from 1: those of the workspace, or
    /// the conflict marker if a sync has written one.
    pub on_disk: Option<(usize, usize)>,
    /// The line that the function starts with, or whatever is around the place.
    pub inside: Option<String>,
}

pub fn lines_of(file: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(file)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The conflicts of a merge of these versions. None if that is too much work, or if
/// there are too many.
pub fn split(base: &[u8], main: &[u8], own: &[u8], budget: &mut Budget) -> Vec<Place> {
    if [base, main, own].iter().any(|file| file.len() > MAX_BYTES) {
        return Vec::new();
    }
    let files = [base, main, own].map(lines_of);
    let [base_lines, main_lines, own_lines] = &files;
    let before = budget.left();
    let Some(mut places) = meeting_changes(base_lines, [main_lines, own_lines], budget) else {
        return Vec::new();
    };
    // The merge makes the same comparisons again.
    let again = usize::try_from(budget.since(before)).unwrap_or(usize::MAX);
    if !budget.take(again) {
        return Vec::new();
    }
    let label = unused_label(&files);
    if let Ok(MergeResult::Conflict(merged)) = merge_text(base, main, own, &label, "", "") {
        // Changes that only touch can be merged.
        keep_marked(&mut places, &lines_of(&merged), &[&label], budget);
    }
    if places.len() > MAX_PLACES {
        return Vec::new();
    }
    if places.is_empty() {
        // The versions merge now, but one of the commits did not.
        let all = 0..base_lines.len();
        let sides = [0..main_lines.len(), 0..own_lines.len()];
        let versions = [main_lines.as_slice(), own_lines];
        let heads = heads(own_lines);
        places.push(Place::new(&base_lines[all], versions, sides, &heads));
    }
    for place in &mut places {
        place.on_disk = None;
    }
    places
}

/// A label that no conflict marker in these files has.
fn unused_label(files: &[Vec<String>; 3]) -> String {
    let markers = files
        .iter()
        .flatten()
        .filter_map(|line| line.strip_prefix(MARKER));
    let used: HashSet<&str> = markers.map(str::trim_end).collect();
    (0..=used.len())
        .map(|n| format!("maw{n}"))
        .find(|label| !used.contains(label.as_str()))
        .unwrap_or_default()
}

/// Where a change of one side overlaps or touches one of the other. Not if both did
/// the same.
fn meeting_changes(
    base: &[String],
    versions: [&[String]; 2],
    budget: &mut Budget,
) -> Option<Vec<Place>> {
    let hunks = [
        changes(base, versions[MAIN], budget)?,
        changes(base, versions[OWN], budget)?,
    ];
    let mut all: Vec<Range<usize>> = hunks.iter().flatten().map(|(old, _)| old.clone()).collect();
    all.sort_by_key(|old| (old.start, old.end));
    let mut parts: Vec<Range<usize>> = Vec::new();
    for old in all {
        match parts.last_mut() {
            Some(part) if old.start <= part.end => part.end = part.end.max(old.end),
            _ => parts.push(old),
        }
    }
    let heads = heads(versions[OWN]);
    let mut places = Vec::new();
    for part in parts {
        let at = [MAIN, OWN].map(|side| {
            // Every hunk is in the part as a whole, or not at all.
            let end_of = |line: usize, with: bool| {
                let before = hunks[side].partition_point(|(old, _)| {
                    old.end < line || (old.end == line && (with || old.start < line))
                });
                let last = before.checked_sub(1).map(|last| &hunks[side][last]);
                last.map_or(line, |(old, new)| line - old.end + new.end)
            };
            end_of(part.start, false)..end_of(part.end, true)
        });
        let place = Place::new(&base[part], versions, at, &heads);
        let [main, own] = &place.sides;
        if main != own && *main != place.base && *own != place.base {
            places.push(place);
        }
    }
    Some(places)
}

impl Place {
    fn new(
        base: &[String],
        versions: [&[String]; 2],
        at: [Range<usize>; 2],
        heads: &[usize],
    ) -> Self {
        Self {
            base: base.to_vec(),
            sides: [MAIN, OWN].map(|side| versions[side][at[side].clone()].to_vec()),
            inside: inside(
                versions[OWN],
                heads,
                at[OWN].start,
                versions[OWN].get(at[OWN].start),
            ),
            at,
            ..Self::default()
        }
    }
}

/// The start of a conflict marker.
const MARKER: &str = "<<<<<<< ";

fn is_same(a: &str, b: &str) -> bool {
    a.trim_end_matches('\r') == b.trim_end_matches('\r')
}

/// Where `part` ends in `lines`, looking from the line `from` on. `None` if it is not
/// there, or if that is too much work.
fn end_of(lines: &[String], part: &[String], from: usize, budget: &mut Budget) -> Option<usize> {
    for start in from..=lines.len().checked_sub(part.len())? {
        let mut n = 0;
        while let (Some(a), Some(b)) = (part.get(n), lines.get(start + n)) {
            if !budget.take(1 + a.len().min(b.len()) / 32) {
                return None;
            }
            if !is_same(a, b) {
                break;
            }
            n += 1;
        }
        if n == part.len() {
            return Some(start + n);
        }
    }
    None
}

/// The lines from `from` up to one that starts with `end`.
fn up_to<'a>(
    file: &'a [String],
    from: usize,
    end: &str,
    budget: &mut Budget,
) -> Option<&'a [String]> {
    let rest = &file[from.min(file.len())..];
    let n = rest
        .iter()
        .take_while(|line| !line.starts_with(end))
        .count();
    budget.take(n + 1).then_some(&rest[..n])
}

/// Only the places that have a marker with one of these labels in `file`. All, if the
/// text at a marker is of none of them: somebody changed it. All too, if to look for
/// them is too much work.
fn keep_marked(places: &mut Vec<Place>, file: &[String], labels: &[&str], budget: &mut Budget) {
    let heads = heads(file);
    // The place of the last marker, and up to where in main's lines and in the ones
    // before. A place can have more than one marker.
    let mut last = (0, [0, 0]);
    let mut is_known = true;
    let mut marked = vec![false; places.len()];
    for (n, line) in file.iter().enumerate() {
        let label = line.strip_prefix(MARKER).map(str::trim_end);
        if !label.is_some_and(|label| labels.contains(&label)) {
            continue;
        }
        let main = up_to(file, n + 1, "|||||||", budget);
        let base = main.and_then(|main| up_to(file, n + main.len() + 2, "=======", budget));
        let (Some(main), Some(base)) = (main, base) else {
            is_known = false;
            break;
        };
        let found = (last.0..places.len()).find_map(|i| {
            let from = if i == last.0 { last.1 } else { [0, 0] };
            let main = end_of(&places[i].sides[MAIN], main, from[0], budget)?;
            let base = end_of(&places[i].base, base, from[1], budget)?;
            Some((i, [main, base]))
        });
        let Some(found) = found else {
            is_known = false;
            continue;
        };
        last = found;
        let i = found.0;
        if !marked[i] {
            marked[i] = true;
            let place = &mut places[i];
            let first = place.sides[OWN].first().or_else(|| place.base.first());
            place.inside = inside(file, &heads, n, first);
            place.on_disk = Some((n + 1, n + 1));
        }
    }
    if is_known {
        let mut marked = marked.into_iter();
        places.retain(|_| marked.next().unwrap_or(true));
    }
}

/// The lines that git too takes for the start of a function.
fn heads(lines: &[String]) -> Vec<usize> {
    let is_head = |c: char| c.is_alphabetic() || c == '_' || c == '$';
    let heads = lines.iter().enumerate();
    let heads = heads.filter(|(_, line)| line.starts_with(is_head));
    heads.map(|(n, _)| n).collect()
}

/// The start of the function around line `at`, which has the text `line`.
fn inside(lines: &[String], heads: &[usize], at: usize, line: Option<&String>) -> Option<String> {
    if !line?.starts_with([' ', '\t']) {
        return None;
    }
    let before = heads.partition_point(|&head| head < at);
    let head = heads[before.checked_sub(1)?];
    let head = lines[head].trim_end().chars().take(MAX_INSIDE);
    Some(head.collect())
}

/// Set where the lines of the workspace are in its files.
pub fn find_lines(places: &mut [Place], disk: &[String], budget: &mut Budget) {
    let mut from = 0;
    for place in places {
        let lines = place.sides[OWN].as_slice();
        if lines.is_empty() {
            continue;
        }
        // As in its last commit, if nobody changed the file since.
        let end = if disk.get(place.at[OWN].clone()) == Some(lines) {
            Some(place.at[OWN].end)
        } else {
            end_of(disk, lines, from, budget)
        };
        place.on_disk = end.map(|end| (end - lines.len() + 1, end));
        from = end.unwrap_or(from);
    }
}

/// Set where the conflict markers of a sync are. A place without one is resolved, and
/// is dropped.
pub fn find_markers(places: &mut Vec<Place>, disk: &[String], budget: &mut Budget) {
    keep_marked(places, disk, &[MAIN_LABEL, OLD_MAIN_LABEL], budget);
}

/// What was changed: each part before, and after.
pub type Way = Vec<(String, String)>;

/// What was changed, without numbers and the name of the file: the same for places
/// that were changed in the same way. `None` for a long change, or if there is too much
/// to compare: it is like no other.
pub fn way(path: &Path, old: &[String], new: &[String], budget: &mut Budget) -> Option<Way> {
    let size: usize = old.iter().chain(new).map(|line| line.len() + 1).sum();
    if size > MAX_WAY {
        return None;
    }
    let stem = path.file_name().and_then(|name| name.to_str());
    let stem = stem
        .and_then(|name| name.split('.').next())
        .unwrap_or_default();
    let [old, new] = [old, new].map(|lines| {
        let text = lines.join("\n");
        words(&if stem.is_empty() {
            text
        } else {
            text.replace(stem, "@")
        })
    });
    let parts = changes(&old, &new, budget)?.into_iter();
    Some(
        parts
            .map(|(from, to)| (old[from].concat(), new[to].concat()))
            .collect(),
    )
}

/// Words, spaces and single other characters. Every number is `0`.
fn words(text: &str) -> Vec<String> {
    let kind = |c: char| match c {
        c if c.is_alphanumeric() || c == '_' => 0,
        c if c.is_whitespace() => 1,
        _ => 2,
    };
    let mut words: Vec<String> = Vec::new();
    let mut last = 2;
    for c in text.chars() {
        let kind = kind(c);
        let c = if c.is_ascii_digit() { '0' } else { c };
        match words.last_mut() {
            Some(word) if kind == last && kind != 2 => {
                if !(c == '0' && word.ends_with('0')) {
                    word.push(c);
                }
            }
            _ => words.push(c.to_string()),
        }
        last = kind;
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Enough for everything that is not made to be slow.
    const STEPS: u64 = 5_000_000;

    fn split(base: &[u8], main: &[u8], own: &[u8]) -> Vec<Place> {
        super::split(base, main, own, &mut Budget::new(STEPS))
    }

    fn find_markers(places: &mut Vec<Place>, disk: &[String]) {
        super::find_markers(places, disk, &mut Budget::new(STEPS));
    }

    /// th-10yh50: files that are made to be slow. Each of these took minutes, or would
    /// with some more lines.
    #[test]
    fn slow_files_take_no_longer_than_allowed() {
        // Everything that could be a label is in there.
        let lines =
            |n: usize, line: &dyn Fn(usize) -> String| -> String { (0..n).map(line).collect() };
        let labels = lines(100_000, &|n| format!("maw{n}\n"));
        let markers = lines(1_000, &|n| format!("<<<<<<< maw{n}\n"));
        for text in [labels, markers] {
            let with = |last: &str| format!("{text}{last}\n").into_bytes();
            let places = split(&with("old"), &with("main"), &with("own"));
            assert_eq!(places.len(), 1);
            assert_eq!(
                places[0].sides,
                [["main"], ["own"]].map(|l| l.map(str::to_owned))
            );
        }

        // Many places, and no function that they could be in.
        let many = |who: &str, lines: usize| -> Vec<u8> {
            let line = |n: usize| match n % 4 {
                0 => format!("  {who} {n}\n"),
                _ => format!("  line {n}\n"),
            };
            (0..lines).map(line).collect::<String>().into_bytes()
        };
        let split_many = |n| split(&many("old", n), &many("main", n), &many("own", n));
        assert!(split_many(4 * MAX_PLACES + 1).is_empty());
        let mut places = split_many(4 * MAX_PLACES);
        assert_eq!(places.len(), MAX_PLACES);
        // None of them is in the file any more, or the markers have no end.
        let other = lines_of(&many("other", 4 * MAX_PLACES));
        let mut budget = Budget::new(STEPS);
        find_lines(&mut places, &other, &mut budget);
        assert!(places.iter().all(|place| place.on_disk.is_none()));
        assert_eq!(budget.left(), 0);
        let open = vec![format!("{MARKER}{MAIN_LABEL}"); 60_000];
        find_markers(&mut places, &open);
        assert_eq!(places.len(), MAX_PLACES);

        // A few lines again and again, in another order: no places are told.
        let repeated = |by: usize| -> Vec<u8> {
            lines(100_000, &|n| format!("{}\n", n * n / by % 7 % 3)).into()
        };
        assert!(split(&repeated(3), &repeated(5), &repeated(11)).is_empty());
        // Nor of a long file.
        let long = |who: &str| [vec![b'\n'; MAX_BYTES], who.into()].concat();
        assert!(split(&long("old"), &long("main"), &long("own")).is_empty());
    }

    /// More than one marker in a place, with the same lines.
    #[test]
    fn markers_of_one_place() {
        let base = text(&["a", "x", "b", "x", "c"]);
        let mut places = split(
            &base,
            &text(&["A", "X", "B", "X", "C"]),
            &text(&["1", "2", "3", "4", "5"]),
        );
        assert_eq!(places.len(), 1);
        let marker = |main: &str, base: &str| {
            format!("<<<<<<< {MAIN_LABEL}\n{main}\n||||||| base\n{base}\n=======\no\n>>>>>>> w\n")
        };
        let twice = marker("X", "x") + &marker("X", "x");
        find_markers(&mut places, &lines_of(twice.as_bytes()));
        assert_eq!(places[0].on_disk, Some((1, 1)));
        // A third one is of nothing that is known.
        let file = twice + &marker("X", "x");
        find_markers(&mut places, &lines_of(file.as_bytes()));
        assert_eq!(places.len(), 1);
    }

    fn text(lines: &[&str]) -> Vec<u8> {
        lines
            .iter()
            .flat_map(|l| [l.as_bytes(), b"\n"].concat())
            .collect()
    }

    #[test]
    fn places_have_only_lines_that_changed() {
        let base = text(&["def f():", "  a", "  b", "x", "y", "z", "  b", "end"]);
        let main = text(&[
            "new", "def f():", "  a", "  B", "x", "y", "z", "  b2", "end",
        ]);
        let own = text(&["def f():", "  a", "  bb", "x", "y", "z", "end"]);
        let places = split(&base, &main, &own);
        assert_eq!(places.len(), 2);
        assert_eq!(places[0].base, ["  b"]);
        assert_eq!(places[0].sides[MAIN], ["  B"]);
        assert_eq!(places[0].sides[OWN], ["  bb"]);
        assert_eq!(places[0].at, [3..4, 2..3]);
        assert_eq!(places[0].inside.as_deref(), Some("def f():"));
        assert_eq!(places[1].sides[OWN], Vec::<String>::new());
        assert_eq!(places[1].at, [7..8, 6..6]);
    }

    /// The merge takes the first two lines of the workspace without a conflict.
    #[test]
    fn a_place_has_the_whole_change() {
        let base = text(&["import os", "", "# How often.", "RETRIES = 3", "", "end"]);
        let main = text(&["import os", "", "# How often.", "RETRIES = 10", "", "end"]);
        let own = text(&[
            "import os",
            "",
            "# Unless it is set.",
            "DEFAULT = 3",
            "",
            "",
            "def retries():",
            "    return get(DEFAULT)",
            "",
            "end",
        ]);
        let places = split(&base, &main, &own);
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].at[OWN], 2..8);
        assert_eq!(places[0].base, ["# How often.", "RETRIES = 3"]);
        assert_eq!(places[0].sides[MAIN], ["# How often.", "RETRIES = 10"]);
    }

    #[test]
    fn a_line_of_the_file_can_look_like_a_marker() {
        let base = text(&["Title", "=======", "a", "=======", "b"]);
        let main = text(&["Title", "=======", "main", "=======", "b"]);
        let own = text(&["Title", "=======", "own", "||||||| base", "b"]);
        let places = split(&base, &main, &own);
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].base, ["a", "======="]);
        assert_eq!(places[0].sides[MAIN], ["main", "======="]);
        assert_eq!(places[0].sides[OWN], ["own", "||||||| base"]);
    }

    #[test]
    fn versions_that_merge_are_one_place() {
        let places = split(
            &text(&["a", "b", "c", "d"]),
            &text(&["A", "b", "c", "d"]),
            &text(&["a", "b", "c", "D"]),
        );
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].at, [0..4, 0..4]);
    }

    #[test]
    fn a_new_file_on_both_sides_is_one_place() {
        let places = split(b"", &text(&["a", "x"]), &text(&["a", "y"]));
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].at, [0..2, 0..2]);
    }

    #[test]
    fn a_resolved_place_is_dropped() {
        let numbers: Vec<String> = (0..20).map(|n| n.to_string()).collect();
        let with = |third: &str, last: &str| {
            let mut lines: Vec<&str> = numbers.iter().map(String::as_str).collect();
            (lines[3], lines[15]) = (third, last);
            text(&lines)
        };
        let block = |main: &str, base: &str| {
            format!(
                "<<<<<<< main (current)\n{main}\n||||||| base\n{base}\n=======\nown\n>>>>>>> w (workspace changes)\n"
            )
        };
        let after = |file: String| {
            let mut places = split(&with("3", "15"), &with("m3", "m15"), &with("o3", "o15"));
            find_markers(&mut places, &lines_of(file.as_bytes()));
            let of = |p: &Place| (p.base[0].clone(), p.on_disk.map(|(first, _)| first));
            places.iter().map(of).collect::<Vec<_>>()
        };
        let [first, last] = [block("m3", "3"), block("m15", "15")];
        let (three, fifteen) = ("3".to_owned(), "15".to_owned());
        assert_eq!(
            after(format!("1\n{first}2\n{last}")),
            [(three.clone(), Some(2)), (fifteen.clone(), Some(10))]
        );
        assert_eq!(after(format!("1\n2\n{last}")), [(fifteen.clone(), Some(3))]);
        // Somebody changed the text of the first: none is dropped.
        let edited = block("edited", "3");
        assert_eq!(
            after(format!("{edited}{last}")),
            [(three, None), (fifteen, Some(8))]
        );
    }

    #[test]
    fn the_same_way_has_other_numbers_and_the_name_of_the_file() {
        let way = |path: &str, old: &str, new: &str| {
            let mut budget = Budget::new(1_000);
            super::way(
                Path::new(path),
                &[old.to_owned()],
                &[new.to_owned()],
                &mut budget,
            )
        };
        let one = way("net/dns.py", "DNS_1 = dns(200)", "DNS_1 = dns(800, 2)");
        assert_eq!(
            one,
            way("net/tls.py", "DNS_1 = tls(7)", "DNS_1 = tls(10, 31)")
        );
        assert_ne!(one, way("net/tls.py", "DNS_1 = tls(7)", "DNS_1 = tls(10)"));
    }
}
