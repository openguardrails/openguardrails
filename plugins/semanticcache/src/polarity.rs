//! Ported from vLLM Semantic Router `pkg/cache/polarity.go` and
//! `pkg/cache/polarity_candidate.go` (Apache-2.0) at 42578dd5b; re-implemented
//! in Rust, changes: token summaries are `Vec<String>` instead of stack buffers.
//!
//! The polarity guard compares token sets, catching common negation cues and
//! antonym swaps without affecting more distant paraphrases. It cannot detect
//! cue-less, word-order-only, or non-English polarity changes.

/// Bounds polarity checks to near-identical token sets. A cue insertion
/// differs by one token and an antonym swap by two.
const TOKEN_DIFF_LIMIT: usize = 2;

/// Tokens whose presence on exactly one side flips polarity. `n't`
/// contractions are normalized to `not` before tokenization, and `cannot` is
/// matched as a whole token.
const NEGATION_CUES: [&str; 5] = ["not", "no", "never", "without", "cannot"];

/// Bidirectional antonym pairs. A flip requires opposite tokens in the two
/// token differences, so an unpaired antonym does not trigger the guard.
const ANTONYMS: [(&str, &str); 12] = [
    ("enable", "disable"),
    ("enabled", "disabled"),
    ("on", "off"),
    ("open", "closed"),
    ("open", "close"),
    ("start", "stop"),
    ("add", "remove"),
    ("grant", "revoke"),
    ("increase", "decrease"),
    ("active", "inactive"),
    ("forward", "back"),
    ("forward", "backward"),
];

/// Stems a generic `n't` replacement would corrupt. `ain't` is ambiguous, so
/// only its unambiguous negation cue is kept.
const IRREGULAR_CONTRACTIONS: [(&str, &str); 4] = [
    ("can't", "can not"),
    ("won't", "will not"),
    ("shan't", "shall not"),
    ("ain't", "not"),
];

/// Whether the English lexical guard could judge a semantic hit it accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegationGuardOutcome {
    /// Both questions use the same words, or differ only by negation cues.
    Checked,
    /// Another word changed, so the hit rests on the similarity alone.
    NotApplicable,
}

impl NegationGuardOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Checked => "checked",
            Self::NotApplicable => "not_applicable",
        }
    }
}

fn is_cue(t: &str) -> bool {
    NEGATION_CUES.contains(&t)
}

fn antonyms(a: &str, b: &str) -> bool {
    ANTONYMS
        .iter()
        .any(|&(x, y)| (a == x && b == y) || (a == y && b == x))
}

/// The sorted, unique tokens of `s`. Cache entries could prepare this once;
/// a lookup prepares the incoming text once and reuses it for every candidate.
pub fn tokenize(s: &str) -> Vec<String> {
    let mut s = s.to_lowercase().replace('\u{2019}', "'");
    for (from, to) in IRREGULAR_CONTRACTIONS {
        s = s.replace(from, to);
    }
    let s = s.replace("n't", " not");
    let mut tokens: Vec<String> = s
        .split(|c: char| !c.is_alphabetic() && !c.is_numeric())
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect();
    tokens.sort();
    tokens.dedup();
    tokens
}

/// Whether near-identical texts differ in polarity.
pub fn mismatch(incoming: &str, cached: &str) -> bool {
    tokens_mismatch(&tokenize(incoming), &tokenize(cached))
}

/// The bounded symmetric difference of two sorted summaries: `None` once
/// more than [`TOKEN_DIFF_LIMIT`] tokens differ.
fn bounded_diff<'a>(
    incoming: &'a [String],
    cached: &'a [String],
) -> Option<(Vec<&'a str>, Vec<&'a str>)> {
    let (mut only_in, mut only_ca) = (Vec::new(), Vec::new());
    let (mut i, mut j) = (0, 0);
    while i < incoming.len() || j < cached.len() {
        if i < incoming.len() && j < cached.len() && incoming[i] == cached[j] {
            i += 1;
            j += 1;
            continue;
        }
        if only_in.len() + only_ca.len() == TOKEN_DIFF_LIMIT {
            return None;
        }
        if j == cached.len() || (i < incoming.len() && incoming[i] < cached[j]) {
            only_in.push(incoming[i].as_str());
            i += 1;
        } else {
            only_ca.push(cached[j].as_str());
            j += 1;
        }
    }
    Some((only_in, only_ca))
}

/// Whether near-identical token sets differ in polarity. Once more than two
/// distinct tokens differ the guard cannot reject the pair.
pub fn tokens_mismatch(incoming: &[String], cached: &[String]) -> bool {
    let Some((only_in, only_ca)) = bounded_diff(incoming, cached) else {
        return false;
    };
    if only_in.iter().any(|t| is_cue(t)) != only_ca.iter().any(|t| is_cue(t)) {
        return true;
    }
    only_in
        .iter()
        .any(|a| only_ca.iter().any(|b| antonyms(a, b)))
}

/// Classifies a pair the guard accepted. Only a change made entirely of
/// negation cues is one the English lexicon can judge; any other changed
/// word may carry a negation it cannot see, such as "unsafe" or "nicht".
pub fn outcome(incoming: &[String], cached: &[String]) -> NegationGuardOutcome {
    let (mut i, mut j, mut differences) = (0, 0, 0);
    while i < incoming.len() || j < cached.len() {
        let token = if i < incoming.len() && j < cached.len() && incoming[i] == cached[j] {
            i += 1;
            j += 1;
            continue;
        } else if j == cached.len() || (i < incoming.len() && incoming[i] < cached[j]) {
            i += 1;
            &incoming[i - 1]
        } else {
            j += 1;
            &cached[j - 1]
        };
        differences += 1;
        if !is_cue(token) || differences > TOKEN_DIFF_LIMIT {
            return NegationGuardOutcome::NotApplicable;
        }
    }
    NegationGuardOutcome::Checked
}

/// Whether a stored candidate may be served for the incoming tokens: a
/// candidate without its original query cannot establish the contract and is
/// a miss (upstream `semanticCandidateMatchesPolarity`).
pub fn candidate_matches(incoming: &[String], cached_query: &str) -> bool {
    !cached_query.trim().is_empty() && !tokens_mismatch(incoming, &tokenize(cached_query))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upstream `TestPolarityMismatch` (`pkg/cache/polarity_test.go` @ 42578dd5b).
    #[test]
    fn test_polarity_mismatch() {
        let rows: &[(&str, &str, &str, bool)] = &[
            // A negation cue on one side must reject.
            (
                "not-inserted",
                "Should I commit this change?",
                "Should I not commit this change?",
                true,
            ),
            (
                "not-inserted-reverse",
                "Should I not commit this change?",
                "Should I commit this change?",
                true,
            ),
            (
                "require-not-require",
                "Does this feature require a license?",
                "Does this feature not require a license?",
                true,
            ),
            (
                "contraction-nt",
                "Is the cache enabled?",
                "Isn't the cache enabled?",
                true,
            ),
            (
                "contraction-cant",
                "Can I commit this change?",
                "Can't I commit this change?",
                true,
            ),
            (
                "contraction-curly-cant",
                "Can I commit this change?",
                "Can\u{2019}t I commit this change?",
                true,
            ),
            (
                "contraction-wont",
                "Will it retry the request?",
                "Won't it retry the request?",
                true,
            ),
            (
                "contraction-doesnt",
                "Does it require a license?",
                "Doesn't it require a license?",
                true,
            ),
            (
                "contraction-aint",
                "Is the cache enabled?",
                "Ain't the cache enabled?",
                true,
            ),
            (
                "contraction-aint-are",
                "Are the workers ready?",
                "Ain't the workers ready?",
                true,
            ),
            (
                "without-cue",
                "Deploy with a sidecar",
                "Deploy without a sidecar",
                true,
            ),
            (
                "never-cue",
                "Should I retry the request?",
                "Should I never retry the request?",
                true,
            ),
            // Antonym swaps must reject.
            (
                "on-off",
                "How to turn on dark mode?",
                "How to turn off dark mode?",
                true,
            ),
            (
                "enable-disable",
                "How do I enable two-factor authentication?",
                "How do I disable two-factor authentication?",
                true,
            ),
            (
                "enabled-disabled",
                "Is caching enabled in production?",
                "Is caching disabled in production?",
                true,
            ),
            (
                "open-closed",
                "Is port 6379 open by default?",
                "Is port 6379 closed by default?",
                true,
            ),
            (
                "active-inactive",
                "Is the API rate limit currently active?",
                "Is the API rate limit currently inactive?",
                true,
            ),
            (
                "increase-decrease",
                "Can I increase my storage quota?",
                "Can I decrease my storage quota?",
                true,
            ),
            (
                "start-stop",
                "How do I start the service?",
                "How do I stop the service?",
                true,
            ),
            (
                "add-remove-direct",
                "How do I add a tag?",
                "How do I remove a tag?",
                true,
            ),
            (
                "grant-revoke-direct",
                "How do I grant admin access to the dashboard?",
                "How do I revoke admin access to the dashboard?",
                true,
            ),
            // Genuine paraphrases must remain eligible.
            (
                "paraphrase-password",
                "How do I reset my password?",
                "What's the way to reset my password?",
                false,
            ),
            (
                "paraphrase-2fa",
                "How to enable two-factor auth?",
                "How do I turn on 2FA?",
                false,
            ),
            (
                "paraphrase-logs",
                "Where are the logs stored?",
                "What location holds the log files?",
                false,
            ),
            // Unrelated or merely different queries must remain eligible.
            (
                "identical",
                "How do I enable 2FA?",
                "How do I enable 2FA?",
                false,
            ),
            (
                "different-topic",
                "How do I rotate my API key?",
                "How do I delete my account?",
                false,
            ),
            // An unpaired antonym token must not reject.
            (
                "unpaired-on",
                "How to turn on dark mode?",
                "How to turn on light mode?",
                false,
            ),
            // The surface gate excludes distant antonym pairs.
            (
                "antonym-but-far",
                "How do I enable the new dashboard widget?",
                "How do I disable the old sidebar menu?",
                false,
            ),
            // Preposition changes can push a pair beyond the token gate.
            (
                "add-remove-unguarded",
                "How do I add a member to the team?",
                "How do I remove a member from the team?",
                false,
            ),
            (
                "grant-revoke-unguarded",
                "How do I grant access to the bucket?",
                "How do I revoke access from the bucket?",
                false,
            ),
        ];
        for (name, incoming, cached, want) in rows {
            assert_eq!(
                mismatch(incoming, cached),
                *want,
                "{name}: {incoming:?} vs {cached:?}"
            );
        }
    }

    /// Upstream `TestNegationGuardOutcome` (`pkg/cache/polarity_test.go` @ 42578dd5b):
    /// every pair passes the guard; the outcome says which it could judge.
    #[test]
    fn test_negation_guard_outcome() {
        use NegationGuardOutcome::*;
        let rows: &[(&str, &str, &str, NegationGuardOutcome)] = &[
            (
                "same words",
                "How do I enable dark mode?",
                "how do I enable dark mode",
                Checked,
            ),
            (
                "word order",
                "Is the cache enabled in production?",
                "In production, is the cache enabled?",
                Checked,
            ),
            (
                "both negated",
                "Why is the job not running?",
                "Why is the job never running?",
                Checked,
            ),
            (
                "English rewording",
                "How do I reset my password?",
                "How can I reset my password?",
                NotApplicable,
            ),
            (
                "cue-less antonym",
                "Is it safe to restart the database?",
                "Is it unsafe to restart the database?",
                NotApplicable,
            ),
            (
                "German negation",
                "Ist es sicher, Ibuprofen mit Alkohol zu nehmen?",
                "Ist es nicht sicher, Ibuprofen mit Alkohol zu nehmen?",
                NotApplicable,
            ),
            (
                "French negation",
                "Est-il sûr de redémarrer la base ?",
                "N'est-il pas sûr de redémarrer la base ?",
                NotApplicable,
            ),
            (
                "Chinese negation",
                "这个药可以和酒一起吃吗？",
                "这个药不可以和酒一起吃吗？",
                NotApplicable,
            ),
            (
                "beyond the token gate",
                "How do I add a member to the team?",
                "How do I remove a member from the team?",
                NotApplicable,
            ),
        ];
        for (name, incoming, cached, want) in rows {
            assert!(!mismatch(incoming, cached), "{name}: the guard rejects it");
            assert_eq!(
                outcome(&tokenize(incoming), &tokenize(cached)),
                *want,
                "{name}"
            );
        }
    }

    /// The lexical side of upstream `TestPAWSDerivedPolarityCandidateLookup`
    /// (`pkg/cache/paws_polarity_test.go` @ 42578dd5b), on its fixture
    /// `testdata/paws-polarity/pairs.json`: PAWS (Zhang, Baldridge, He,
    /// NAACL 2019; Google LLC as data source), test split, texts unchanged;
    /// the `derived` rows are upstream maintainers' derivations, not PAWS
    /// pairs or labels. (sentence1 = cached, sentence2 = incoming.)
    #[test]
    fn test_paws_derived_polarity_candidate_lookup() {
        let rows: &[(&str, &str, &str, bool)] = &[
            (
                "paws-test-39-original-paraphrase",
                "He was born in New York City in East Broadway on October 23 , 1806 .",
                "He was born on 23 October 1806 in New York , East Broadway .",
                false,
            ),
            (
                "paws-test-74-original-paraphrase",
                "A new South stand was built in 2005 and 2006 to make the stadium into a complete bowl .",
                "In 2005 and 2006 , a new southern stand was built to make the stadium a complete bowl .",
                false,
            ),
            (
                "paws-test-1437-original-paraphrase",
                "The two above controls are active : they are either boolean or not .",
                "The above two controls are active : they are either boolean or not .",
                false,
            ),
            (
                "paws-test-39-derived-explicit_not",
                "He was born in New York City in East Broadway on October 23 , 1806 .",
                "He was not born in New York City in East Broadway on October 23 , 1806 .",
                true,
            ),
            (
                "paws-test-74-derived-explicit_not",
                "A new South stand was built in 2005 and 2006 to make the stadium into a complete bowl .",
                "A new South stand was not built in 2005 and 2006 to make the stadium into a complete bowl .",
                true,
            ),
            (
                "paws-test-1437-derived-antonym_active_inactive",
                "The two above controls are active : they are either boolean or not .",
                "The two above controls are inactive : they are either boolean or not .",
                true,
            ),
        ];
        for (name, cached, incoming, reject) in rows {
            assert_eq!(
                !candidate_matches(&tokenize(incoming), cached),
                *reject,
                "{name}"
            );
        }
    }

    /// Upstream `polarity_candidate.go`: a candidate without its query is a miss.
    #[test]
    fn candidate_without_query_is_a_miss() {
        assert!(!candidate_matches(&tokenize("How do I reset it?"), "  "));
        assert!(candidate_matches(
            &tokenize("How do I reset it?"),
            "how do i reset it"
        ));
    }
}
