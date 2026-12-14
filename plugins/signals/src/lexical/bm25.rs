//! Ported from vLLM Semantic Router `pkg/classification/lexical/bm25.go` (Apache-2.0) at
//! 42578dd5b; re-implemented in Rust, changes: none in behavior.
//!
//! Okapi BM25 with each keyword of a rule as its own document and the rule's
//! keywords as the corpus, in `f32` exactly as the bm25 crate computes it.

use std::collections::HashMap;

use super::{Match, Rule, Text, tokenize};

const K1: f32 = 1.2;
const B: f32 = 0.75;
const FALLBACK_AVGDL: f32 = 256.0;

/// A rule's keywords, indexed. The threshold is a BM25 score.
#[derive(Debug, Clone)]
pub struct Bm25 {
    rule: Rule,
    /// token -> (keyword index, IDF times the token's weight in it)
    postings: HashMap<String, Vec<(usize, f32)>>,
}

fn first_occurrence(tokens: &[String], i: usize) -> bool {
    !tokens[..i].contains(&tokens[i])
}

fn term_weight(frequency: f32, length: f32, avgdl: f32) -> f32 {
    let numerator = frequency * (K1 + 1.0);
    let norm = (1.0 - B) + B * (length / avgdl);
    numerator / (frequency + K1 * norm)
}

fn idf(documents: f32, containing: f32) -> f32 {
    let x = 1.0 + (documents - containing + 0.5) / (containing + 0.5);
    (x as f64).ln() as f32
}

impl Bm25 {
    pub fn new(rule: Rule) -> Result<Self, String> {
        rule.validate()?;
        let documents: Vec<Vec<String>> = rule
            .keywords
            .iter()
            .map(|k| tokenize(&rule.normalized(k)))
            .collect();
        let total: usize = documents.iter().map(Vec::len).sum();
        let mut avgdl = (total as f64 / documents.len() as f64) as f32;
        if avgdl <= 0.0 {
            avgdl = FALLBACK_AVGDL;
        }
        let mut frequency: HashMap<&str, usize> = HashMap::new();
        for d in &documents {
            for i in 0..d.len() {
                if first_occurrence(d, i) {
                    *frequency.entry(d[i].as_str()).or_default() += 1;
                }
            }
        }
        let corpus = documents.len() as f32;
        let mut postings: HashMap<String, Vec<(usize, f32)>> = HashMap::new();
        for (k, d) in documents.iter().enumerate() {
            let length = d.len() as f32;
            for (i, token) in d.iter().enumerate() {
                if !first_occurrence(d, i) {
                    continue;
                }
                let occurrences = d.iter().filter(|t| *t == token).count() as f32;
                let weight = idf(corpus, frequency[token.as_str()] as f32)
                    * term_weight(occurrences, length, avgdl);
                postings.entry(token.clone()).or_default().push((k, weight));
            }
        }
        Ok(Self { rule, postings })
    }

    pub fn rule(&self) -> &Rule {
        &self.rule
    }

    /// Score the text and apply the operator. Keywords scoring at least the
    /// threshold match, best first; equal scores keep declaration order.
    pub fn matches(&self, text: &Text) -> Option<Match> {
        let keywords = &self.rule.keywords;
        let mut scores: Vec<f32> = Vec::new();
        let mut hit: Vec<bool> = Vec::new();
        for token in text.bm25_tokens(self.rule.case_sensitive) {
            let Some(postings) = self.postings.get(token) else {
                continue;
            };
            if scores.is_empty() {
                scores = vec![0.0; keywords.len()];
                hit = vec![false; keywords.len()];
            }
            for (k, w) in postings {
                scores[*k] += *w;
                hit[*k] = true;
            }
        }
        if scores.is_empty() {
            return self.rule.decide(Vec::new(), Vec::new());
        }
        let mut order: Vec<usize> = (0..keywords.len()).filter(|i| hit[*i]).collect();
        order.sort_by(|a, b| {
            scores[*b]
                .partial_cmp(&scores[*a])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let (mut matched, mut matched_scores) = (Vec::new(), Vec::new());
        for i in order {
            if scores[i] >= self.rule.threshold {
                matched.push(keywords[i].clone());
                matched_scores.push(scores[i]);
            }
        }
        self.rule.decide(matched, matched_scores)
    }
}
