//! Ported from vLLM Semantic Router `pkg/classification/lexical/porter2.go` (Apache-2.0) at 42578dd5b;
//! re-implemented in Rust, changes: byte-vector state machine kept, Go maps became match arms.
//!
//! The Snowball English (Porter2) stemmer as rust-stemmers 1.2.0 generates
//! it (the stemmer the bm25 crate used). Input is a lowercase ASCII token, as
//! the tokenizer produces it.

/// The stem of a lowercase ASCII word.
pub fn stem_english(word: &str) -> String {
    if word.len() < 3 {
        return word.to_string();
    }
    if let Some(stem) = exception1(word) {
        return stem.to_string();
    }
    let mut s = Stemmer {
        b: word.as_bytes().to_vec(),
        cursor: 0,
        limit: word.len(),
        limit_backward: 0,
        bra: 0,
        ket: 0,
        p1: 0,
        p2: 0,
        y_found: false,
    };
    s.prelude();
    s.mark_regions();
    s.limit_backward = 0;
    s.cursor = s.limit;
    s.step1a();
    if !s.exception2() {
        for step in [
            Stemmer::step1b,
            Stemmer::step1c,
            Stemmer::step2,
            Stemmer::step3,
            Stemmer::step4,
            Stemmer::step5,
        ] {
            s.cursor = s.limit;
            step(&mut s);
        }
    }
    if s.y_found {
        for c in s.b.iter_mut() {
            if *c == b'Y' {
                *c = b'y';
            }
        }
    }
    String::from_utf8(s.b).unwrap_or_else(|_| word.to_string())
}

struct Stemmer {
    b: Vec<u8>,
    cursor: usize,
    limit: usize,
    limit_backward: usize,
    bra: usize,
    ket: usize,
    p1: usize,
    p2: usize,
    y_found: bool,
}

fn is_vowel(c: u8) -> bool {
    matches!(c, b'a' | b'e' | b'i' | b'o' | b'u' | b'y')
}

fn is_vowel_wxy(c: u8) -> bool {
    is_vowel(c) || matches!(c, b'w' | b'x' | b'Y')
}

fn is_valid_li(c: u8) -> bool {
    matches!(
        c,
        b'c' | b'd' | b'e' | b'g' | b'h' | b'k' | b'm' | b'n' | b'r' | b't'
    )
}

type Among = &'static [(&'static str, i32)];

const STEP1A_APOSTROPHE: Among = &[("'", 1), ("'s'", 1), ("'s", 1)];
const STEP1A_SUFFIXES: Among = &[
    ("ied", 2),
    ("s", 3),
    ("ies", 2),
    ("sses", 1),
    ("ss", -1),
    ("us", -1),
];
const STEP1B_ENDINGS: Among = &[
    ("", 3),
    ("bb", 2),
    ("dd", 2),
    ("ff", 2),
    ("gg", 2),
    ("bl", 1),
    ("mm", 2),
    ("nn", 2),
    ("pp", 2),
    ("rr", 2),
    ("at", 1),
    ("tt", 2),
    ("iz", 1),
];
const STEP1B_SUFFIXES: Among = &[
    ("ed", 2),
    ("eed", 1),
    ("ing", 2),
    ("edly", 2),
    ("eedly", 1),
    ("ingly", 2),
];
const STEP2_SUFFIXES: Among = &[
    ("anci", 3),
    ("enci", 2),
    ("ogi", 13),
    ("li", 16),
    ("bli", 12),
    ("abli", 4),
    ("alli", 8),
    ("fulli", 14),
    ("lessli", 15),
    ("ousli", 10),
    ("entli", 5),
    ("aliti", 8),
    ("biliti", 12),
    ("iviti", 11),
    ("tional", 1),
    ("ational", 7),
    ("alism", 8),
    ("ation", 7),
    ("ization", 6),
    ("izer", 6),
    ("ator", 7),
    ("iveness", 11),
    ("fulness", 9),
    ("ousness", 10),
];
const STEP3_SUFFIXES: Among = &[
    ("icate", 4),
    ("ative", 6),
    ("alize", 3),
    ("iciti", 4),
    ("ical", 4),
    ("tional", 1),
    ("ational", 2),
    ("ful", 5),
    ("ness", 5),
];
const STEP4_SUFFIXES: Among = &[
    ("ic", 1),
    ("ance", 1),
    ("ence", 1),
    ("able", 1),
    ("ible", 1),
    ("ate", 1),
    ("ive", 1),
    ("ize", 1),
    ("iti", 1),
    ("al", 1),
    ("ism", 1),
    ("ion", 2),
    ("er", 1),
    ("ous", 1),
    ("ant", 1),
    ("ent", 1),
    ("ment", 1),
    ("ement", 1),
];

fn step2_replacement(r: i32) -> &'static str {
    match r {
        1 => "tion",
        2 => "ence",
        3 => "ance",
        4 => "able",
        5 => "ent",
        6 => "ize",
        7 => "ate",
        8 => "al",
        9 => "ful",
        10 => "ous",
        11 => "ive",
        12 => "ble",
        14 => "ful",
        15 => "less",
        _ => "",
    }
}

fn step3_replacement(r: i32) -> &'static str {
    match r {
        1 => "tion",
        2 => "ate",
        3 => "al",
        4 => "ic",
        _ => "",
    }
}

fn exception1(word: &str) -> Option<&'static str> {
    Some(match word {
        "andes" => "andes",
        "atlas" => "atlas",
        "bias" => "bias",
        "cosmos" => "cosmos",
        "dying" => "die",
        "early" => "earli",
        "gently" => "gentl",
        "howe" => "howe",
        "idly" => "idl",
        "lying" => "lie",
        "news" => "news",
        "only" => "onli",
        "singly" => "singl",
        "skies" => "sky",
        "skis" => "ski",
        "sky" => "sky",
        "tying" => "tie",
        "ugly" => "ugli",
        _ => return None,
    })
}

const REGION_PREFIXES: [&str; 3] = ["gener", "commun", "arsen"];

impl Stemmer {
    /// Substitute `b[bra..ket]` and adjust the limit and cursor as the
    /// Snowball runtime does.
    fn replace(&mut self, bra: usize, ket: usize, with: &str) {
        let adjustment = with.len() as isize - (ket - bra) as isize;
        self.b.splice(bra..ket, with.bytes());
        self.limit = (self.limit as isize + adjustment) as usize;
        if self.cursor >= ket {
            self.cursor = (self.cursor as isize + adjustment) as usize;
        } else if self.cursor > bra {
            self.cursor = bra;
        }
    }

    fn slice_from(&mut self, with: &str) {
        self.replace(self.bra, self.ket, with);
    }

    fn has_suffix(&self, suffix: &str) -> bool {
        let Some(start) = self.cursor.checked_sub(suffix.len()) else {
            return false;
        };
        start >= self.limit_backward && &self.b[start..self.cursor] == suffix.as_bytes()
    }

    /// The result of the longest entry ending at the cursor, moving the
    /// cursor to its start; 0 when none matches.
    fn find_suffix(&mut self, entries: Among) -> i32 {
        let mut best: Option<usize> = None;
        for (i, (text, _)) in entries.iter().enumerate() {
            if self.has_suffix(text) && best.is_none_or(|b| text.len() > entries[b].0.len()) {
                best = Some(i);
            }
        }
        match best {
            None => 0,
            Some(b) => {
                self.cursor -= entries[b].0.len();
                entries[b].1
            }
        }
    }

    fn prelude(&mut self) {
        if self.b.first() == Some(&b'\'') {
            self.bra = 0;
            self.ket = 1;
            self.cursor = 0;
            self.slice_from("");
        }
        if self.b.first() == Some(&b'y') {
            self.b[0] = b'Y';
            self.y_found = true;
        }
        for i in 0..self.b.len().saturating_sub(1) {
            if is_vowel(self.b[i]) && self.b[i + 1] == b'y' {
                self.b[i + 1] = b'Y';
                self.y_found = true;
            }
        }
        self.cursor = 0;
    }

    fn gopast_vowel_then_consonant(&mut self) -> bool {
        while self.cursor < self.limit && !is_vowel(self.b[self.cursor]) {
            self.cursor += 1;
        }
        if self.cursor >= self.limit {
            return false;
        }
        self.cursor += 1;
        while self.cursor < self.limit && is_vowel(self.b[self.cursor]) {
            self.cursor += 1;
        }
        if self.cursor >= self.limit {
            return false;
        }
        self.cursor += 1;
        true
    }

    fn mark_regions(&mut self) {
        self.p1 = self.limit;
        self.p2 = self.limit;
        self.cursor = 0;
        let mut prefixed = false;
        for prefix in REGION_PREFIXES {
            if self.b.starts_with(prefix.as_bytes()) {
                self.cursor = prefix.len();
                prefixed = true;
                break;
            }
        }
        if !prefixed && !self.gopast_vowel_then_consonant() {
            self.cursor = 0;
            return;
        }
        self.p1 = self.cursor;
        if self.gopast_vowel_then_consonant() {
            self.p2 = self.cursor;
        }
        self.cursor = 0;
    }

    /// A short syllable ending at the cursor.
    fn shortv(&self) -> bool {
        let c = self.cursor;
        if c >= 3
            && c - 3 >= self.limit_backward
            && !is_vowel_wxy(self.b[c - 1])
            && is_vowel(self.b[c - 2])
            && !is_vowel(self.b[c - 3])
        {
            return true;
        }
        c >= 2
            && c - 2 == self.limit_backward
            && !is_vowel(self.b[c - 1])
            && is_vowel(self.b[c - 2])
    }

    fn r1(&self) -> bool {
        self.p1 <= self.cursor
    }

    fn r2(&self) -> bool {
        self.p2 <= self.cursor
    }

    fn has_vowel_before(&self, end: usize) -> bool {
        (self.limit_backward..end).any(|i| is_vowel(self.b[i]))
    }

    fn step1a(&mut self) {
        self.ket = self.cursor;
        if self.find_suffix(STEP1A_APOSTROPHE) != 0 {
            self.bra = self.cursor;
            self.slice_from("");
        } else {
            self.cursor = self.limit;
        }
        self.ket = self.cursor;
        match self.find_suffix(STEP1A_SUFFIXES) {
            1 => {
                self.bra = self.cursor;
                self.slice_from("ss");
            }
            2 => {
                self.bra = self.cursor;
                if self.cursor >= 2 && self.cursor - 2 >= self.limit_backward {
                    self.slice_from("i");
                } else {
                    self.slice_from("ie");
                }
            }
            3 => {
                self.bra = self.cursor;
                // Delete the s if a vowel precedes the letter before it.
                if self.cursor >= 1
                    && self.cursor > self.limit_backward
                    && self.has_vowel_before(self.cursor - 1)
                {
                    self.slice_from("");
                }
            }
            _ => {}
        }
    }

    fn exception2(&self) -> bool {
        matches!(
            &self.b[self.limit_backward..self.limit],
            b"succeed"
                | b"proceed"
                | b"exceed"
                | b"canning"
                | b"inning"
                | b"earring"
                | b"herring"
                | b"outing"
        )
    }

    fn step1b(&mut self) {
        self.ket = self.cursor;
        match self.find_suffix(STEP1B_SUFFIXES) {
            1 => {
                self.bra = self.cursor;
                if self.r1() {
                    self.slice_from("ee");
                }
            }
            2 => {
                self.bra = self.cursor;
                if !self.has_vowel_before(self.cursor) {
                    return;
                }
                self.slice_from("");
                let end = self.cursor;
                match self.find_suffix(STEP1B_ENDINGS) {
                    1 => {
                        self.cursor = end;
                        self.replace(end, end, "e");
                    }
                    2 => {
                        self.cursor = end;
                        self.ket = end;
                        self.bra = end - 1;
                        self.slice_from("");
                    }
                    3 => {
                        self.cursor = end;
                        if end == self.p1 && self.shortv() {
                            self.replace(end, end, "e");
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn step1c(&mut self) {
        self.ket = self.cursor;
        if !self.has_suffix("y") && !self.has_suffix("Y") {
            return;
        }
        self.cursor -= 1;
        self.bra = self.cursor;
        if self.cursor >= 1
            && self.cursor - 1 > self.limit_backward
            && !is_vowel(self.b[self.cursor - 1])
        {
            self.slice_from("i");
        }
    }

    fn step2(&mut self) {
        self.ket = self.cursor;
        let result = self.find_suffix(STEP2_SUFFIXES);
        if result == 0 {
            return;
        }
        self.bra = self.cursor;
        if !self.r1() {
            return;
        }
        match result {
            13 => {
                if self.has_suffix("l") {
                    self.slice_from("og");
                }
            }
            16 => {
                if self.cursor >= 1
                    && self.cursor > self.limit_backward
                    && is_valid_li(self.b[self.cursor - 1])
                {
                    self.slice_from("");
                }
            }
            r => self.slice_from(step2_replacement(r)),
        }
    }

    fn step3(&mut self) {
        self.ket = self.cursor;
        let result = self.find_suffix(STEP3_SUFFIXES);
        if result == 0 {
            return;
        }
        self.bra = self.cursor;
        if !self.r1() {
            return;
        }
        match result {
            5 => self.slice_from(""),
            6 => {
                if self.r2() {
                    self.slice_from("");
                }
            }
            r => self.slice_from(step3_replacement(r)),
        }
    }

    fn step4(&mut self) {
        self.ket = self.cursor;
        let result = self.find_suffix(STEP4_SUFFIXES);
        if result == 0 {
            return;
        }
        self.bra = self.cursor;
        if !self.r2() {
            return;
        }
        if result == 2 && !self.has_suffix("s") && !self.has_suffix("t") {
            return;
        }
        self.slice_from("");
    }

    fn step5(&mut self) {
        self.ket = self.cursor;
        if self.has_suffix("e") {
            self.cursor -= 1;
            self.bra = self.cursor;
            if self.r2() || (self.r1() && !self.shortv()) {
                self.slice_from("");
            }
        } else if self.has_suffix("l") {
            self.cursor -= 1;
            self.bra = self.cursor;
            if self.r2() && self.has_suffix("l") {
                self.slice_from("");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upstream `TestStemEnglishMatchesSnowballVocabulary` (42578dd5b): every
    /// seventh word of the Snowball English vocabulary with its stem.
    #[test]
    fn stem_english_matches_snowball_vocabulary() {
        let sample = include_str!("../../tests/vllm_sr/porter2_sample.txt");
        let mut words = 0;
        let mut wrong = Vec::new();
        for line in sample.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() != 2 {
                continue;
            }
            words += 1;
            let got = stem_english(f[0]);
            if got != f[1] {
                wrong.push(format!("{} -> {got}, want {}", f[0], f[1]));
            }
        }
        assert!(
            wrong.is_empty(),
            "{} wrong: {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(20)]
        );
        assert!(words >= 1000, "only {words} words read");
    }

    /// Upstream `TestStemEnglishExamples` (42578dd5b).
    #[test]
    fn stem_english_examples() {
        for (word, want) in [
            ("connection", "connect"),
            ("connections", "connect"),
            ("connective", "connect"),
            ("connected", "connect"),
            ("connecting", "connect"),
            ("running", "run"),
            ("generously", "generous"),
            ("skies", "sky"),
            ("yes", "yes"),
            ("sayyid", "sayyid"),
            ("ab", "ab"),
            ("can't", "can't"),
            ("3.14", "3.14"),
            ("debugging", "debug"),
        ] {
            assert_eq!(stem_english(word), want, "{word}");
        }
    }
}
