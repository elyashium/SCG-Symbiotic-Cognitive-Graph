//! Turning whatever the model actually emitted into an [`InferenceOutcome`].
//!
//! This module is where the no-panic rule is either kept or broken, so it is worth
//! being explicit about the stance it takes.
//!
//! **Wrappers are tolerated; schema drift is not.** Models preface JSON with
//! commentary, wrap it in ``` fences, and emit it after a paragraph of reasoning.
//! None of that changes the answer, so the parser scans for a balanced JSON object
//! anywhere in the completion rather than requiring the whole response to be JSON.
//! But a response using `score` where the prompt asked for `fraud_score` is not a
//! wrapper problem — it is a model that did not follow the schema, and repairing
//! that by guessing at aliases has no bottom (`score`, `risk`, `probability`,
//! `rating`, …) and quietly converts "the model ignored instructions" into a
//! number the graph will act on. It escalates instead, and the reason names the
//! keys that *were* present so the failure is diagnosable from the audit log
//! rather than from a debugger.
//!
//! **Out-of-range is escalated, not rescaled.** A `fraud_score` of `7.5` might be a
//! 0–10 scale, a percentage, or a typo. Dividing by ten would be inventing the
//! answer, and it would invent it in the direction of a confident accusation.
//!
//! **`needs_review` is a valid model answer, not only a failure state.** The prompt
//! offers it explicitly. A model with no opinion that is forced to emit a number
//! emits confident noise, which costs precision in the one place precision is the
//! whole point.
//!
//! No function in this module can panic on any input: `parse_outcome` is total, and
//! the one arm that is unreachable is still written as a value rather than an
//! `unwrap`, so staying unreachable is not load-bearing. A few places use `match`
//! where a combinator would have read more smoothly, for the same reason. See the
//! crate docs for the grep that checks this and what it should print.

use crate::clip_chars as truncate_chars;
use scg_core::InferenceOutcome;
use serde_json::Value;

/// The exact field names the prompt asks for. Not aliased — see the module doc.
const KEY_SCORE: &str = "fraud_score";
const KEY_RATIONALE: &str = "rationale";
const KEY_SIGNALS: &str = "signals";
const KEY_REVIEW: &str = "needs_review";

/// Rationale length cap, in characters.
///
/// Not cosmetic. Audit entries are held in memory, `AUDIT_RETENTION` of them per
/// node, and a model that loops can emit thousands of tokens of repeated text. An
/// uncapped rationale turns one degenerate generation into unbounded resident
/// memory across the whole graph.
pub const MAX_RATIONALE: usize = 400;
pub const MAX_SIGNALS: usize = 8;
pub const MAX_SIGNAL_LEN: usize = 120;

/// How many `{`-rooted candidates to consider before giving up.
///
/// A model that emits its schema example and then its real answer produces two
/// objects; one that emits a hundred is malfunctioning and should not get a
/// hundred parse attempts on the critical path.
const MAX_CANDIDATES: usize = 8;
/// Ceiling on brace positions examined, including failed scans. Bounds the
/// quadratic worst case on input like `{{{{{{…`.
const MAX_SCANS: usize = 64;

/// Parse a raw completion.
///
/// Total: every input returns an `InferenceOutcome`. There is no error path,
/// because at this layer a failure to understand the model *is* a domain outcome —
/// `NeedsHumanReview` with a reason an operator can act on.
pub fn parse_outcome(raw: &str) -> InferenceOutcome {
    let text = raw.trim();
    if text.is_empty() {
        return InferenceOutcome::review("backend returned an empty completion");
    }

    let candidates = json_candidates(text);
    if candidates.is_empty() {
        return InferenceOutcome::review(format!(
            "no JSON object found in {} chars of output; it began: {}",
            text.chars().count(),
            truncate_chars(text, 100)
        ));
    }

    // The first candidate is the most likely intended answer, so its failure is the
    // one reported if none of them work. Later candidates are still tried, because a
    // fenced example followed by the real object is a common shape.
    let mut first_reason: Option<String> = None;
    for candidate in &candidates {
        match parse_one(candidate) {
            Ok(outcome) => return outcome,
            Err(reason) => {
                if first_reason.is_none() {
                    first_reason = Some(reason);
                }
            }
        }
    }

    match first_reason {
        Some(reason) => InferenceOutcome::review(reason),
        // Unreachable given `candidates` is non-empty, but expressed as a value
        // rather than as an `unwrap` so that staying unreachable is not load-bearing.
        None => InferenceOutcome::review("backend output could not be parsed"),
    }
}

fn parse_one(candidate: &str) -> Result<InferenceOutcome, String> {
    let value: Value =
        serde_json::from_str(candidate).map_err(|e| format!("malformed JSON: {e}"))?;
    let obj = match value.as_object() {
        Some(o) => o,
        None => return Err("top-level JSON value is not an object".to_string()),
    };

    // Checked before `fraud_score`, because a model that declines to score should
    // not also have to produce one.
    if obj.get(KEY_REVIEW).and_then(Value::as_bool) == Some(true) {
        let why = match obj.get(KEY_RATIONALE).and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => truncate_chars(s.trim(), MAX_RATIONALE),
            _ => "no reason given".to_string(),
        };
        return Ok(InferenceOutcome::review(format!(
            "backend declined to score: {why}"
        )));
    }

    let mut signals: Vec<String> = Vec::new();

    let field = match obj.get(KEY_SCORE) {
        Some(v) => v,
        None => {
            let keys: Vec<&str> = obj.keys().map(String::as_str).take(8).collect();
            return Err(format!(
                "no `{KEY_SCORE}` field; the object had keys [{}]",
                keys.join(", ")
            ));
        }
    };

    let score: f64 = match field {
        Value::Number(n) => match n.as_f64() {
            Some(f) => f,
            None => {
                return Err(format!(
                    "`{KEY_SCORE}` is a number this parser cannot read: {n}"
                ))
            }
        },
        // A quoted number is a formatting variance rather than a different answer,
        // so it is accepted — and recorded, because a backend that quotes its
        // numbers is a backend whose prompt needs work.
        Value::String(s) => match s.trim().parse::<f64>() {
            Ok(f) => {
                signals.push("score_was_quoted".to_string());
                f
            }
            Err(_) => {
                return Err(format!(
                    "`{KEY_SCORE}` is a string that is not a number: {:?}",
                    truncate_chars(s, 40)
                ))
            }
        },
        other => {
            return Err(format!(
                "`{KEY_SCORE}` is {}, expected a number",
                json_type(other)
            ))
        }
    };

    if !score.is_finite() {
        return Err(format!("`{KEY_SCORE}` is not finite ({score})"));
    }
    if !(0.0..=1.0).contains(&score) {
        return Err(format!(
            "`{KEY_SCORE}` is {score}, outside 0.0..=1.0 — not rescaled, because \
             whether that means a 0-10 scale, a percentage, or a mistake is a guess"
        ));
    }

    let rationale = match obj.get(KEY_RATIONALE).and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => truncate_chars(s.trim(), MAX_RATIONALE),
        _ => {
            signals.push("rationale_missing".to_string());
            "backend returned a score with no rationale".to_string()
        }
    };

    if let Some(items) = obj.get(KEY_SIGNALS).and_then(Value::as_array) {
        for item in items.iter().take(MAX_SIGNALS) {
            let s = match item {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                // Nested objects and arrays are dropped rather than stringified;
                // a signal is a short tag, and anything structured here means the
                // model misread the field.
                _ => continue,
            };
            if !s.is_empty() {
                signals.push(truncate_chars(&s, MAX_SIGNAL_LEN));
            }
        }
    }

    Ok(InferenceOutcome::Scored {
        // In range and finite, so the narrowing cannot saturate.
        fraud_score: score as f32,
        rationale,
        signals,
    })
}

/// Every balanced `{…}` span in `text`, outermost-first, string- and escape-aware.
///
/// Brace matching has to respect string literals or a rationale containing `}`
/// truncates the object mid-way and the whole answer is discarded as malformed —
/// a failure mode that shows up only on the outputs most worth keeping.
fn json_candidates(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0usize;
    let mut scans = 0usize;

    while i < bytes.len() && out.len() < MAX_CANDIDATES && scans < MAX_SCANS {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        scans += 1;

        let start = i;
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        let mut end: Option<usize> = None;

        for (offset, &c) in bytes[start..].iter().enumerate() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == b'"' {
                    in_string = false;
                }
                continue;
            }
            match c {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(start + offset + 1);
                        break;
                    }
                }
                _ => {}
            }
        }

        match end {
            Some(e) => {
                // Byte indices are safe to slice on here: `{` and `}` are ASCII, and
                // no byte of a multi-byte UTF-8 sequence is ever below 0x80, so a
                // scan for those bytes can only land on a char boundary.
                out.push(&text[start..e]);
                i = e;
            }
            // This `{` never closes. Advance by one rather than giving up: an
            // unterminated outer object can still contain a complete inner one, and
            // that inner object is sometimes the answer.
            None => i = start + 1,
        }
    }

    out
}

fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review_reason(outcome: &InferenceOutcome) -> String {
        match outcome {
            InferenceOutcome::NeedsHumanReview { reason } => reason.clone(),
            InferenceOutcome::Scored { fraud_score, .. } => {
                panic!("expected review, got a score of {fraud_score}")
            }
        }
    }

    #[test]
    fn a_clean_response_parses() {
        let out = parse_outcome(
            r#"{"fraud_score": 0.82, "rationale": "four accounts, one card, chargeback one hop out", "signals": ["shared_card", "hard_evidence_1_hop"]}"#,
        );
        assert_eq!(out.score(), Some(0.82));
        match out {
            InferenceOutcome::Scored { signals, .. } => assert_eq!(signals.len(), 2),
            other => panic!("expected a score: {other:?}"),
        }
    }

    #[test]
    fn commentary_and_fences_around_the_json_are_tolerated() {
        // The single most common real deviation, and not a schema problem — the
        // answer is intact, it just has packaging around it.
        let out = parse_outcome(
            "Looking at this neighbourhood, I'd say:\n```json\n{\"fraud_score\": 0.7, \"rationale\": \"three users share a device\"}\n```\nHope that helps!",
        );
        assert_eq!(out.score(), Some(0.7));
    }

    #[test]
    fn a_brace_inside_the_rationale_does_not_truncate_the_object() {
        let out = parse_outcome(r#"{"fraud_score": 0.3, "rationale": "set {a,b} overlaps"}"#);
        assert_eq!(out.score(), Some(0.3));
    }

    #[test]
    fn prose_with_no_json_escalates() {
        let out = parse_outcome("I'm not able to assess this without more context.");
        assert!(review_reason(&out).contains("no JSON object"));
    }

    #[test]
    fn an_empty_completion_escalates() {
        assert!(review_reason(&parse_outcome("   \n ")).contains("empty"));
    }

    #[test]
    fn a_truncated_object_escalates() {
        // Hitting the token limit mid-generation. Nothing recoverable here, and
        // guessing the missing value would be the worst possible response.
        assert!(!review_reason(&parse_outcome(r#"{"fraud_score": "#)).is_empty());
    }

    #[test]
    fn a_wrong_key_escalates_and_names_the_keys_it_saw() {
        // Not silently aliased to `fraud_score`. The reason has to be enough to fix
        // the prompt from the audit log alone.
        let reason = review_reason(&parse_outcome(r#"{"score": 0.9, "why": "hunch"}"#));
        assert!(reason.contains("fraud_score"), "{reason}");
        assert!(reason.contains("score"), "{reason}");
        assert!(reason.contains("why"), "{reason}");
    }

    #[test]
    fn an_out_of_range_score_escalates_rather_than_being_rescaled() {
        // 7.5 could be a 0-10 scale or a typo. Both readings are guesses, and one of
        // them convicts.
        let reason = review_reason(&parse_outcome(r#"{"fraud_score": 7.5}"#));
        assert!(reason.contains("0.0..=1.0"), "{reason}");
        assert!(review_reason(&parse_outcome(r#"{"fraud_score": -0.2}"#)).contains("outside"));
    }

    #[test]
    fn a_non_numeric_score_escalates() {
        assert!(
            review_reason(&parse_outcome(r#"{"fraud_score": "very high"}"#))
                .contains("not a number")
        );
        assert!(review_reason(&parse_outcome(r#"{"fraud_score": null}"#)).contains("null"));
        assert!(review_reason(&parse_outcome(r#"{"fraud_score": [0.9]}"#)).contains("array"));
    }

    #[test]
    fn a_quoted_number_is_accepted_and_recorded() {
        let out = parse_outcome(r#"{"fraud_score": "0.61", "rationale": "shared card"}"#);
        assert_eq!(out.score(), Some(0.61));
        match out {
            InferenceOutcome::Scored { signals, .. } => {
                assert!(
                    signals.iter().any(|s| s == "score_was_quoted"),
                    "{signals:?}"
                )
            }
            other => panic!("expected a score: {other:?}"),
        }
    }

    #[test]
    fn a_declined_score_is_a_valid_answer_not_a_parse_failure() {
        let out = parse_outcome(
            r#"{"needs_review": true, "rationale": "one edge and no evidence; nothing to judge"}"#,
        );
        let reason = review_reason(&out);
        assert!(reason.contains("declined"), "{reason}");
        assert!(reason.contains("nothing to judge"), "{reason}");
    }

    #[test]
    fn a_missing_rationale_is_recorded_rather_than_fabricated() {
        let out = parse_outcome(r#"{"fraud_score": 0.5}"#);
        assert_eq!(out.score(), Some(0.5));
        match out {
            InferenceOutcome::Scored {
                signals, rationale, ..
            } => {
                assert!(signals.iter().any(|s| s == "rationale_missing"));
                assert!(rationale.contains("no rationale"), "{rationale}");
            }
            other => panic!("expected a score: {other:?}"),
        }
    }

    #[test]
    fn a_runaway_rationale_is_capped_on_a_char_boundary() {
        // Multi-byte on purpose: the byte-slicing version of `truncate_chars` panics
        // here, and an em-dash in a model rationale is not an unusual event.
        let long = "—ring—".repeat(400);
        let raw = format!(r#"{{"fraud_score": 0.4, "rationale": "{long}"}}"#);
        let out = parse_outcome(&raw);
        match out {
            InferenceOutcome::Scored { rationale, .. } => {
                assert!(rationale.chars().count() <= MAX_RATIONALE + 1);
            }
            other => panic!("expected a score: {other:?}"),
        }
    }

    #[test]
    fn a_flood_of_signals_cannot_grow_the_audit_entry_without_bound() {
        let items: Vec<String> = (0..500).map(|i| format!("\"sig{i}\"")).collect();
        let raw = format!(
            r#"{{"fraud_score": 0.4, "rationale": "x", "signals": [{}]}}"#,
            items.join(",")
        );
        match parse_outcome(&raw) {
            InferenceOutcome::Scored { signals, .. } => {
                assert!(signals.len() <= MAX_SIGNALS + 2, "{}", signals.len())
            }
            other => panic!("expected a score: {other:?}"),
        }
    }

    #[test]
    fn a_complete_object_inside_an_unterminated_one_is_still_found() {
        // Generation that opened an object, wandered, and then produced a real answer
        // before running out of tokens.
        let out = parse_outcome(r#"{"analysis": {"fraud_score": 0.55, "rationale": "shared ip"}"#);
        assert_eq!(out.score(), Some(0.55));
    }

    #[test]
    fn the_malformed_fixture_never_produces_a_score() {
        // The whole point of the fixture: every one of its responses has to land on
        // review. If any of them ever parses, the degradation demo is asserting
        // something it does not test.
        use crate::prompt::Prompt;
        use crate::runtime::{MalformedRuntime, ModelRuntime};
        let prompt = Prompt {
            system: String::new(),
            user: String::new(),
        };
        let mut rt = MalformedRuntime::new();
        for _ in 0..12 {
            let text = match rt.complete(&prompt, 128) {
                Ok(t) => t,
                // An `Err` is already a non-score; the pool maps it to review.
                Err(_) => continue,
            };
            let out = parse_outcome(&text);
            assert!(
                out.score().is_none(),
                "fixture response parsed as a score: {text:?}"
            );
        }
    }
}
