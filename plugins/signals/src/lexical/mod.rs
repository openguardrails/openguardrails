//! Ported from vLLM Semantic Router `pkg/classification/lexical/rule.go` (Apache-2.0) at
//! 42578dd5b; re-implemented in Rust, changes: `Text` caches with `OnceCell`/`RefCell` instead of
//! pointer slots.
//!
//! BM25 and character n-gram keyword rules. Both reproduce the bm25 2.3.2
//! and ngrammatic 0.7.0 crates (same tokenizer, same `f32` operations, same
//! AND / OR / NOR semantics), so thresholds written for vLLM Semantic Router
//! keep their meaning. Keywords with equal scores are reported in
//! declaration order. Upstream's recorded fixtures check the equivalence
//! (`tests/vllm_sr/keyword_binding_fixtures.json.gz`).

pub mod bm25;
pub mod ngram;
pub mod porter2;
pub mod tokenize;

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;

pub use bm25::Bm25;
pub use ngram::Ngram;
pub use porter2::stem_english;
pub use tokenize::tokenize;

/// How a rule combines its keywords.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    /// Any keyword matches.
    Or,
    /// Every keyword matches.
    And,
    /// No keyword matches.
    Nor,
}

impl Operator {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "OR" => Some(Self::Or),
            "AND" => Some(Self::And),
            "NOR" => Some(Self::Nor),
            _ => None,
        }
    }
}

/// One keyword rule.
#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub name: String,
    pub operator: Operator,
    pub keywords: Vec<String>,
    pub threshold: f32,
    pub case_sensitive: bool,
}

/// A matching rule: the keywords that matched with their scores, best
/// first. A NOR rule matches with no keywords.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Match {
    pub keywords: Vec<String>,
    pub scores: Vec<f32>,
    pub match_count: usize,
    pub total_keywords: usize,
}

impl Rule {
    fn validate(&self) -> Result<(), String> {
        if self.keywords.is_empty() {
            return Err(format!("keyword rule {:?} has no keywords", self.name));
        }
        Ok(())
    }

    /// Apply the operator to the matched keywords.
    fn decide(&self, keywords: Vec<String>, scores: Vec<f32>) -> Option<Match> {
        let matched = match self.operator {
            Operator::Or => !keywords.is_empty(),
            Operator::And => keywords.len() == self.keywords.len(),
            Operator::Nor => {
                return keywords.is_empty().then(|| Match {
                    total_keywords: self.keywords.len(),
                    ..Default::default()
                });
            }
        };
        matched.then_some(Match {
            match_count: keywords.len(),
            total_keywords: self.keywords.len(),
            keywords,
            scores,
        })
    }

    fn normalized(&self, keyword: &str) -> String {
        if self.case_sensitive {
            keyword.to_string()
        } else {
            keyword.to_lowercase()
        }
    }
}

/// The analyses of one input that several rules share, so a request
/// tokenizes its text once per variant however many rules read it.
pub struct Text {
    raw: String,
    lower: OnceCell<String>,
    /// `[case-insensitive, case-sensitive]`
    tokens: [OnceCell<Vec<String>>; 2],
    words: [OnceCell<Vec<String>>; 2],
    grams: RefCell<HashMap<(usize, String), ngram::PaddedGrams>>,
}

impl Text {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            raw: text.into(),
            lower: OnceCell::new(),
            tokens: Default::default(),
            words: Default::default(),
            grams: RefCell::default(),
        }
    }

    /// The text as a rule reads it: lowercased unless case-sensitive.
    fn input(&self, case_sensitive: bool) -> &str {
        if case_sensitive {
            &self.raw
        } else {
            self.lower.get_or_init(|| self.raw.to_lowercase())
        }
    }

    fn bm25_tokens(&self, case_sensitive: bool) -> &[String] {
        self.tokens[case_sensitive as usize].get_or_init(|| tokenize(self.input(case_sensitive)))
    }

    fn ngram_words(&self, case_sensitive: bool) -> &[String] {
        self.words[case_sensitive as usize].get_or_init(|| {
            self.input(case_sensitive)
                .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect()
        })
    }
}

#[cfg(test)]
mod fixtures;
