//! Ported from vLLM Semantic Router `pkg/classification/lexical/tokenize.go` and `stopwords.go`
//! (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes: transliteration is the `deunicode`
//! crate 1.6.2 itself (upstream re-implemented its tables), lowercasing is `str::to_lowercase`.
//!
//! The bm25 crate's English tokenizer: transliterate to ASCII, lowercase,
//! split into Unicode words, drop NLTK English stop words, stem (Porter2).

use std::collections::HashMap;

use super::porter2::stem_english;

/// The NLTK English stop-word list (stop-words crate 0.9.0).
const STOP_WORDS: &[&str] = &[
    "i",
    "me",
    "my",
    "myself",
    "we",
    "our",
    "ours",
    "ourselves",
    "you",
    "you're",
    "you've",
    "you'll",
    "you'd",
    "your",
    "yours",
    "yourself",
    "yourselves",
    "he",
    "him",
    "his",
    "himself",
    "she",
    "she's",
    "her",
    "hers",
    "herself",
    "it",
    "it's",
    "its",
    "itself",
    "they",
    "them",
    "their",
    "theirs",
    "themselves",
    "what",
    "which",
    "who",
    "whom",
    "this",
    "that",
    "that'll",
    "these",
    "those",
    "am",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "have",
    "has",
    "had",
    "having",
    "do",
    "does",
    "did",
    "doing",
    "a",
    "an",
    "the",
    "and",
    "but",
    "if",
    "or",
    "because",
    "as",
    "until",
    "while",
    "of",
    "at",
    "by",
    "for",
    "with",
    "about",
    "against",
    "between",
    "into",
    "through",
    "during",
    "before",
    "after",
    "above",
    "below",
    "to",
    "from",
    "up",
    "down",
    "in",
    "out",
    "on",
    "off",
    "over",
    "under",
    "again",
    "further",
    "then",
    "once",
    "here",
    "there",
    "when",
    "where",
    "why",
    "how",
    "all",
    "any",
    "both",
    "each",
    "few",
    "more",
    "most",
    "other",
    "some",
    "such",
    "no",
    "nor",
    "not",
    "only",
    "own",
    "same",
    "so",
    "than",
    "too",
    "very",
    "s",
    "t",
    "can",
    "will",
    "just",
    "don",
    "don't",
    "should",
    "should've",
    "now",
    "d",
    "ll",
    "m",
    "o",
    "re",
    "ve",
    "y",
    "ain",
    "aren",
    "aren't",
    "couldn",
    "couldn't",
    "didn",
    "didn't",
    "doesn",
    "doesn't",
    "hadn",
    "hadn't",
    "hasn",
    "hasn't",
    "haven",
    "haven't",
    "isn",
    "isn't",
    "ma",
    "mightn",
    "mightn't",
    "mustn",
    "mustn't",
    "needn",
    "needn't",
    "shan",
    "shan't",
    "shouldn",
    "shouldn't",
    "wasn",
    "wasn't",
    "weren",
    "weren't",
    "won",
    "won't",
    "wouldn",
    "wouldn't",
];

fn is_stop_word(w: &str) -> bool {
    STOP_WORDS.contains(&w)
}

/// Tokens of `text` as the bm25 crate's English tokenizer makes them.
pub fn tokenize(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let ascii = deunicode::deunicode(text).to_ascii_lowercase();
    let mut stems: HashMap<&str, String> = HashMap::new();
    let mut out = Vec::new();
    for word in ascii_words(&ascii) {
        if is_stop_word(word) {
            continue;
        }
        let stem = stems.entry(word).or_insert_with(|| stem_english(word));
        out.push(stem.clone());
    }
    out
}

/// Word-break classes of ASCII characters (Unicode Standard Annex #29).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wb {
    Other,
    Cr,
    Lf,
    Newline,
    Space,
    Letter,
    Numeric,
    MidLetter,
    MidNum,
    MidNumLet,
    SingleQuote,
    ExtendNumLet,
}

fn class(c: u8) -> Wb {
    match c {
        b'a'..=b'z' | b'A'..=b'Z' => Wb::Letter,
        b'0'..=b'9' => Wb::Numeric,
        b'\r' => Wb::Cr,
        b'\n' => Wb::Lf,
        0x0b | 0x0c => Wb::Newline,
        b' ' => Wb::Space,
        b':' => Wb::MidLetter,
        b',' | b';' => Wb::MidNum,
        b'.' => Wb::MidNumLet,
        b'\'' => Wb::SingleQuote,
        b'_' => Wb::ExtendNumLet,
        _ => Wb::Other,
    }
}

fn mid_letter_q(w: Wb) -> bool {
    matches!(w, Wb::MidLetter | Wb::MidNumLet | Wb::SingleQuote)
}

fn mid_num_q(w: Wb) -> bool {
    matches!(w, Wb::MidNum | Wb::MidNumLet | Wb::SingleQuote)
}

/// Split ASCII text at Unicode word boundaries and keep the segments that
/// contain a letter or digit (unicode-segmentation's `unicode_words`).
fn ascii_words(text: &str) -> Vec<&str> {
    let b = text.as_bytes();
    let n = b.len();
    if n == 0 {
        return Vec::new();
    }
    let c: Vec<Wb> = b.iter().map(|x| class(*x)).collect();
    let mut words = Vec::new();
    let mut start = 0;
    for i in 1..=n {
        if i < n && !boundary(&c, i) {
            continue;
        }
        if c[start..i]
            .iter()
            .any(|w| matches!(w, Wb::Letter | Wb::Numeric))
        {
            words.push(&text[start..i]);
        }
        start = i;
    }
    words
}

/// Whether rules WB3 to WB999 break between `i-1` and `i`.
fn boundary(c: &[Wb], i: usize) -> bool {
    use Wb::*;
    let (prev, cur) = (c[i - 1], c[i]);
    let before = if i >= 2 { c[i - 2] } else { Other };
    let after = c.get(i + 1).copied().unwrap_or(Other);
    if prev == Cr && cur == Lf {
        return false;
    }
    if matches!(prev, Cr | Lf | Newline) || matches!(cur, Cr | Lf | Newline) {
        return true;
    }
    if prev == Space && cur == Space {
        return false;
    }
    if prev == Letter && cur == Letter {
        return false;
    }
    if prev == Letter && mid_letter_q(cur) && after == Letter {
        return false;
    }
    if before == Letter && mid_letter_q(prev) && cur == Letter {
        return false;
    }
    if matches!(prev, Numeric | Letter) && matches!(cur, Numeric | Letter) {
        return false;
    }
    if before == Numeric && mid_num_q(prev) && cur == Numeric {
        return false;
    }
    if prev == Numeric && mid_num_q(cur) && after == Numeric {
        return false;
    }
    if matches!(prev, Letter | Numeric | ExtendNumLet) && cur == ExtendNumLet {
        return false;
    }
    if prev == ExtendNumLet && matches!(cur, Letter | Numeric) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_stems() {
        assert_eq!(
            tokenize("The connections are RUNNING; it's 3.14, don't_stop!"),
            vec!["connect", "run", "3.14", "don't_stop"]
        );
        assert_eq!(tokenize("gemüse, Gießen"), vec!["gemus", "giessen"]);
        assert!(tokenize("").is_empty());
    }
}
