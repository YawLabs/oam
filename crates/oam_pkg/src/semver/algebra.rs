//! Relations between two ranges: whether they overlap and whether one is
//! contained in the other.
//!
//! Both are node-semver's algorithms (`Comparator#intersects`,
//! `Range#intersects`, `ranges/subset.js`), kept step for step, including
//! the places where they are approximations: they reason about comparator
//! bounds, not about the set of versions that exist. Peer-dependency
//! checking is defined in terms of these answers, so the answers have to be
//! the same ones npm gets.

use std::cmp::Ordering;

use super::range::{Comparator, ComparatorSet, Op, Range, test_set};
use super::version::{Identifier, Version};

/// Whether two comparators can both hold for some version.
fn comparators_intersect(a: &Comparator, b: &Comparator, include_prerelease: bool) -> bool {
    if a.op() == Op::Eq {
        // An exact version intersects whatever it satisfies; "any"
        // intersects everything.
        return match a.version() {
            None => true,
            Some(version) => test_set(std::slice::from_ref(b), version, include_prerelease),
        };
    }
    if b.op() == Op::Eq {
        return match b.version() {
            None => true,
            Some(version) => test_set(std::slice::from_ref(a), version, include_prerelease),
        };
    }
    let (Some(a_version), Some(b_version)) = (a.version(), b.version()) else {
        // Only the "any" comparator has no version, and it is an exact
        // comparator, handled above.
        return true;
    };

    // Nothing can possibly be lower than these.
    if include_prerelease && (a.as_str() == "<0.0.0-0" || b.as_str() == "<0.0.0-0") {
        return false;
    }
    if !include_prerelease && (a.as_str().starts_with("<0.0.0") || b.as_str().starts_with("<0.0.0"))
    {
        return false;
    }
    // Same direction, increasing or decreasing.
    if a.op().is_greater() && b.op().is_greater() {
        return true;
    }
    if a.op().is_less() && b.op().is_less() {
        return true;
    }
    // Same version and both sides inclusive.
    if a_version.normalized() == b_version.normalized()
        && a.op().is_inclusive()
        && b.op().is_inclusive()
    {
        return true;
    }
    // Opposite directions that face each other.
    let order = a_version.compare(b_version);
    if order == Ordering::Less && a.op().is_greater() && b.op().is_less() {
        return true;
    }
    if order == Ordering::Greater && a.op().is_less() && b.op().is_greater() {
        return true;
    }
    false
}

/// Whether some version can satisfy all of `comparators` at once, judged
/// pairwise.
fn is_satisfiable(comparators: &[Comparator], include_prerelease: bool) -> bool {
    let mut remaining = comparators;
    let mut result = true;
    while result {
        let Some((test, rest)) = remaining.split_last() else {
            break;
        };
        if rest.is_empty() {
            break;
        }
        result = rest
            .iter()
            .all(|other| comparators_intersect(test, other, include_prerelease));
        remaining = rest;
    }
    result
}

/// node-semver's `Range#intersects`.
pub(super) fn intersects(a: &Range, b: &Range, include_prerelease: bool) -> bool {
    a.set.iter().any(|mine| {
        is_satisfiable(&mine.comparators, include_prerelease)
            && b.set.iter().any(|theirs| {
                is_satisfiable(&theirs.comparators, include_prerelease)
                    && mine.comparators.iter().all(|x| {
                        theirs
                            .comparators
                            .iter()
                            .all(|y| comparators_intersect(x, y, include_prerelease))
                    })
            })
    })
}

/// node-semver's `subset`.
///
/// `r1 || r2 || ...` is a subset of `R1 || R2 || ...` when every
/// alternative on the left is either empty or a subset of some alternative
/// on the right.
pub(super) fn subset(sub: &Range, dom: &Range, include_prerelease: bool) -> bool {
    if sub.raw() == dom.raw() {
        return true;
    }
    let mut saw_non_null = false;
    'outer: for simple_sub in &sub.set {
        for simple_dom in &dom.set {
            let is_sub = simple_subset(simple_sub, simple_dom, include_prerelease);
            saw_non_null = saw_non_null || is_sub.is_some();
            if is_sub == Some(true) {
                continue 'outer;
            }
        }
        // The empty set is a subset of everything, but an empty alternative
        // inside a union is ignored: once a non-empty alternative has been
        // seen, failing to place this one means the answer is no.
        if saw_non_null {
            return false;
        }
    }
    true
}

/// `>=1.2.3` is lower than `>1.2.3`.
fn higher_gt<'a>(a: Option<&'a Comparator>, b: &'a Comparator) -> &'a Comparator {
    let Some(a) = a else {
        return b;
    };
    match compare_versions(a, b) {
        Ordering::Greater => a,
        Ordering::Less => b,
        Ordering::Equal => {
            if b.op() == Op::Gt && a.op() == Op::Gte {
                b
            } else {
                a
            }
        }
    }
}

/// `<=1.2.3` is higher than `<1.2.3`.
fn lower_lt<'a>(a: Option<&'a Comparator>, b: &'a Comparator) -> &'a Comparator {
    let Some(a) = a else {
        return b;
    };
    match compare_versions(a, b) {
        Ordering::Less => a,
        Ordering::Greater => b,
        Ordering::Equal => {
            if b.op() == Op::Lt && a.op() == Op::Lte {
                b
            } else {
                a
            }
        }
    }
}

fn compare_versions(a: &Comparator, b: &Comparator) -> Ordering {
    match (a.version(), b.version()) {
        (Some(x), Some(y)) => x.compare(y),
        // Bounds always carry a version; "any" is never one.
        _ => Ordering::Equal,
    }
}

/// Whether `c` names a prerelease of the same major.minor.patch as `needed`.
fn is_prerelease_of(c: &Comparator, needed: &Version) -> bool {
    c.version()
        .is_some_and(|version| version.is_prerelease() && version.same_tuple(needed))
}

/// One alternative against one alternative. `None` means the left side is
/// the empty set.
fn simple_subset(
    sub: &ComparatorSet,
    dom: &ComparatorSet,
    include_prerelease: bool,
) -> Option<bool> {
    // Upstream compares the two arrays by identity here, and its parser
    // hands out one shared array per distinct alternative text.
    if sub.memo_key.is_some() && sub.memo_key == dom.memo_key {
        return Some(true);
    }

    // `>=0.0.0-0` and `>=0.0.0`: what "any" means with and without
    // prereleases.
    let minimum_with_prerelease = [Comparator::new(Op::Gte, Version::lowest(true))];
    let minimum_version = [Comparator::new(Op::Gte, Version::lowest(false))];

    let is_any = |set: &[Comparator]| set.len() == 1 && set[0].is_any();
    let mut sub: &[Comparator] = &sub.comparators;
    let mut dom: &[Comparator] = &dom.comparators;
    if is_any(sub) {
        if is_any(dom) {
            return Some(true);
        }
        sub = if include_prerelease {
            &minimum_with_prerelease
        } else {
            &minimum_version
        };
    }
    if is_any(dom) {
        if include_prerelease {
            return Some(true);
        }
        dom = &minimum_version;
    }

    let mut exact: Vec<&Comparator> = Vec::new();
    let mut gt: Option<&Comparator> = None;
    let mut lt: Option<&Comparator> = None;
    for c in sub {
        if c.op().is_greater() {
            gt = Some(higher_gt(gt, c));
        } else if c.op().is_less() {
            lt = Some(lower_lt(lt, c));
        } else {
            exact.push(c);
        }
    }
    // Two different exact versions: nothing satisfies both.
    if exact.len() > 1 {
        return None;
    }

    let mut bounds_order: Option<Ordering> = None;
    if let (Some(gt), Some(lt)) = (gt, lt) {
        let order = compare_versions(gt, lt);
        if order == Ordering::Greater {
            return None;
        }
        if order == Ordering::Equal && (gt.op() != Op::Gte || lt.op() != Op::Lte) {
            return None;
        }
        bounds_order = Some(order);
    }
    // Upstream's `gtltComp !== 0`: true as well when there was no pair of
    // bounds to compare.
    let bounds_differ = bounds_order != Some(Ordering::Equal);

    if let Some(eq) = exact.first().and_then(|c| c.version()) {
        let satisfies =
            |c: &Comparator| test_set(std::slice::from_ref(c), eq, include_prerelease);
        if gt.is_some_and(|gt| !satisfies(gt)) {
            return None;
        }
        if lt.is_some_and(|lt| !satisfies(lt)) {
            return None;
        }
        return Some(dom.iter().all(satisfies));
    }

    // If the subset's bound is a prerelease, the superset needs a comparator
    // with a prerelease on the same major.minor.patch, or it does not admit
    // the prereleases the subset does.
    fn prerelease_of(bound: Option<&Comparator>, include_prerelease: bool) -> Option<&Version> {
        bound
            .and_then(|c| c.version())
            .filter(|version| !include_prerelease && version.is_prerelease())
    }
    let prerelease_of = |bound| prerelease_of(bound, include_prerelease);
    let mut need_dom_lt_pre = prerelease_of(lt);
    let mut need_dom_gt_pre = prerelease_of(gt);
    // Exception: `<1.2.3-0` is the same as `<1.2.3`.
    if let (Some(needed), Some(lt)) = (need_dom_lt_pre, lt)
        && lt.op() == Op::Lt
        && needed.prerelease() == [Identifier::Numeric(0)]
    {
        need_dom_lt_pre = None;
    }

    let mut has_dom_lt = false;
    let mut has_dom_gt = false;
    for c in dom {
        has_dom_gt = has_dom_gt || c.op().is_greater();
        has_dom_lt = has_dom_lt || c.op().is_less();
        if let Some(gt) = gt {
            if need_dom_gt_pre.is_some_and(|needed| is_prerelease_of(c, needed)) {
                need_dom_gt_pre = None;
            }
            if c.op().is_greater() {
                let higher = higher_gt(Some(gt), c);
                if std::ptr::eq(higher, c) && !std::ptr::eq(higher, gt) {
                    return Some(false);
                }
            } else if gt.op() == Op::Gte && !gt.version().is_none_or(|version| c.test(version)) {
                return Some(false);
            }
        }
        if let Some(lt) = lt {
            if need_dom_lt_pre.is_some_and(|needed| is_prerelease_of(c, needed)) {
                need_dom_lt_pre = None;
            }
            if c.op().is_less() {
                let lower = lower_lt(Some(lt), c);
                if std::ptr::eq(lower, c) && !std::ptr::eq(lower, lt) {
                    return Some(false);
                }
            } else if lt.op() == Op::Lte && !lt.version().is_none_or(|version| c.test(version)) {
                return Some(false);
            }
        }
        if c.op() == Op::Eq && (lt.is_some() || gt.is_some()) && bounds_differ {
            return Some(false);
        }
    }

    // A bound on one side only, against a superset bounded on the other
    // side, cannot be contained -- unless the subset is itself pinned by a
    // bound in the other direction (`>1.0.0 <1.0.1` is inside `<2.0.0`).
    if gt.is_some() && has_dom_lt && lt.is_none() && bounds_differ {
        return Some(false);
    }
    if lt.is_some() && has_dom_gt && gt.is_none() && bounds_differ {
        return Some(false);
    }
    // A prerelease bound was needed on a specific major.minor.patch and the
    // superset has none: `>=1.2.3-pre` is not inside `>=1.0.0`.
    if need_dom_gt_pre.is_some() || need_dom_lt_pre.is_some() {
        return Some(false);
    }
    Some(true)
}
