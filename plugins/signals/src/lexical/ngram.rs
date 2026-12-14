//! Ported from vLLM Semantic Router `pkg/classification/lexical/ngram.go` (Apache-2.0) at
//! 42578dd5b; re-implemented in Rust, changes: none in behavior.
//!
//! Character n-gram similarity (ngrammatic's warp-2 similarity with space
//! padding) between the words of a text and a rule's keywords: tolerates
//! typos.

use std::collections::HashMap;

use super::{Match, Rule, Text};

/// Corpus matches a search keeps (the binding searched with a limit of 10).
const RESULT_LIMIT: usize = 10;

#[derive(Debug, Clone)]
struct Entry {
    /// Characters of the padded text.
    length: usize,
    keywords: Vec<usize>,
}

/// The distinct n-grams of a padded text and its length in characters.
#[derive(Debug, Clone, Default)]
pub(crate) struct PaddedGrams {
    grams: Vec<(String, usize)>,
    length: usize,
}

/// A rule's keywords, indexed. The threshold is a similarity in `[0, 1]`;
/// arities below 2 use 2.
#[derive(Debug, Clone)]
pub struct Ngram {
    rule: Rule,
    arity: usize,
    corpus: Vec<Entry>,
    /// gram -> (entry, count)
    grams: HashMap<String, Vec<(usize, usize)>>,
}

/// The distinct character n-grams of `padded` with their counts, in
/// first-occurrence order. A text shorter in bytes than the arity has none.
fn count_grams(padded: &str, arity: usize) -> Vec<(String, usize)> {
    if arity > padded.len() {
        return Vec::new();
    }
    let mut starts: Vec<usize> = padded.char_indices().map(|(i, _)| i).collect();
    starts.push(padded.len());
    let mut grams: Vec<(String, usize)> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut i = 0;
    while i + arity < starts.len() {
        let gram = &padded[starts[i]..starts[i + arity]];
        match index.get(gram) {
            Some(at) => grams[*at].1 += 1,
            None => {
                index.insert(gram, grams.len());
                grams.push((gram.to_string(), 1));
            }
        }
        i += 1;
    }
    grams
}

fn similarity(same: usize, all: isize) -> f32 {
    if all == 0 {
        return 0.0;
    }
    let all = all as f32;
    let diff = all - same as f32;
    let squared = all * all;
    (squared - diff * diff) / squared
}

fn pad_of(arity: usize) -> String {
    " ".repeat(arity - 1)
}

impl Ngram {
    pub fn new(rule: Rule, arity: usize) -> Result<Self, String> {
        rule.validate()?;
        let arity = arity.max(2);
        let pad = pad_of(arity);
        let mut m = Self {
            rule,
            arity,
            corpus: Vec::new(),
            grams: HashMap::new(),
        };
        let mut by_text: HashMap<String, usize> = HashMap::new();
        for i in 0..m.rule.keywords.len() {
            let text = m.rule.normalized(&m.rule.keywords[i]);
            if let Some(e) = by_text.get(&text) {
                m.corpus[*e].keywords.push(i);
                continue;
            }
            let entry = m.corpus.len();
            let padded = format!("{pad}{text}{pad}");
            m.corpus.push(Entry {
                length: padded.chars().count(),
                keywords: vec![i],
            });
            for (g, c) in count_grams(&padded, arity) {
                m.grams.entry(g).or_default().push((entry, c));
            }
            by_text.insert(text, entry);
        }
        Ok(m)
    }

    pub fn rule(&self) -> &Rule {
        &self.rule
    }

    fn padded(&self, text: &Text, query: &str) -> PaddedGrams {
        let key = (self.arity, query.to_string());
        if let Some(g) = text.grams.borrow().get(&key) {
            return g.clone();
        }
        let pad = pad_of(self.arity);
        let padded = format!("{pad}{query}{pad}");
        let g = PaddedGrams {
            grams: count_grams(&padded, self.arity),
            length: padded.chars().count(),
        };
        text.grams.borrow_mut().insert(key, g.clone());
        g
    }

    /// Up to ten corpus entries at least the threshold similar to `query`,
    /// most similar first; ties keep corpus order.
    fn search(&self, text: &Text, query: &str, same: &mut [usize]) -> Vec<(usize, f32)> {
        let padded = self.padded(text, query);
        let mut touched = Vec::new();
        for (gram, count) in &padded.grams {
            for (entry, c) in self.grams.get(gram).into_iter().flatten() {
                if same[*entry] == 0 {
                    touched.push(*entry);
                }
                same[*entry] += (*count).min(*c);
            }
        }
        touched.sort_unstable();
        let mut results = Vec::new();
        for entry in touched {
            let shared = same[entry];
            same[entry] = 0;
            let mut all: isize = 0;
            if padded.length >= self.arity && self.corpus[entry].length >= self.arity {
                all = (padded.length + self.corpus[entry].length + 2) as isize
                    - (2 * self.arity + shared) as isize;
            }
            let s = similarity(shared, all);
            if s >= self.rule.threshold {
                results.push((entry, s));
            }
        }
        results.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        results.truncate(RESULT_LIMIT);
        results
    }

    /// Search every word of the text, then the whole text when keywords
    /// remain unmatched, and apply the operator. Keywords are reported in
    /// the order they first match.
    pub fn matches(&self, text: &Text) -> Option<Match> {
        let keywords = &self.rule.keywords;
        let mut same = vec![0usize; self.corpus.len()];
        let mut matched = vec![false; keywords.len()];
        let (mut found, mut sims) = (Vec::new(), Vec::new());
        let collect = |results: Vec<(usize, f32)>,
                       matched: &mut Vec<bool>,
                       found: &mut Vec<String>,
                       sims: &mut Vec<f32>| {
            for (entry, s) in results {
                for i in &self.corpus[entry].keywords {
                    if !matched[*i] {
                        matched[*i] = true;
                        found.push(keywords[*i].clone());
                        sims.push(s);
                    }
                }
            }
        };
        for word in text.ngram_words(self.rule.case_sensitive) {
            let r = self.search(text, word, &mut same);
            collect(r, &mut matched, &mut found, &mut sims);
        }
        if found.len() < keywords.len() {
            let whole = text.input(self.rule.case_sensitive).to_string();
            let r = self.search(text, &whole, &mut same);
            collect(r, &mut matched, &mut found, &mut sims);
        }
        self.rule.decide(found, sims)
    }
}
