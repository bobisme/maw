//! What is different between two lists, such as the lines of two versions of a file,
//! and how much work that may be.

use std::hash::Hash;
use std::ops::Range;

use gix::diff::blob::intern::{InternedInput, Interner, Token};
use gix::diff::blob::{Algorithm, diff};

/// What is changed in a list: where that is in the old one, and in the new one.
pub type Change = (Range<usize>, Range<usize>);

/// A single comparison takes up to about this many steps, some seconds.
const MAX_STEPS: u64 = 500_000_000;

/// Up to this many items are compared in the way that is best to read.
const MAX_READABLE: usize = 10_000;

/// Work that is still allowed, in steps of some nanoseconds each. The same input always
/// takes the same. Text that somebody else wrote can be made to be slow to compare.
#[derive(Debug)]
pub struct Budget {
    left: u64,
}

impl Budget {
    #[must_use]
    pub const fn new(steps: u64) -> Self {
        Self { left: steps }
    }

    /// `false` if there is not enough left. Then there is nothing left.
    pub fn take(&mut self, steps: usize) -> bool {
        let left = self.left.checked_sub(steps as u64);
        self.left = left.unwrap_or(0);
        left.is_some()
    }

    /// Allow this much from now on, if less is left: some work for each of many things,
    /// also after one that took everything.
    pub fn allow(&mut self, steps: u64) {
        self.left = self.left.max(steps);
    }

    /// What was taken since there was as much left as in `before`.
    #[must_use]
    pub const fn since(&self, before: u64) -> u64 {
        before.saturating_sub(self.left)
    }

    #[must_use]
    pub const fn left(&self) -> u64 {
        self.left
    }
}

/// The parts of `old` that are something else in `new`, in order. One of the two is
/// empty if items were only added or removed. `None` if that is too much work.
#[must_use]
pub fn changes<T: Eq + Hash>(old: &[T], new: &[T], budget: &mut Budget) -> Option<Vec<Change>> {
    let same = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (rest_old, rest_new) = (&old[same..], &new[same..]);
    let same_at_end = rest_old.iter().rev().zip(rest_new.iter().rev());
    let same_at_end = same_at_end.take_while(|(a, b)| a == b).count();
    let rest_old = &rest_old[..rest_old.len() - same_at_end];
    let rest_new = &rest_new[..rest_new.len() - same_at_end];

    let mut interner = Interner::new(rest_old.len() + rest_new.len());
    let mut tokens = |items| -> Vec<Token> {
        Iterator::map(<[T]>::iter(items), |t| interner.intern(t)).collect()
    };
    let (before, after) = (tokens(rest_old), tokens(rest_new));
    // The items that are equal are what the algorithm has to try.
    let mut counts = vec![[0_u64; 2]; interner.num_tokens() as usize];
    for (side, tokens) in [&before, &after].into_iter().enumerate() {
        for token in tokens {
            counts[token.0 as usize][side] += 1;
        }
    }
    let equal: u64 = counts.iter().map(|[old, new]| old * new).sum();
    if equal > MAX_STEPS || !budget.take(old.len() + new.len()) {
        return None;
    }

    let items = before.len() + after.len();
    let input = InternedInput {
        before,
        after,
        interner,
    };
    let range = |r: Range<u32>| r.start as usize + same..r.end as usize + same;
    let compare = |algorithm| {
        let mut found: Vec<Change> = Vec::new();
        diff(
            algorithm,
            &input,
            |before: Range<u32>, after: Range<u32>| found.push((range(before), range(after))),
        );
        found
    };
    // As a merge does it.
    let mut found = compare(Algorithm::Myers);
    let changed: usize = found.iter().map(|(old, new)| old.len() + new.len()).sum();
    let steps = equal.min((items as u64).saturating_mul(changed as u64) / 8);
    // What it found counts, also if nothing is left now.
    budget.take(usize::try_from(steps).unwrap_or(usize::MAX));

    // This one keeps lines together that belong together, but goes through all of them
    // for every change.
    if items <= MAX_READABLE && budget.left() >= (items * found.len()) as u64 {
        found = compare(Algorithm::Histogram);
        budget.take(items * found.len());
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::{Budget, changes};

    #[test]
    fn changed_added_and_removed_items() {
        let changes = |old: &[&str], new: &[&str]| changes(old, new, &mut Budget::new(100));
        let old = ["a", "b", "c", "d", "e"];
        assert_eq!(changes(&old, &old), Some(vec![]));
        assert_eq!(
            changes(&old, &["a", "B", "c", "d", "e"]),
            Some(vec![(1..2, 1..2)])
        );
        assert_eq!(
            changes(&old, &["a", "b", "d", "e"]),
            Some(vec![(2..3, 2..2)])
        );
        assert_eq!(
            changes(&old, &["x", "a", "b", "c", "d", "E", "F"]),
            Some(vec![(0..0, 0..1), (4..5, 5..7)])
        );
        assert_eq!(changes(&[], &["a"]), Some(vec![(0..0, 0..1)]));
        assert_eq!(changes(&["a"], &[]), Some(vec![(0..1, 0..0)]));
        assert_eq!(changes(&["a", "a"], &["a"]), Some(vec![(1..2, 1..1)]));
    }

    /// A constant that is replaced by another one and a function, with the same empty
    /// lines around them.
    #[test]
    fn what_belongs_together_stays_together() {
        let old = ["# often", "MAX = 3", "", "", "def url():", "    a"];
        let new = [
            "# often, or N",
            "N = 3",
            "",
            "",
            "def max():",
            "    N",
            "",
            "",
            "def url():",
            "    b",
        ];
        let change = |budget| changes(&old, &new, &mut Budget::new(budget));
        assert_eq!(change(1_000), Some(vec![(0..2, 0..6), (5..6, 9..10)]));
        // With little left it is cut into parts, but nothing is missing.
        assert_eq!(
            change(30),
            Some(vec![(0..2, 0..2), (4..4, 4..8), (5..6, 9..10)])
        );
    }

    /// The longest and the rarest equal lines are always the last ones, so that all
    /// the others are left for the next round.
    #[test]
    fn many_rounds() {
        let side = |by: usize| -> Vec<usize> {
            let part = |n: usize| {
                let other = by + n;
                match n % 2 {
                    // Twice in the file, two lines.
                    0 => vec![n / 4 * 2, n / 4 * 2 + 1, other],
                    // Once.
                    _ => vec![1_000_000 + n, other],
                }
            };
            (0..1_900).flat_map(part).collect()
        };
        let (old, new) = (side(2_000_000), side(3_000_000));
        let mut budget = Budget::new(u64::MAX);
        assert!(old.len() + new.len() <= super::MAX_READABLE);
        let found = changes(&old, &new, &mut budget).map(|found| found.len());
        assert_eq!(found, Some(1_900));
        assert!(budget.since(u64::MAX) > 15_000_000);
    }

    /// A few lines again and again: every one of them is equal to a third of the others.
    #[test]
    fn work_has_a_limit() {
        let repeated =
            |n: usize, by: usize| -> Vec<usize> { (0..n).map(|i| i * by % 7 % 3).collect() };
        let mut budget = Budget::new(u64::MAX);
        assert_eq!(
            changes(&repeated(400_000, 3), &repeated(400_000, 5), &mut budget),
            None
        );
        let mut budget = Budget::new(100_000);
        let [old, new] = [3, 5].map(|by| repeated(2_000, by));
        assert!(changes(&old, &new, &mut budget).is_some());
        assert_eq!(budget.left(), 0);
        assert_eq!(changes(&old, &new, &mut budget), None);
        budget.allow(100_000);
        assert!(changes(&old, &new, &mut budget).is_some());
        budget.allow(200_000);
        budget.allow(10);
        assert_eq!(budget.left(), 200_000);
        // Many changes are not much work if the lines are different.
        let mut budget = Budget::new(1_000_000);
        let old: Vec<usize> = (0..100_000).collect();
        let new: Vec<usize> = old
            .iter()
            .map(|i| if i % 4 == 0 { i + 200_000 } else { *i })
            .collect();
        assert_eq!(
            changes(&old, &new, &mut budget).map(|c| c.len()),
            Some(25_000)
        );
        assert!(budget.take(700_000));
    }
}
