//! Shell-style globs with Go `path.Match` semantics (`*`, `?`, `[abc]`,
//! `[^a-z]`, `\` escapes; `*` and `?` never match `/`), and the segment-wise
//! route path patterns built on them (`/results/*`, `/v1/**`).

/// Check that a pattern is well formed.
pub fn validate_pattern(p: &str) -> Result<(), String> {
    match matches(p, "") {
        Ok(_) => {
            // `matches` stops early on a mismatch; scan the whole pattern for bad classes.
            let b = p.as_bytes();
            let mut i = 0;
            while i < b.len() {
                match b[i] {
                    b'\\' => {
                        if i + 1 >= b.len() {
                            return Err(format!("pattern {p:?}: trailing backslash"));
                        }
                        i += 2;
                    }
                    b'[' => {
                        let (_, next) =
                            class(b, i, b'x').map_err(|e| format!("pattern {p:?}: {e}"))?;
                        i = next;
                    }
                    _ => i += 1,
                }
            }
            Ok(())
        }
        Err(e) => Err(format!("pattern {p:?}: {e}")),
    }
}

/// Parse a `[...]` class starting at `start`; returns whether `c` is in it and the index after `]`.
fn class(p: &[u8], start: usize, c: u8) -> Result<(bool, usize), &'static str> {
    let mut i = start + 1;
    let negate = i < p.len() && p[i] == b'^';
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    loop {
        if i >= p.len() {
            return Err("syntax error in pattern");
        }
        if p[i] == b']' && !first {
            i += 1;
            break;
        }
        first = false;
        let mut lo = p[i];
        if lo == b'\\' {
            i += 1;
            if i >= p.len() {
                return Err("syntax error in pattern");
            }
            lo = p[i];
        }
        i += 1;
        let mut hi = lo;
        if i + 1 < p.len() && p[i] == b'-' && p[i + 1] != b']' {
            i += 1;
            hi = p[i];
            if hi == b'\\' {
                i += 1;
                if i >= p.len() {
                    return Err("syntax error in pattern");
                }
                hi = p[i];
            }
            i += 1;
        }
        if lo <= c && c <= hi {
            matched = true;
        }
    }
    Ok((matched != negate, i))
}

/// Go `path.Match` on bytes.
pub fn matches(pattern: &str, name: &str) -> Result<bool, &'static str> {
    fn go(p: &[u8], s: &[u8]) -> Result<bool, &'static str> {
        let (mut pi, mut si) = (0usize, 0usize);
        let mut star: Option<(usize, usize)> = None;
        loop {
            if pi < p.len() {
                match p[pi] {
                    b'*' => {
                        star = Some((pi, si));
                        pi += 1;
                        continue;
                    }
                    b'?' => {
                        if si < s.len() && s[si] != b'/' {
                            pi += 1;
                            si += 1;
                            continue;
                        }
                    }
                    b'[' => {
                        if si < s.len() && s[si] != b'/' {
                            let (ok, next) = class(p, pi, s[si])?;
                            if ok {
                                pi = next;
                                si += 1;
                                continue;
                            }
                        } else {
                            class(p, pi, b'x')?;
                        }
                    }
                    b'\\' => {
                        if pi + 1 >= p.len() {
                            return Err("syntax error in pattern");
                        }
                        if si < s.len() && s[si] == p[pi + 1] {
                            pi += 2;
                            si += 1;
                            continue;
                        }
                    }
                    c => {
                        if si < s.len() && s[si] == c {
                            pi += 1;
                            si += 1;
                            continue;
                        }
                    }
                }
            } else if si == s.len() {
                return Ok(true);
            }
            // Mismatch: backtrack to the last star, letting it eat one more byte (never '/').
            match star {
                Some((sp, ss)) if ss < s.len() && s[ss] != b'/' => {
                    star = Some((sp, ss + 1));
                    pi = sp + 1;
                    si = ss + 1;
                }
                _ => return Ok(false),
            }
        }
    }
    go(pattern.as_bytes(), name.as_bytes())
}

pub fn is_match(pattern: &str, name: &str) -> bool {
    matches(pattern, name).unwrap_or(false)
}

/// Validate a rooted route glob (`/a/*/b`, `/v1/**`).
pub fn validate_route_glob(g: &str) -> Result<(), String> {
    if !g.starts_with('/') {
        return Err(format!("path {g:?} must start with /"));
    }
    let segs: Vec<&str> = g[1..].split('/').collect();
    if segs.iter().filter(|s| **s == "**").count() > 1 {
        return Err(format!("path {g:?}: ** is only allowed once"));
    }
    for s in &segs {
        if *s == "**" {
            continue;
        }
        validate_pattern(s).map_err(|e| format!("path {g:?}: {e}"))?;
    }
    Ok(())
}

/// Most segments a middle `**` takes.
pub(crate) const MAX_GAP_SEGMENTS: usize = 80;

/// Not an empty or dot segment, with or without `;params`: an upstream can
/// resolve those to another path than the one the route was written for.
fn plain_segment(s: &str) -> bool {
    !matches!(s.split(';').next().unwrap_or(""), "" | "." | "..")
}

/// A dot segment is taken only by the same literal, never by a wildcard.
fn segment_match(pattern: &str, segment: &str) -> bool {
    if !segment.is_empty() && !plain_segment(segment) {
        return pattern == segment;
    }
    is_match(pattern, segment)
}

/// A compiled route glob: segments, plus `prefix` for a trailing `/**`. `tail`
/// counts the segments after a middle `**`, which is not kept in `segments`.
#[derive(Debug, Clone)]
pub struct RouteGlob {
    segments: Vec<String>,
    prefix: bool,
    tail: usize,
}

impl RouteGlob {
    pub fn compile(g: &str) -> Self {
        let mut segments: Vec<String> = g
            .strip_prefix('/')
            .unwrap_or(g)
            .split('/')
            .map(String::from)
            .collect();
        let prefix = segments.last().is_some_and(|s| s == "**");
        if prefix {
            segments.pop();
        }
        let mut tail = 0;
        if let Some(at) = segments.iter().position(|s| s == "**") {
            segments.remove(at);
            tail = segments.len() - at;
        }
        Self {
            segments,
            prefix,
            tail,
        }
    }

    pub fn matches(&self, path: &str) -> bool {
        let segs: Vec<&str> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
        self.matches_segments(&segs)
    }

    pub fn matches_segments(&self, segs: &[&str]) -> bool {
        if self.tail > 0 {
            return self.matches_gap(segs);
        }
        if self.prefix {
            // `/v1/**` matches `/v1` itself: the empty remainder.
            let need = self.segments.len();
            if segs.len() < need {
                return false;
            }
        } else if segs.len() != self.segments.len() {
            return false;
        }
        self.segments
            .iter()
            .zip(segs)
            .all(|(p, s)| segment_match(p, s))
            // A trailing `**` takes a trailing slash, but no dot segment.
            && segs[self.segments.len()..]
                .iter()
                .all(|s| s.is_empty() || plain_segment(s))
    }

    /// A middle `**` takes one or more segments.
    fn matches_gap(&self, segs: &[&str]) -> bool {
        let Some(gap) = segs.len().checked_sub(self.segments.len()) else {
            return false;
        };
        if gap == 0 || gap > MAX_GAP_SEGMENTS {
            return false;
        }
        let head = self.segments.len() - self.tail;
        self.segments.iter().enumerate().all(|(i, p)| {
            let at = if i < head { i } else { i + gap };
            segment_match(p, segs[at])
        }) && segs[head..head + gap].iter().all(|s| plain_segment(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_match_semantics() {
        assert!(is_match("*", "abc"));
        assert!(!is_match("*", "a/b"));
        assert!(is_match("a?c", "abc"));
        assert!(is_match("[abc]x", "bx"));
        assert!(!is_match("[^abc]x", "bx"));
        assert!(is_match("[a-z]*", "hello"));
        assert!(is_match("AWS.List*", "AWS.ListLanguages"));
        assert!(!is_match("AWS.List*", "AWS.TranslateText"));
        assert!(is_match(r"a\*", "a*"));
        assert!(matches("[", "x").is_err());
        assert!(validate_pattern("[a-").is_err());
    }

    #[test]
    fn route_globs_match_bifrost_table() {
        let g = RouteGlob::compile("/search");
        assert!(g.matches("/search"));
        assert!(!g.matches("/search/"));
        assert!(!g.matches("/v1/search"));
        let g = RouteGlob::compile("/results/*");
        assert!(g.matches("/results/abc"));
        assert!(!g.matches("/results"));
        assert!(!g.matches("/results/abc/pages"));
        let g = RouteGlob::compile("/v1/*/predict");
        assert!(g.matches("/v1/vision/predict"));
        assert!(!g.matches("/v1/a/b/predict"));
        let g = RouteGlob::compile("/v1/**");
        assert!(g.matches("/v1"));
        assert!(g.matches("/v1/x"));
        assert!(g.matches("/v1/x/y/z"));
        assert!(!g.matches("/v2/x"));
        let g = RouteGlob::compile("/");
        assert!(g.matches("/"));
        assert!(!g.matches("/x"));
        assert!(validate_route_glob("/a/**/b/**").is_err());
        assert!(validate_route_glob("a").is_err());
    }

    // Bifrost #10390
    #[test]
    fn middle_double_star_and_dot_segments() {
        let g = RouteGlob::compile("/jobs/**/status");
        assert!(g.matches("/jobs/1/status") && g.matches("/jobs/a/b/c/status"));
        for p in [
            "/jobs/status",
            "/jobs/1",
            "/jobs/1/status/",
            "/jobs//status",
            "/jobs/../status",
            "/jobs/a/..;x/status",
            "/other/1/status",
        ] {
            assert!(!g.matches(p), "{p}");
        }
        let long = format!("/jobs/{}/status", vec!["x"; 81].join("/"));
        assert!(!g.matches(&long));
        assert!(RouteGlob::compile("/**/status").matches("/a/b/status"));
        assert!(!RouteGlob::compile("/public/*/admin").matches("/public/../admin"));
        assert!(!RouteGlob::compile("/public/**").matches("/public/x/../../admin"));
        assert!(RouteGlob::compile("/public/**").matches("/public/"));
        assert!(validate_route_glob("/a/**/b").is_ok());
        assert!(validate_route_glob("/**/x/**").is_err());
    }
}
