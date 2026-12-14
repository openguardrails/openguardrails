//! CEL functions over text that routing rules, model router conditions and
//! guardrail conditions call (vllm-sr's keyword signal, `pkg/classification/keyword_classifier*.go`,
//! as functions on OGR's content facts instead of a signal type):
//!
//! | Function | Returns |
//! | --- | --- |
//! | `bm25(text, ["kw", …], threshold)` | keywords whose BM25 score reaches `threshold`, best first |
//! | `ngram(text, ["kw", …], threshold)` / `ngram(text, kws, threshold, arity)` | keywords a word of the text resembles (character n-gram similarity in `[0, 1]`, default arity 3), tolerating typos |
//! | `keyword_count(text, ["kw", …])` | occurrences of the literal keywords (words of their own, case-insensitive) |
//! | `keyword_density(text, ["kw", …])` | occurrences per 1,000 characters |
//! | `stems(text)` | the text's stemmed tokens (English stop words removed): `"refund" in stems(last_user_text)` |
//!
//! vllm-sr's operators are list sizes: OR `size() > 0`, AND `size() == n`, NOR `size() == 0`.
//! Matchers whose keyword list and numbers are literals in the expression are
//! compiled when the expression is compiled ([`Lexicon::compile`]); others are
//! compiled on the call. An expression that calls none pays nothing.

use std::collections::HashMap;
use std::sync::Arc;

use cel::common::ast::{EntryExpr, Expr, IdedExpr, LiteralValue};
use cel::extractors::Arguments;
use cel::objects::Value;
use cel::{ExecutionError, Program};

use crate::keywords::Keywords;
use crate::lexical::{Bm25, Ngram, Operator, Rule, Text, tokenize};

/// The functions, by name.
pub const FUNCTIONS: [&str; 5] = ["bm25", "ngram", "keyword_count", "keyword_density", "stems"];

/// Default arity of `ngram`.
pub const DEFAULT_ARITY: usize = 3;

type Key = (Vec<String>, u32, usize);

/// Matchers compiled for one expression.
#[derive(Default)]
pub struct Lexicon {
    bm25: HashMap<Key, Arc<Bm25>>,
    ngram: HashMap<Key, Arc<Ngram>>,
    keywords: HashMap<Vec<String>, Arc<Keywords>>,
}

impl std::fmt::Debug for Lexicon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lexicon")
            .field("bm25", &self.bm25.len())
            .field("ngram", &self.ngram.len())
            .field("keywords", &self.keywords.len())
            .finish()
    }
}

/// Whether a compiled expression calls one of the functions.
pub fn uses(program: &Program) -> bool {
    let r = program.references();
    FUNCTIONS.iter().any(|f| r.has_function(f))
}

fn rule(keywords: Vec<String>, threshold: f32) -> Rule {
    Rule {
        name: String::new(),
        operator: Operator::Or,
        keywords,
        threshold,
        case_sensitive: false,
    }
}

fn literal_strings(e: &IdedExpr) -> Option<Vec<String>> {
    let Expr::List(l) = &e.expr else { return None };
    l.elements
        .iter()
        .map(|x| match &x.expr {
            Expr::Literal(LiteralValue::String(s)) => Some(s.inner().to_string()),
            _ => None,
        })
        .collect()
}

fn literal_number(e: &IdedExpr) -> Option<f64> {
    match &e.expr {
        Expr::Literal(LiteralValue::Double(d)) => Some(*d.inner()),
        Expr::Literal(LiteralValue::Int(i)) => Some(*i.inner() as f64),
        Expr::Literal(LiteralValue::UInt(u)) => Some(*u.inner() as f64),
        _ => None,
    }
}

fn children(e: &IdedExpr) -> Vec<&IdedExpr> {
    match &e.expr {
        Expr::Call(c) => c
            .target
            .iter()
            .map(|t| t.as_ref())
            .chain(c.args.iter())
            .collect(),
        Expr::Comprehension(c) => vec![
            &c.iter_range,
            &c.accu_init,
            &c.loop_cond,
            &c.loop_step,
            &c.result,
        ],
        Expr::List(l) => l.elements.iter().collect(),
        Expr::Map(m) => m
            .entries
            .iter()
            .flat_map(|en| match &en.expr {
                EntryExpr::MapEntry(me) => vec![&me.key, &me.value],
                EntryExpr::StructField(sf) => vec![&sf.value],
            })
            .collect(),
        Expr::Struct(s) => s
            .entries
            .iter()
            .flat_map(|en| match &en.expr {
                EntryExpr::MapEntry(me) => vec![&me.key, &me.value],
                EntryExpr::StructField(sf) => vec![&sf.value],
            })
            .collect(),
        Expr::Select(s) => vec![s.operand.as_ref()],
        _ => Vec::new(),
    }
}

impl Lexicon {
    /// The matchers an expression's literal calls need, or `None` when it
    /// calls no function of this module. Invalid literals (an empty keyword
    /// list) are left to fail at the call.
    pub fn compile(program: &Program) -> Option<Arc<Self>> {
        if !uses(program) {
            return None;
        }
        let mut lex = Self::default();
        let mut stack = vec![program.expression()];
        while let Some(e) = stack.pop() {
            if let Expr::Call(c) = &e.expr
                && c.target.is_none()
            {
                let kws = c.args.get(1).and_then(literal_strings);
                match (c.func_name.as_str(), kws) {
                    ("bm25", Some(k)) if c.args.len() == 3 => {
                        if let Some(t) = literal_number(&c.args[2]) {
                            lex.bm25_for(k, t as f32);
                        }
                    }
                    ("ngram", Some(k)) if matches!(c.args.len(), 3 | 4) => {
                        let arity = c.args.get(3).map(literal_number);
                        if let (Some(t), Some(a)) = (
                            literal_number(&c.args[2]),
                            arity.unwrap_or(Some(DEFAULT_ARITY as f64)),
                        ) {
                            lex.ngram_for(k, t as f32, a as usize);
                        }
                    }
                    ("keyword_count" | "keyword_density", Some(k)) => {
                        lex.keywords_for(k);
                    }
                    _ => {}
                }
            }
            stack.extend(children(e));
        }
        Some(Arc::new(lex))
    }

    fn bm25_for(&mut self, k: Vec<String>, t: f32) -> Option<Arc<Bm25>> {
        let key = (k.clone(), t.to_bits(), 0);
        if let Some(m) = self.bm25.get(&key) {
            return Some(m.clone());
        }
        let m = Arc::new(Bm25::new(rule(k, t)).ok()?);
        self.bm25.insert(key, m.clone());
        Some(m)
    }

    fn ngram_for(&mut self, k: Vec<String>, t: f32, arity: usize) -> Option<Arc<Ngram>> {
        let key = (k.clone(), t.to_bits(), arity);
        if let Some(m) = self.ngram.get(&key) {
            return Some(m.clone());
        }
        let m = Arc::new(Ngram::new(rule(k, t), arity).ok()?);
        self.ngram.insert(key, m.clone());
        Some(m)
    }

    fn keywords_for(&mut self, k: Vec<String>) -> Arc<Keywords> {
        self.keywords
            .entry(k.clone())
            .or_insert_with(|| Arc::new(Keywords::new(&k)))
            .clone()
    }

    /// Bind the functions in a CEL context.
    pub fn register(self: &Arc<Self>, ctx: &mut cel::Context) {
        let lex = self.clone();
        let _ = ctx.add_function("bm25", move |Arguments(a): Arguments| {
            const F: &str = "bm25";
            if a.len() != 3 {
                return Err(ExecutionError::function_error(
                    F,
                    "takes (text, keywords, threshold)",
                ));
            }
            let (text, k, t) = (
                string(F, &a[0])?,
                strings(F, &a[1])?,
                number(F, &a[2])? as f32,
            );
            let key = (k.clone(), t.to_bits(), 0);
            let m = match lex.bm25.get(&key) {
                Some(m) => m.clone(),
                None => Arc::new(
                    Bm25::new(rule(k, t)).map_err(|e| ExecutionError::function_error(F, e))?,
                ),
            };
            Ok(list(m.matches(&Text::new(text)).map(|m| m.keywords)))
        });
        let lex = self.clone();
        let _ = ctx.add_function("ngram", move |Arguments(a): Arguments| {
            const F: &str = "ngram";
            if !matches!(a.len(), 3 | 4) {
                return Err(ExecutionError::function_error(
                    F,
                    "takes (text, keywords, threshold[, arity])",
                ));
            }
            let (text, k, t) = (
                string(F, &a[0])?,
                strings(F, &a[1])?,
                number(F, &a[2])? as f32,
            );
            let arity = match a.get(3) {
                Some(v) => number(F, v)? as usize,
                None => DEFAULT_ARITY,
            };
            let key = (k.clone(), t.to_bits(), arity);
            let m = match lex.ngram.get(&key) {
                Some(m) => m.clone(),
                None => Arc::new(
                    Ngram::new(rule(k, t), arity)
                        .map_err(|e| ExecutionError::function_error(F, e))?,
                ),
            };
            Ok(list(m.matches(&Text::new(text)).map(|m| m.keywords)))
        });
        let lex = self.clone();
        let _ = ctx.add_function("keyword_count", move |Arguments(a): Arguments| {
            let (text, k) = text_and_keywords("keyword_count", &a)?;
            let kw = lex
                .keywords
                .get(&k)
                .cloned()
                .unwrap_or_else(|| Arc::new(Keywords::new(&k)));
            Ok(Value::Int(kw.count(&text) as i64))
        });
        let lex = self.clone();
        let _ = ctx.add_function("keyword_density", move |Arguments(a): Arguments| {
            let (text, k) = text_and_keywords("keyword_density", &a)?;
            let kw = lex
                .keywords
                .get(&k)
                .cloned()
                .unwrap_or_else(|| Arc::new(Keywords::new(&k)));
            Ok(Value::Float(kw.density(&text)))
        });
        let _ = ctx.add_function("stems", move |Arguments(a): Arguments| {
            if a.len() != 1 {
                return Err(ExecutionError::function_error("stems", "takes (text)"));
            }
            let text = string("stems", &a[0])?;
            Ok(list(Some(tokenize(&text))))
        });
    }
}

fn list(items: Option<Vec<String>>) -> Value {
    Value::List(Arc::new(
        items
            .unwrap_or_default()
            .into_iter()
            .map(|s| Value::String(Arc::new(s)))
            .collect(),
    ))
}

fn string(f: &str, v: &Value) -> Result<String, ExecutionError> {
    match v {
        Value::String(s) => Ok(s.to_string()),
        Value::Null => Ok(String::new()),
        _ => Err(ExecutionError::function_error(
            f,
            "the text must be a string",
        )),
    }
}

fn strings(f: &str, v: &Value) -> Result<Vec<String>, ExecutionError> {
    match v {
        Value::List(l) => l
            .iter()
            .map(|x| match x {
                Value::String(s) => Ok(s.to_string()),
                _ => Err(ExecutionError::function_error(
                    f,
                    "keywords must be strings",
                )),
            })
            .collect(),
        _ => Err(ExecutionError::function_error(
            f,
            "keywords must be a list of strings",
        )),
    }
}

fn number(f: &str, v: &Value) -> Result<f64, ExecutionError> {
    match v {
        Value::Float(x) => Ok(*x),
        Value::Int(x) => Ok(*x as f64),
        Value::UInt(x) => Ok(*x as f64),
        _ => Err(ExecutionError::function_error(
            f,
            "thresholds and arities are numbers",
        )),
    }
}

fn text_and_keywords(f: &str, a: &[Value]) -> Result<(String, Vec<String>), ExecutionError> {
    if a.len() != 2 {
        return Err(ExecutionError::function_error(f, "takes (text, keywords)"));
    }
    Ok((string(f, &a[0])?, strings(f, &a[1])?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(expr: &str, text: &str) -> Value {
        let p = Program::compile(expr).unwrap();
        let lex = Lexicon::compile(&p).expect("uses a helper");
        let mut ctx = cel::Context::default();
        ctx.add_variable("last_user_text", text).unwrap();
        lex.register(&mut ctx);
        p.execute(&ctx).unwrap()
    }

    #[test]
    fn helpers_in_rules() {
        let t = "Please debug this function, the algorithm crashes";
        assert_eq!(
            eval(
                r#"bm25(last_user_text, ["debug", "algorithm", "invoice"], 0.1).size() == 2"#,
                t
            ),
            Value::Bool(true)
        );
        assert_eq!(
            eval(r#"ngram(last_user_text, ["algoritm"], 0.4).size() > 0"#, t),
            Value::Bool(true)
        );
        assert_eq!(
            eval(r#"keyword_count(last_user_text, ["the", "function"])"#, t),
            Value::Int(2)
        );
        assert_eq!(
            eval(r#"keyword_density(last_user_text, ["debug"]) > 10.0"#, t),
            Value::Bool(true)
        );
        assert_eq!(
            eval(r#""crash" in stems(last_user_text)"#, t),
            Value::Bool(true)
        );
        // Keywords that are not literals compile on the call.
        assert_eq!(
            eval(
                r#"["debug"].exists(k, bm25(last_user_text, [k], 0.1).size() > 0)"#,
                t
            ),
            Value::Bool(true)
        );
    }

    #[test]
    fn literal_calls_compile_with_the_expression() {
        let p = Program::compile(
            r#"bm25(last_user_text, ["a"], 0.5) == [] || ngram(last_user_text, ["b"], 0.3, 2).size() > 0 && keyword_count(last_user_text, ["c"]) > 1"#,
        )
        .unwrap();
        let lex = Lexicon::compile(&p).unwrap();
        assert_eq!(
            (lex.bm25.len(), lex.ngram.len(), lex.keywords.len()),
            (1, 1, 1)
        );
        assert!(Lexicon::compile(&Program::compile("turns > 1").unwrap()).is_none());
    }
}
