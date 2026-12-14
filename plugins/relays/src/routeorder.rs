//! The order routes are tried in (Bifrost `core/relay/routeorder.go`): specific
//! paths first and wildcards last, however the config lists them. Equal ranks
//! keep their saved order. `testdata/routeorder.json` is Bifrost's, unchanged.

use std::collections::{BTreeMap, HashMap};

use crate::config::RelayRouteConfig;
use crate::glob::is_match;

type Headers = BTreeMap<String, String>;

/// How many characters a `?` or a negated class can stand for, for ranking only.
const ANY_CHARACTER: i64 = 0x11_0000;

/// Route indices in match order.
pub fn match_order(routes: &[RelayRouteConfig]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..routes.len()).collect();
    order.sort_by_cached_key(|i| path_rank(&routes[*i].path));
    // Routes with one method and path reorder among their own positions.
    let mut slots: HashMap<(String, &str), Vec<usize>> = HashMap::new();
    for (at, i) in order.iter().enumerate() {
        let r = &routes[*i];
        slots
            .entry((r.method.to_ascii_uppercase(), r.path.as_str()))
            .or_default()
            .push(at);
    }
    for positions in slots.into_values().filter(|p| p.len() > 1) {
        let members: Vec<usize> = positions.iter().map(|at| order[*at]).collect();
        for (at, i) in positions.into_iter().zip(order_one_path(routes, &members)) {
            order[at] = i;
        }
    }
    order
}

/// Keeps the saved order and moves a route only ahead of one it must beat.
/// Routes in a preference cycle stay together in their saved order.
fn order_one_path(routes: &[RelayRouteConfig], members: &[usize]) -> Vec<usize> {
    let n = members.len();
    let headers: Vec<Headers> = members
        .iter()
        .map(|i| {
            routes[*i]
                .headers
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
                .collect()
        })
        .collect();
    let goes_before: Vec<Vec<bool>> = (0..n)
        .map(|a| {
            (0..n)
                .map(|b| a != b && go_before(&headers[a], &headers[b]))
                .collect()
        })
        .collect();
    let group = cycle_groups(&goes_before);
    let mut in_group = vec![Vec::new(); n];
    for k in 0..n {
        in_group[group[k]].push(k);
    }
    // For each group, the routes that must go before one of its members.
    let before: Vec<Vec<usize>> = (0..n)
        .map(|g| {
            (0..n)
                .filter(|p| group[*p] != g && in_group[g].iter().any(|j| goes_before[*p][*j]))
                .collect()
        })
        .collect();

    fn place(
        g: usize,
        in_group: &[Vec<usize>],
        before: &[Vec<usize>],
        group: &[usize],
        placed: &mut [bool],
        out: &mut Vec<usize>,
    ) {
        for j in &in_group[g] {
            placed[*j] = true;
        }
        for p in &before[g] {
            if !placed[*p] {
                place(group[*p], in_group, before, group, placed, out);
            }
        }
        out.extend(&in_group[g]);
    }
    let mut placed = vec![false; n];
    let mut out = Vec::with_capacity(n);
    for k in 0..n {
        if !placed[k] {
            place(group[k], &in_group, &before, &group, &mut placed, &mut out);
        }
    }
    out.into_iter().map(|k| members[k]).collect()
}

/// Labels each route with the first route of the preference cycle it is in, or
/// itself: routes that reach each other.
fn cycle_groups(edges: &[Vec<bool>]) -> Vec<usize> {
    let n = edges.len();
    let reach: Vec<Vec<bool>> = (0..n)
        .map(|from| {
            let mut seen = vec![false; n];
            let mut stack = vec![from];
            while let Some(v) = stack.pop() {
                for w in 0..n {
                    if edges[v][w] && !seen[w] {
                        seen[w] = true;
                        stack.push(w);
                    }
                }
            }
            seen
        })
        .collect();
    (0..n)
        .map(|k| (0..k).find(|j| reach[k][*j] && reach[*j][k]).unwrap_or(k))
        .collect()
}

fn go_before(a: &Headers, b: &Headers) -> bool {
    narrower(a, b) || (exact_overlaps_wildcard(a, b) && !narrower(b, a))
}

/// Every request `a` matches provably also fits `b`, and `a` is stricter.
fn narrower(a: &Headers, b: &Headers) -> bool {
    if a.len() < b.len() {
        return false;
    }
    let mut strict = a.len() > b.len();
    for (name, value) in b {
        let Some(own) = a.get(name) else {
            return false;
        };
        let (narrow, broad) = (collapse_stars(own), collapse_stars(value));
        if narrow == broad {
            continue;
        }
        if !value_narrower(&narrow, &broad) {
            return false;
        }
        strict = true;
    }
    strict
}

/// A run of `*` becomes one; escapes and classes stay as written.
fn collapse_stars(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut it = pattern.chars();
    let mut star = false;
    while let Some(c) = it.next() {
        if c == '*' {
            if !star {
                out.push(c);
            }
            star = true;
            continue;
        }
        star = false;
        out.push(c);
        match c {
            '\\' => out.extend(it.next()),
            '[' => {
                while let Some(c) = it.next() {
                    out.push(c);
                    match c {
                        '\\' => out.extend(it.next()),
                        ']' => break,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// `a` is exact on every header it shares with `b`, at least one of those under
/// a wildcard of `b`, and every other shared header accepts `a`'s value too.
fn exact_overlaps_wildcard(a: &Headers, b: &Headers) -> bool {
    let mut under_wildcard = false;
    for (name, value) in a {
        let Some(pattern) = b.get(name) else { continue };
        if is_header_glob(value) || !header_matches(pattern, value) {
            return false;
        }
        under_wildcard |= is_header_glob(pattern);
    }
    under_wildcard
}

/// Only when containment is proven: under `*`, an exact value under a glob it
/// matches, or a pattern whose fixed start extends a trailing-`*` glob's text.
fn value_narrower(narrow: &str, broad: &str) -> bool {
    if !is_header_glob(broad) {
        return false;
    }
    if broad == "*" {
        return true;
    }
    if !is_header_glob(narrow) {
        return header_matches(broad, narrow);
    }
    let Some(prefix) = broad.strip_suffix('*').filter(|p| !is_header_glob(p)) else {
        return false;
    };
    let fixed = narrow.split(['*', '?', '[', '\\']).next().unwrap_or("");
    fixed.starts_with(prefix)
}

pub fn is_header_glob(v: &str) -> bool {
    v.contains(['*', '?', '[', '\\'])
}

/// `/` is an ordinary character in header values.
pub fn header_matches(pattern: &str, value: &str) -> bool {
    is_match(&pattern.replace('/', "\u{1}"), &value.replace('/', "\u{1}"))
}

/// Ranks paths: literal, then globs, then a middle `**`, then a trailing `**`
/// deepest first.
fn path_rank(path: &str) -> [i64; 7] {
    let segments: Vec<&str> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
    let catch_all = segments.last() == Some(&"**");
    let gap = !catch_all && segments.contains(&"**");
    let fixed: Vec<&str> = segments.into_iter().filter(|s| *s != "**").collect();
    let len = fixed.len() as i64;
    let mut rank = [0; 7];
    rank[0] = match (catch_all, gap) {
        (true, _) => 2,
        (_, true) => 1,
        _ => 0,
    };
    if catch_all || gap {
        rank[1] = -len;
    }
    if fixed.iter().any(|s| s.contains(['*', '?', '['])) {
        let s = shape(&fixed.join("/"));
        rank[2..].copy_from_slice(&[1, len, -(s.literal + s.positions), s.stars, s.singles]);
    }
    rank
}

/// A pattern's literal characters, single-character positions (each `?` or
/// class), `*` wildcards and the breadth of those positions.
#[derive(Default)]
struct Shape {
    literal: i64,
    positions: i64,
    stars: i64,
    singles: i64,
}

fn shape(pattern: &str) -> Shape {
    let p: Vec<char> = pattern.chars().collect();
    let mut out = Shape::default();
    let mut star = false;
    let mut i = 0;
    while i < p.len() {
        let run = std::mem::take(&mut star);
        match p[i] {
            '\\' if i + 1 < p.len() => {
                out.literal += 1;
                i += 1;
            }
            '*' => {
                // A run of * counts once.
                out.stars += i64::from(!run);
                star = true;
            }
            '?' => {
                out.positions += 1;
                out.singles += ANY_CHARACTER;
            }
            '[' => {
                out.positions += 1;
                let negated = p.get(i + 1) == Some(&'^');
                let mut j = i + 1 + usize::from(negated);
                let mut size = 0;
                while j < p.len() && p[j] != ']' {
                    if p[j] == '\\' && j + 1 < p.len() {
                        j += 1;
                    }
                    let lo = p[j];
                    if j + 2 < p.len() && p[j + 1] == '-' && p[j + 2] != ']' {
                        j += 2;
                        if p[j] == '\\' && j + 1 < p.len() {
                            j += 1;
                        }
                        size += (p[j] as i64 - lo as i64 + 1).max(1);
                    } else {
                        size += 1;
                    }
                    j += 1;
                }
                out.singles += if negated { ANY_CHARACTER - size } else { size };
                i = j;
            }
            _ => out.literal += 1,
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn shared() -> Value {
        serde_json::from_str(include_str!("../testdata/routeorder.json")).unwrap()
    }

    #[test]
    fn paths_rank_narrow_before_broad() {
        for pair in shared()["narrow_before_broad"].as_array().unwrap() {
            let (a, b) = (pair[0].as_str().unwrap(), pair[1].as_str().unwrap());
            assert!(path_rank(a) < path_rank(b), "{a} before {b}");
        }
    }

    #[test]
    fn routes_match_in_shared_order() {
        for case in shared()["match_order"].as_array().unwrap() {
            let routes: Vec<RelayRouteConfig> =
                serde_json::from_value(case["routes"].clone()).unwrap();
            let want: Vec<usize> = serde_json::from_value(case["order"].clone()).unwrap();
            assert_eq!(match_order(&routes), want, "{}", case["name"]);
        }
    }

    #[test]
    fn gap_limit_is_the_shared_one() {
        assert_eq!(shared()["max_gap_segments"], crate::glob::MAX_GAP_SEGMENTS);
    }
}
