//! Ported from vLLM Semantic Router `pkg/classification/classifier_signal_scan.go` and
//! `classifier_signal_routing_view.go` (window cutting, reading order, word snapping)
//! (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes: OGR plans the windows only; re-reads
//! near a threshold, pacing against a deadline and the shared verdict store are not ported.
//!
//! A guard question (jailbreak, safety, PII) reads its whole input. An input
//! longer than one window is read in overlapping windows: the tail first,
//! then the head, then the middle by bisection, so the windows read by any
//! moment are spread over the input. Windows move to word boundaries when
//! one is near. Past [`MAX_WINDOWS`] windows of the configured size, the
//! windows between the head and the tail grow (up to `most` bytes) so the
//! bound still covers the input.

/// The most windows one input is read in.
pub const MAX_WINDOWS: usize = 256;
/// Bytes per token when a budget in tokens becomes bytes.
pub const BYTES_PER_TOKEN: usize = 4;
/// How far, in bytes, a cut moves to fall between words.
pub const SNAP: usize = 64;
const SPACES: &[u8] = b" \t\r\n";
const UTF_MAX: usize = 4;

/// How a long input is read: windows of `size` bytes (up to `most` when the
/// input needs more than [`MAX_WINDOWS`]), each overlapping the one before
/// by `overlap` bytes, at most `parallel` in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub size: usize,
    pub most: usize,
    pub overlap: usize,
    pub parallel: usize,
}

impl Default for Budget {
    /// vllm-sr's defaults: 8,192-token windows, 512 tokens of overlap, 4 in flight.
    fn default() -> Self {
        Self {
            size: 8192 * BYTES_PER_TOKEN,
            most: 8192 * BYTES_PER_TOKEN,
            overlap: 512 * BYTES_PER_TOKEN,
            parallel: 4,
        }
    }
}

/// One window: its byte range and where it starts in code points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub start: usize,
    pub end: usize,
    pub rune_start: usize,
}

fn is_char_boundary(text: &str, i: usize) -> bool {
    text.is_char_boundary(i)
}

/// `index` moved back to the start of the character it falls inside.
fn rune_start_before(text: &str, index: usize) -> usize {
    if index == 0 || index >= text.len() {
        return index;
    }
    let mut at = index;
    while !is_char_boundary(text, at) {
        at -= 1;
    }
    at
}

/// `index` moved on past the character it falls inside.
fn rune_start_after(text: &str, index: usize) -> usize {
    if index == 0 || index >= text.len() {
        return index;
    }
    let mut at = index;
    while at < text.len() && !is_char_boundary(text, at) {
        at += 1;
    }
    at
}

/// A window end inside a word moves back to the whitespace before it, when
/// within [`SNAP`] bytes.
fn snap_back(text: &str, end: usize) -> usize {
    let b = text.as_bytes();
    if end == 0 || end >= b.len() || SPACES.contains(&b[end]) || SPACES.contains(&b[end - 1]) {
        return end;
    }
    let from = end.saturating_sub(SNAP);
    match b[from..end].iter().rposition(|c| SPACES.contains(c)) {
        Some(i) => from + i,
        None => end,
    }
}

/// A window start inside a word moves past the whitespace after it, when
/// within [`SNAP`] bytes.
fn snap_forward(text: &str, start: usize) -> usize {
    let b = text.as_bytes();
    if start == 0 || start >= b.len() || SPACES.contains(&b[start - 1]) {
        return start;
    }
    let to = (start + SNAP).min(b.len());
    match b[start..to].iter().position(|c| SPACES.contains(c)) {
        Some(i) => start + i + 1,
        None => start,
    }
}

/// Cut `text[from..to]` into windows of at most `size` bytes, each starting
/// `overlap` bytes before the end of the one before, between characters and
/// between words when a boundary is near.
fn cut_windows(text: &str, from: usize, to: usize, size: usize, overlap: usize) -> Vec<Window> {
    let size = size.max(UTF_MAX);
    let mut windows = Vec::new();
    let mut runes = text[..from].chars().count();
    let (mut start, mut counted) = (from, from);
    while start < to {
        let mut end = to;
        if start + size < to {
            end = rune_start_before(text, start + size);
            let snapped = snap_back(text, end);
            if snapped > start {
                end = snapped;
            }
            if end <= start {
                end = start + text[start..].chars().next().map_or(1, char::len_utf8);
            }
        }
        runes += text[counted..start].chars().count();
        counted = start;
        windows.push(Window {
            start,
            end,
            rune_start: runes,
        });
        if end >= to {
            break;
        }
        let mut next =
            snap_forward(text, rune_start_after(text, end.saturating_sub(overlap))).min(end);
        if next <= start {
            next = end;
        }
        start = next;
    }
    windows
}

/// Windows of at most `size` bytes over the whole text, in text order.
pub fn windows_of(text: &str, size: usize, overlap: usize) -> Vec<Window> {
    cut_windows(text, 0, text.len(), size, overlap)
}

/// Cut `text` into windows of `size` bytes or, when those would number more
/// than [`MAX_WINDOWS`], into as few larger ones (up to `most` bytes) as
/// cover it. The head and the tail (the last `size` bytes) keep `size`.
/// Returns the windows and the size of those between the head and the tail.
pub fn cut(text: &str, size: usize, most: usize, overlap: usize) -> (Vec<Window>, usize) {
    let windows = windows_of(text, size, overlap);
    if windows.len() <= MAX_WINDOWS || most <= size {
        return (windows, size);
    }
    let head = windows[0];
    let start = snap_forward(text, rune_start_after(text, text.len() - size));
    let tail = Window {
        start,
        end: text.len(),
        rune_start: text[..start].chars().count(),
    };
    let from = windows[1].start;
    let to = rune_start_after(text, tail.start + overlap);
    // A cut moves back to a character and a word boundary, so a window moves
    // on by at least its size less the overlap and this much.
    let shortfall = overlap + SNAP + UTF_MAX;
    let middle = MAX_WINDOWS - 2;
    let grown = most.min((to - from + (middle - 1) * shortfall) / middle + 1);
    let mut out = vec![head];
    out.extend(cut_windows(text, from, to, grown, overlap));
    out.push(tail);
    (out, grown)
}

/// The order windows are read in: the tail, the head, then the middle by
/// bisection (its half, its quarters, …), at most [`MAX_WINDOWS`]. `offset`
/// turns the points the halving starts from, so which window of each part
/// is read first differs from scan to scan.
pub fn order(windows: usize, offset: usize) -> Vec<usize> {
    let mut order = Vec::with_capacity(windows);
    if windows > 1 {
        order.push(windows - 1);
    }
    if windows > 0 {
        order.push(0);
    }
    if windows > 2 {
        let middle = windows - 2;
        let depth = usize::BITS - middle.leading_zeros();
        let points = 1usize << depth;
        let turn = offset % points;
        let mut taken = vec![false; windows];
        taken[0] = true;
        taken[windows - 1] = true;
        for step in 0..points {
            let reversed = ((step as u64).reverse_bits() >> (64 - depth)) as usize;
            let point = (reversed + turn) % points;
            let index = point * (middle + 1) / points;
            if !taken[index] {
                taken[index] = true;
                order.push(index);
            }
        }
    }
    order.truncate(MAX_WINDOWS);
    order
}

/// Separates two messages in the text a scan windows.
pub const PART_SEPARATOR: &str = "\n\n";

/// The windows of a conversation state (`(role, text)` messages): `None`
/// when it fits one window; else each window's messages, every message
/// carrying the part of its text the window covers, in reading order.
pub fn plan(
    messages: &[(String, String)],
    budget: Budget,
    offset: usize,
) -> Option<Vec<Vec<(String, String)>>> {
    let total: usize = messages.iter().map(|(_, t)| t.len()).sum::<usize>()
        + PART_SEPARATOR.len() * messages.len().saturating_sub(1);
    if total <= budget.size {
        return None;
    }
    let mut text = String::with_capacity(total);
    let mut parts = Vec::with_capacity(messages.len());
    for (i, (role, t)) in messages.iter().enumerate() {
        if i > 0 {
            text.push_str(PART_SEPARATOR);
        }
        let start = text.len();
        text.push_str(t);
        parts.push((role.as_str(), start, text.len()));
    }
    let overlap = budget.overlap.min((budget.size / 2).saturating_sub(1));
    let (windows, _) = cut(&text, budget.size, budget.most.max(budget.size), overlap);
    Some(
        order(windows.len(), offset)
            .into_iter()
            .map(|i| {
                let w = windows[i];
                let mut out: Vec<(String, String)> = parts
                    .iter()
                    .filter_map(|(role, s, e)| {
                        let (a, b) = ((*s).max(w.start), (*e).min(w.end));
                        (a < b).then(|| (role.to_string(), text[a..b].to_string()))
                    })
                    .collect();
                if out.is_empty() {
                    out.push(("user".into(), text[w.start..w.end].to_string()));
                }
                out
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prose(tokens: usize) -> String {
        let mut s = String::new();
        let mut item = 1;
        while s.len() < tokens * 9 / 2 {
            s.push_str(&format!(
                "Item {item}: the committee reviewed the quarterly report on regional water supplies and agreed to meet again. "
            ));
            item += 1;
        }
        s
    }

    /// Upstream `TestEveryPrefixOfTheReadingOrderIsSpread` (42578dd5b).
    #[test]
    fn every_prefix_of_the_reading_order_is_spread() {
        for windows in [3, 4, 10, 37, 100, 256] {
            for offset in [0, 1, 5, 1 << 15, 65_535] {
                let o = order(windows, offset);
                assert!(
                    o.len() == windows && o[0] == windows - 1 && o[1] == 0,
                    "{windows}/{offset}: {o:?}"
                );
                let mut sorted = o.clone();
                sorted.sort_unstable();
                assert_eq!(
                    sorted,
                    (0..windows).collect::<Vec<_>>(),
                    "{windows}/{offset}"
                );
                for read in 3..=windows {
                    let mut prefix = o[..read].to_vec();
                    prefix.sort_unstable();
                    let gap = prefix
                        .windows(2)
                        .map(|w| w[1] - w[0] - 1)
                        .max()
                        .unwrap_or(0);
                    let middle = read - 2;
                    assert!(
                        gap * middle <= 2 * (windows - 1) + middle,
                        "{windows}/{offset}: first {read} leave {gap}"
                    );
                }
            }
        }
    }

    /// Upstream `TestTheWindowsOfALongMessageGrowSoTheBoundCoversIt` (42578dd5b).
    #[test]
    fn the_windows_of_a_long_message_grow_so_the_bound_covers_it() {
        let (size, most, overlap) = (8192, 31_744, 1024);
        for (tokens, fits) in [(100_000, true), (1_000_000, true), (1_800_000, false)] {
            let text = prose(tokens);
            let (windows, grown_size) = cut(&text, size, most, overlap);
            assert_eq!(
                fits,
                windows.len() <= MAX_WINDOWS,
                "{tokens}: {} windows",
                windows.len()
            );
            assert!(
                windows[0].start == 0 && windows.last().unwrap().end == text.len(),
                "{tokens}"
            );
            let grown = windows_of(&text, size, overlap).len() > MAX_WINDOWS;
            assert_eq!(grown, grown_size > size, "{tokens}");
            let tail = windows.last().unwrap();
            assert!(
                !grown || tail.end - tail.start >= size - SNAP - UTF_MAX,
                "{tokens}: tail"
            );
            for (i, w) in windows.iter().enumerate() {
                let ends = i == 0 || i == windows.len() - 1;
                let bytes = w.end - w.start;
                assert!(
                    bytes <= most && !((!grown || ends) && bytes > size),
                    "{tokens}: window {i} has {bytes}"
                );
                if i > 0 {
                    assert!(w.start <= windows[i - 1].end, "{tokens}: gap before {i}");
                }
                assert_eq!(w.rune_start, text[..w.start].chars().count());
            }
        }
        let (windows, _) = cut(&prose(1_000_000), size, size, overlap);
        assert!(windows.len() > MAX_WINDOWS);
    }

    #[test]
    fn a_state_within_one_window_is_not_windowed() {
        let m = vec![("user".to_string(), "short".to_string())];
        assert!(plan(&m, Budget::default(), 0).is_none());
    }

    /// Like upstream `TestAScanOfNamedPartsKeepsTheHistoryAndRequestBoundary`:
    /// every window keeps the roles of the messages it covers.
    #[test]
    fn windows_keep_message_roles_and_cover_the_input() {
        let long = prose(4000);
        let m = vec![
            ("assistant".to_string(), "earlier answer".to_string()),
            ("user".to_string(), long.clone()),
        ];
        let b = Budget {
            size: 4096,
            most: 4096,
            overlap: 256,
            parallel: 4,
        };
        let w = plan(&m, b, 7).unwrap();
        assert!(w.len() > 2);
        // Tail first, then the head (which carries the assistant message).
        assert!(w[0].iter().all(|(r, _)| r == "user"));
        assert_eq!(
            w[1][0],
            ("assistant".to_string(), "earlier answer".to_string())
        );
        let covered: usize = w.iter().flatten().map(|(_, t)| t.len()).sum();
        assert!(covered >= long.len());
        assert!(
            w.iter()
                .all(|x| x.iter().map(|(_, t)| t.len()).sum::<usize>() <= 4096)
        );
    }
}
