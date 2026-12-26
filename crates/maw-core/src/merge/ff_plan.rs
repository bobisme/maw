//! Pure decision logic for the FF-absorb of `maw ws merge` (bn-27n7).
//!
//! `maw ws merge` can absorb a fast-forward of the target branch into the
//! epoch, unless that would write over uncommitted edits in the target's
//! worktree. Whether two paths collide is decided here, without I/O, and the
//! Kani harness at the bottom of this file verifies it over its whole input
//! space. (The other workspaces are not touched by an absorb, bn-1gy5s; the
//! functions that classified them are gone.)
//!
//! # Path precondition
//!
//! Every path passed to [`paths_conflict`] is a git-normalised repository
//! relative path: no leading `/`, no leading `./`, no `..` components. Tree
//! diffs and `status()` from `maw-git` produce paths in that form. Redundant
//! or trailing `/` separators are harmless ([`Path::components`] drops them).
//! A leading `./` is NOT normalised: `./a` has a `CurDir` component, so it
//! does not conflict with `a`. Callers must not pass such paths.

use std::path::Path;

/// Whether two git paths conflict by equality or directory/file ancestry.
///
/// Two paths conflict iff the component list of one is a prefix of the
/// other's (equal paths included). Components are compared whole, so
/// similar names such as `shape` and `shapely/file.txt` remain independent,
/// while `shape` and `shape/file.txt` conflict (they cannot coexist in one
/// git tree). This is exactly
/// `left == right || left.starts_with(right) || right.starts_with(left)`:
/// [`Path`] equality and [`Path::starts_with`] are both defined over
/// [`Path::components`].
#[must_use]
pub fn paths_conflict(left: &Path, right: &Path) -> bool {
    component_prefix_either(left.components(), right.components())
}

/// Whether one sequence is a prefix of the other (equal sequences
/// included). The component-level core of [`paths_conflict`].
pub fn component_prefix_either<T: PartialEq>(
    mut left: impl Iterator<Item = T>,
    mut right: impl Iterator<Item = T>,
) -> bool {
    loop {
        match (left.next(), right.next()) {
            (None, _) | (_, None) => return true,
            (Some(l), Some(r)) if l == r => {}
            (Some(_), Some(_)) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn paths_conflict_is_component_prefix() {
        assert!(paths_conflict(Path::new("a"), Path::new("a")));
        assert!(paths_conflict(
            Path::new("shape"),
            Path::new("shape/file.txt")
        ));
        assert!(paths_conflict(
            Path::new("shape/file.txt"),
            Path::new("shape")
        ));
        assert!(!paths_conflict(
            Path::new("shape"),
            Path::new("shapely/file.txt")
        ));
        assert!(!paths_conflict(Path::new("shape"), Path::new("shapes")));
    }

    /// Every path of 1..=3 components over {a, b, ab}, with the component
    /// ids, in plain / doubled-separator / trailing-separator / leading-`./`
    /// spellings. Returns `(path, ids, git_normalised)`.
    fn all_paths_le_3_comps() -> Vec<(PathBuf, Vec<usize>, bool)> {
        const COMPS: [&str; 3] = ["a", "b", "ab"];
        let mut id_lists: Vec<Vec<usize>> = Vec::new();
        for n in 1..=3 {
            let mut cur = vec![0usize; n];
            loop {
                id_lists.push(cur.clone());
                let mut k = 0;
                while k < n && cur[k] == COMPS.len() - 1 {
                    cur[k] = 0;
                    k += 1;
                }
                if k == n {
                    break;
                }
                cur[k] += 1;
            }
        }
        let mut out = Vec::new();
        for ids in id_lists {
            let names: Vec<&str> = ids.iter().map(|&i| COMPS[i]).collect();
            out.push((PathBuf::from(names.join("/")), ids.clone(), true));
            out.push((PathBuf::from(names.join("//")), ids.clone(), true));
            out.push((
                PathBuf::from(format!("{}/", names.join("/"))),
                ids.clone(),
                true,
            ));
            out.push((PathBuf::from(format!("./{}", names.join("/"))), ids, false));
        }
        out
    }

    /// Exhaustive over all pairs of `all_paths_le_3_comps` (24 336 pairs):
    /// the component-walk implementation equals the pre-bn-27n7 expression
    /// on EVERY spelling (behaviour preserved), and equals the
    /// component-prefix spec on git-normalised spellings.
    #[test]
    fn paths_conflict_exhaustive_le_3_comps_matches_legacy_and_spec() {
        let paths = all_paths_le_3_comps();
        for (a, ca, na) in &paths {
            for (b, cb, nb) in &paths {
                let got = paths_conflict(a, b);
                let legacy = a == b || a.starts_with(b) || b.starts_with(a);
                assert_eq!(got, legacy, "{} vs {}", a.display(), b.display());
                if *na && *nb {
                    let spec = ca.starts_with(cb) || cb.starts_with(ca);
                    assert_eq!(got, spec, "{} vs {}", a.display(), b.display());
                }
            }
        }
    }

    #[test]
    fn paths_conflict_does_not_normalise_curdir() {
        // Documented precondition: callers pass git-normalised paths.
        assert!(!paths_conflict(Path::new("./a"), Path::new("a")));
    }
}

#[cfg(kani)]
#[path = "ff_plan_kani.rs"]
mod kani_proofs;
