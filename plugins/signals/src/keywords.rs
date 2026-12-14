//! Ported from vLLM Semantic Router `pkg/classification/keyword_classifier_regex.go`,
//! `keyword_text.go` and `keyword_classifier_dispatch.go` (`measureMatch`) (Apache-2.0) at
//! 42578dd5b; re-implemented in Rust, changes: literal keywords only (CEL `matches` covers
//! patterns), case folding by `to_lowercase`, Thai/Lao/Khmer/Myanmar keywords match as
//! substrings without upstream's per-edge cluster checks.
//!
//! Literal keyword occurrences, as vllm-sr's keyword rules with a `count` or
//! `density` predicate read them: a keyword made of letters or digits
//! counts only where it is a word of its own (its neighbours are not
//! letters, digits or `_`), except in scripts written without spaces (Chinese,
//! Japanese, Korean, Thai, Lao, Khmer, Myanmar), where any occurrence counts.
//! A punctuation-only keyword is a plain substring. Matching is
//! case-insensitive.

/// A compiled keyword list.
#[derive(Debug, Clone, PartialEq)]
pub struct Keywords {
    words: Vec<Keyword>,
}

#[derive(Debug, Clone, PartialEq)]
struct Keyword {
    original: String,
    lower: String,
    boundary: bool,
}

/// Han, Hiragana, Katakana and Hangul.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F
        | 0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9D
        | 0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF)
}

/// Letters and marks of the unspaced syllabic scripts (Thai, Lao, Khmer,
/// Myanmar); their digits are excluded so a digit keyword keeps boundaries.
pub fn is_syllabic(c: char) -> bool {
    let n = c as u32;
    let range = matches!(n, 0x0E00..=0x0EFF | 0x1780..=0x17FF | 0x19E0..=0x19FF | 0x1000..=0x109F);
    range && !c.is_numeric()
}

fn is_unspaced(c: char) -> bool {
    is_cjk(c) || is_syllabic(c)
}

fn blocks_boundary(c: char) -> bool {
    c.is_numeric() || (c.is_alphabetic() && !is_unspaced(c))
}

impl Keywords {
    /// Compile a list; empty keywords are dropped.
    pub fn new<S: AsRef<str>>(keywords: &[S]) -> Self {
        let words = keywords
            .iter()
            .map(|k| k.as_ref())
            .filter(|k| !k.is_empty())
            .map(|k| Keyword {
                original: k.to_string(),
                lower: k.to_lowercase(),
                boundary: !k.chars().any(is_unspaced)
                    && k.chars().any(|c| c.is_alphanumeric() || c == '_'),
            })
            .collect();
        Self { words }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// How often the keywords occur in `text` (non-overlapping per keyword)
    /// and which of them occur, in list order.
    pub fn occurrences(&self, text: &str) -> (usize, Vec<String>) {
        let lower = text.to_lowercase();
        let mut count = 0;
        let mut found = Vec::new();
        for k in &self.words {
            let n = places(&lower, &k.lower, k.boundary);
            if n > 0 {
                count += n;
                found.push(k.original.clone());
            }
        }
        (count, found)
    }

    /// Occurrences.
    pub fn count(&self, text: &str) -> usize {
        self.occurrences(text).0
    }

    /// Occurrences per 1,000 characters; an empty text has a density of 0.
    pub fn density(&self, text: &str) -> f64 {
        let chars = text.chars().count();
        if chars == 0 {
            return 0.0;
        }
        1000.0 * self.count(text) as f64 / chars as f64
    }
}

fn places(text: &str, keyword: &str, boundary: bool) -> usize {
    let mut n = 0;
    let mut offset = 0;
    while offset < text.len() {
        let Some(i) = text[offset..].find(keyword) else {
            break;
        };
        let (start, end) = (offset + i, offset + i + keyword.len());
        if !boundary || accept(text, start, end) {
            n += 1;
            offset = end;
        } else {
            // Move one character past a rejected match so a later valid
            // occurrence is still considered.
            offset = start + text[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    n
}

fn accept(text: &str, start: usize, end: usize) -> bool {
    let prev = text[..start].chars().next_back();
    let next = text[end..].chars().next();
    prev.is_none_or(|c| c != '_' && !blocks_boundary(c))
        && next.is_none_or(|c| c != '_' && !blocks_boundary(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Behaviour of upstream `keyword_classifier_literal_boundaries_test.go`,
    /// `keyword_classifier_unspaced_scripts_test.go` and `keyword_count_test.go`
    /// (42578dd5b) for literal keywords.
    #[test]
    fn literal_keywords_respect_word_boundaries() {
        let k = Keywords::new(&["api", "C++", "退款", "test_id"]);
        for (text, count) in [
            ("call the API now", 1),
            ("rapid apis", 0),
            ("api_key", 0),
            ("api-key, API.", 2),
            ("I write C++ and c++", 2),
            ("我要退款，退款！", 2),
            ("test_id test_idx", 1),
            ("", 0),
        ] {
            assert_eq!(k.count(text), count, "{text}");
        }
        let (n, found) = k.occurrences("api and 退款");
        assert_eq!((n, found), (2, vec!["api".to_string(), "退款".to_string()]));
    }

    #[test]
    fn density_is_per_thousand_characters() {
        let k = Keywords::new(&["refund"]);
        assert_eq!(k.density(""), 0.0);
        let text = "refund ".repeat(10);
        assert!((k.density(&text) - 1000.0 * 10.0 / 70.0).abs() < 1e-9);
    }
}
