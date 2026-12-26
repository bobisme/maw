//! Kani harness for the FF-absorb path predicate (bn-27n7).
//!
//! It calls the production function in [`super`]. Its name states its bounds:
//! std Path parsing over symbolic bytes does not terminate in CBMC in
//! reasonable time, so it verifies the generic core over component ids.
//!
//! Run: `cargo kani -p maw-core --harness <name>` (it runs in `just kani-fast`).

use super::*;

/// Bounded symbolic sequence: length 0..=`N`, elements in 0..`alpha`.
/// Returns the backing array and the length.
fn any_seq<const N: usize>(alpha: u8) -> ([u8; N], usize) {
    let arr: [u8; N] = kani::any();
    for x in &arr {
        kani::assume(*x < alpha);
    }
    let len: usize = kani::any();
    kani::assume(len <= N);
    (arr, len)
}

/// component_prefix_either (the core of paths_conflict) is exactly "one
/// component sequence is a prefix of the other", over every pair of
/// sequences of <= 3 components from a 3-symbol alphabet. Symmetry and
/// reflexivity follow because the spec has both. Components are opaque
/// here; std's Path::components splitting is covered by the exhaustive
/// unit test paths_conflict_exhaustive_le_3_comps_matches_legacy_and_spec.
#[kani::proof]
#[kani::unwind(5)]
fn component_prefix_either_matches_prefix_spec_le_3_comps() {
    let (a, la) = any_seq::<3>(3);
    let (b, lb) = any_seq::<3>(3);
    let (a, b) = (&a[..la], &b[..lb]);
    let got = component_prefix_either(a.iter(), b.iter());
    assert_eq!(got, a.starts_with(b) || b.starts_with(a));
}
