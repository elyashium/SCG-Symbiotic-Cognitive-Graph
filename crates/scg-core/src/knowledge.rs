//! Provenance-bearing knowledge facts and deterministic action proposals.
//!
//! This layer is separate from fraud confidence. The action-word extractor emits only
//! candidates, and every fact must cite an exact stored chunk excerpt. The deterministic
//! solvers below propose only allowlisted actions and always require approval. A
//! pluggable executor seam is provided; the built-in simulator records a deterministic
//! receipt without calling an external system or mutating a fraud belief.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A source excerpt used to support a fact or action proposal.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FactEvidence {
    pub doc: String,
    pub chunk_id: String,
    pub quote: String,
}

/// A candidate triple linked to one or more exact source excerpts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeFact {
    pub id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub evidence: Vec<FactEvidence>,
}

/// Input for adding a fact. The server verifies the quote against a stored chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeFactInput {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub doc: String,
    pub chunk_id: String,
    pub quote: String,
}

/// An untrusted fact suggestion returned by a configured extractor. The server
/// checks the quote, subject, predicate, and any action claim against the stored
/// chunk before it exposes the candidate to a reviewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeFactCandidate {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub quote: String,
}

/// A deterministic action candidate found in a stored passage. It is only a
/// suggestion: the caller must choose a target and submit it as a cited fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionCandidate {
    pub action: String,
    pub quote: String,
}

/// Find a small, explicit allowlist of operational directives in already chunked
/// text. This intentionally does not claim general-purpose information extraction:
/// candidates preserve their complete source sentence and still need a human-chosen
/// subject before entering the knowledge ledger.
pub fn extract_action_candidates(text: &str) -> Vec<ActionCandidate> {
    let mut candidates = Vec::new();
    let mut seen = BTreeSet::new();
    for sentence in text.split(|character| matches!(character, '.' | '!' | '?' | '\n')) {
        let quote = sentence.trim();
        if quote.is_empty() {
            continue;
        }
        let words = action_words(quote);
        let mut actions = Vec::new();
        if contains_action(&words, &["notify", "inform", "contact"]) {
            actions.push("notify");
        }
        if contains_action(&words, &["isolate", "isolates", "isolated", "isolating"]) {
            actions.push("isolate");
        }
        if contains_action(
            &words,
            &["quarantine", "quarantines", "quarantined", "quarantining"],
        ) {
            actions.push("quarantine");
        }
        if contains_action(
            &words,
            &[
                "preserve",
                "preserves",
                "preserved",
                "preserving",
                "retain",
                "retains",
                "retained",
                "retaining",
            ],
        ) {
            actions.push("preserve_evidence");
        }
        if contains_action(&words, &["trace", "traces", "traced", "tracing"]) {
            actions.push("trace");
        }
        if contains_phrase(&words, &["follow", "up"]) {
            actions.push("follow_up");
        }
        if contains_action(&words, &["review", "reviews", "reviewed", "reviewing"]) {
            actions.push("review");
        }
        for action in actions {
            let key = (action.to_string(), quote.to_string());
            if seen.insert(key) {
                candidates.push(ActionCandidate {
                    action: action.to_string(),
                    quote: quote.to_string(),
                });
            }
        }
    }
    candidates
}

fn action_words(text: &str) -> Vec<String> {
    text.to_ascii_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

fn contains_action(words: &[String], forms: &[&str]) -> bool {
    words.iter().any(|word| forms.contains(&word.as_str()))
}

fn contains_phrase(words: &[String], phrase: &[&str]) -> bool {
    words
        .windows(phrase.len())
        .any(|window| window.iter().map(String::as_str).eq(phrase.iter().copied()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Proposed,
    Approved,
    Simulated,
}

/// Receipt returned by an action executor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub adapter: String,
    pub reference: String,
    pub result: String,
}

/// Narrow adapter seam. Real integrations must be implemented by the host; SCG's
/// built-in adapter only creates a local simulation receipt.
pub trait ActionExecutor: Send + Sync {
    fn execute(&self, proposal: &ActionProposal) -> Result<ActionReceipt, String>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SimulationActionExecutor;

impl ActionExecutor for SimulationActionExecutor {
    fn execute(&self, proposal: &ActionProposal) -> Result<ActionReceipt, String> {
        if !is_allowlisted_action(&proposal.action) {
            return Err(format!("action `{}` is not allowlisted", proposal.action));
        }
        Ok(ActionReceipt {
            adapter: "local-simulator/v1".into(),
            reference: format!("simulation://{}", proposal.id),
            result: format!(
                "Simulated `{}` for `{}`; no external system was called.",
                proposal.action, proposal.target
            ),
        })
    }
}

/// An auditable, dry-run action. Approval records intent; execution adapters are a
/// separate capability and are deliberately not invoked by this prototype.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionProposal {
    pub id: String,
    pub rule_id: String,
    pub action: String,
    pub target: String,
    pub evidence: Vec<FactEvidence>,
    pub rationale: String,
    pub status: ActionStatus,
    pub approval_required: bool,
    pub execution: Option<ActionReceipt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeError {
    EmptyField(&'static str),
    InvalidPredicate,
    ActionNotFound(String),
    ActionNotApproved(String),
    ExecutionFailed { id: String, reason: String },
}

impl std::fmt::Display for KnowledgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KnowledgeError::EmptyField(name) => write!(f, "{name} must not be empty"),
            KnowledgeError::InvalidPredicate => f.write_str(
                "predicate must contain only ASCII letters, digits, `_`, `-`, `.`, or `:`",
            ),
            KnowledgeError::ActionNotFound(id) => write!(f, "no action proposal named `{id}`"),
            KnowledgeError::ActionNotApproved(id) => {
                write!(f, "action `{id}` must be approved before simulation")
            }
            KnowledgeError::ExecutionFailed { id, reason } => {
                write!(f, "action `{id}` simulation failed: {reason}")
            }
        }
    }
}

impl std::error::Error for KnowledgeError {}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct FactKey {
    subject: String,
    predicate: String,
    object: String,
}

/// A generation-scoped ledger for facts and deterministic dry-run actions.
#[derive(Debug, Default)]
pub struct KnowledgeLedger {
    facts: BTreeMap<FactKey, KnowledgeFact>,
    proposals: BTreeMap<String, ActionProposal>,
    proposal_keys: BTreeMap<String, String>,
    next_fact: u64,
    next_proposal: u64,
}

impl KnowledgeLedger {
    pub fn add_fact(&mut self, input: KnowledgeFactInput) -> Result<KnowledgeFact, KnowledgeError> {
        let subject = clean_required(input.subject, "subject")?;
        let predicate = clean_required(input.predicate, "predicate")?.to_ascii_lowercase();
        if !predicate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
        {
            return Err(KnowledgeError::InvalidPredicate);
        }
        let object = clean_required(input.object, "object")?;
        let doc = clean_required(input.doc, "document")?;
        let chunk_id = clean_required(input.chunk_id, "chunk id")?;
        let quote = clean_required(input.quote, "evidence quote")?;
        let key = FactKey {
            subject: subject.clone(),
            predicate: predicate.clone(),
            object: object.clone(),
        };
        let evidence = FactEvidence {
            doc,
            chunk_id,
            quote,
        };

        if let Some(fact) = self.facts.get_mut(&key) {
            if !fact.evidence.contains(&evidence) {
                fact.evidence.push(evidence);
                fact.evidence.sort();
            }
            return Ok(fact.clone());
        }

        self.next_fact += 1;
        let fact = KnowledgeFact {
            id: format!("fact-{:06}", self.next_fact),
            subject,
            predicate,
            object,
            evidence: vec![evidence],
        };
        self.facts.insert(key, fact.clone());
        Ok(fact)
    }

    pub fn facts(&self) -> Vec<KnowledgeFact> {
        self.facts.values().cloned().collect()
    }

    /// Run the built-in deterministic rules and return all proposals. Repeated runs
    /// are idempotent and preserve any prior human approval.
    pub fn solve(&mut self) -> Vec<ActionProposal> {
        let facts = self.facts();
        for fact in &facts {
            if fact.predicate != "action_required" {
                continue;
            }
            let action = fact.object.trim().to_ascii_lowercase();
            let (action, rule_id, rationale) = if is_allowlisted_action(&action) {
                (
                    action,
                    "action-required/v1",
                    format!("Fact {} requires the allowlisted action.", fact.id),
                )
            } else {
                (
                    "review".to_string(),
                    "unknown-action-review/v1",
                    format!(
                        "Fact {} names an unsupported action; review `{}` before acting.",
                        fact.id, fact.object
                    ),
                )
            };
            self.upsert_proposal(
                format!("{rule_id}:{}:{action}", fact.id),
                rule_id,
                action,
                fact.subject.clone(),
                fact.evidence.clone(),
                rationale,
            );
        }

        let mut by_subject_predicate: BTreeMap<(String, String), Vec<&KnowledgeFact>> =
            BTreeMap::new();
        for fact in &facts {
            by_subject_predicate
                .entry((fact.subject.clone(), fact.predicate.clone()))
                .or_default()
                .push(fact);
        }
        for ((subject, predicate), conflicting) in by_subject_predicate {
            let values: BTreeSet<&str> = conflicting
                .iter()
                .map(|fact| fact.object.as_str())
                .collect();
            if values.len() < 2 {
                continue;
            }
            let evidence = conflicting
                .iter()
                .flat_map(|fact| fact.evidence.iter().cloned())
                .collect();
            self.upsert_proposal(
                format!("conflict:{subject}:{predicate}"),
                "conflict-review/v1",
                "review".to_string(),
                subject.clone(),
                evidence,
                format!("Conflicting values for `{predicate}` require human resolution."),
            );
        }

        self.proposals.values().cloned().collect()
    }

    pub fn proposals(&self) -> Vec<ActionProposal> {
        self.proposals.values().cloned().collect()
    }

    pub fn approve(&mut self, id: &str) -> Result<ActionProposal, KnowledgeError> {
        let proposal = self
            .proposals
            .get_mut(id)
            .ok_or_else(|| KnowledgeError::ActionNotFound(id.to_string()))?;
        if proposal.status == ActionStatus::Proposed {
            proposal.status = ActionStatus::Approved;
        }
        Ok(proposal.clone())
    }

    /// Run an approved proposal through the configured executor. Simulation is
    /// idempotent: repeating it returns the original receipt without calling the
    /// adapter again.
    pub fn simulate(
        &mut self,
        id: &str,
        executor: &dyn ActionExecutor,
    ) -> Result<ActionProposal, KnowledgeError> {
        let existing = self
            .proposals
            .get(id)
            .cloned()
            .ok_or_else(|| KnowledgeError::ActionNotFound(id.to_string()))?;
        if existing.status == ActionStatus::Simulated {
            return Ok(existing);
        }
        if existing.status != ActionStatus::Approved {
            return Err(KnowledgeError::ActionNotApproved(id.to_string()));
        }
        let receipt =
            executor
                .execute(&existing)
                .map_err(|reason| KnowledgeError::ExecutionFailed {
                    id: id.to_string(),
                    reason,
                })?;
        let proposal = self
            .proposals
            .get_mut(id)
            .ok_or_else(|| KnowledgeError::ActionNotFound(id.to_string()))?;
        proposal.status = ActionStatus::Simulated;
        proposal.execution = Some(receipt);
        Ok(proposal.clone())
    }

    fn upsert_proposal(
        &mut self,
        key: String,
        rule_id: &str,
        action: String,
        target: String,
        mut evidence: Vec<FactEvidence>,
        rationale: String,
    ) {
        evidence.sort();
        evidence.dedup();
        let id = if let Some(id) = self.proposal_keys.get(&key) {
            id.clone()
        } else {
            self.next_proposal += 1;
            let id = format!("action-{:06}", self.next_proposal);
            self.proposal_keys.insert(key, id.clone());
            id
        };
        let status = self
            .proposals
            .get(&id)
            .map(|proposal| proposal.status)
            .unwrap_or(ActionStatus::Proposed);
        let execution = self
            .proposals
            .get(&id)
            .and_then(|proposal| proposal.execution.clone());
        self.proposals.insert(
            id.clone(),
            ActionProposal {
                id,
                rule_id: rule_id.to_string(),
                action,
                target,
                evidence,
                rationale,
                status,
                approval_required: true,
                execution,
            },
        );
    }
}

fn clean_required(value: String, field: &'static str) -> Result<String, KnowledgeError> {
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(KnowledgeError::EmptyField(field));
    }
    Ok(value)
}

fn is_allowlisted_action(action: &str) -> bool {
    matches!(
        action,
        "notify"
            | "isolate"
            | "quarantine"
            | "preserve_evidence"
            | "trace"
            | "follow_up"
            | "review"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(subject: &str, predicate: &str, object: &str, chunk: &str) -> KnowledgeFactInput {
        KnowledgeFactInput {
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.into(),
            doc: "recall-protocol.md".into(),
            chunk_id: chunk.into(),
            quote: format!("source evidence from {chunk}"),
        }
    }

    #[test]
    fn action_required_facts_produce_stable_approval_gated_proposals() {
        let mut ledger = KnowledgeLedger::default();
        let stored = ledger
            .add_fact(fact("lot-17", "action_required", "quarantine", "doc#0"))
            .unwrap();
        assert_eq!(stored.predicate, "action_required");

        let first = ledger.solve();
        let second = ledger.solve();
        assert_eq!(first, second);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].action, "quarantine");
        assert_eq!(first[0].target, "lot-17");
        assert_eq!(first[0].rule_id, "action-required/v1");
        assert!(first[0].approval_required);
        assert_eq!(first[0].status, ActionStatus::Proposed);
    }

    #[test]
    fn conflicting_values_generate_a_review_action_with_both_sources() {
        let mut ledger = KnowledgeLedger::default();
        ledger
            .add_fact(fact("shipment-1", "received_at", "warehouse-a", "doc#0"))
            .unwrap();
        ledger
            .add_fact(fact("shipment-1", "received_at", "warehouse-b", "doc#1"))
            .unwrap();

        let actions = ledger.solve();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].action, "review");
        assert_eq!(actions[0].target, "shipment-1");
        assert_eq!(actions[0].evidence.len(), 2);
        assert!(actions[0].rationale.contains("Conflicting values"));
    }

    #[test]
    fn unsupported_actions_are_downgraded_to_review() {
        let mut ledger = KnowledgeLedger::default();
        ledger
            .add_fact(fact(
                "host-7",
                "action_required",
                "run_shell_command",
                "doc#0",
            ))
            .unwrap();
        let actions = ledger.solve();
        assert_eq!(actions[0].action, "review");
        assert!(actions[0].rationale.contains("unsupported action"));
    }

    #[test]
    fn approval_is_idempotent_and_survives_a_solver_rerun() {
        let mut ledger = KnowledgeLedger::default();
        ledger
            .add_fact(fact("host-7", "action_required", "isolate", "doc#0"))
            .unwrap();
        let proposal = ledger.solve().remove(0);
        let approved = ledger.approve(&proposal.id).unwrap();
        assert_eq!(approved.status, ActionStatus::Approved);
        assert_eq!(ledger.solve()[0].status, ActionStatus::Approved);
    }

    #[test]
    fn simulation_requires_approval_and_keeps_one_deterministic_receipt() {
        let mut ledger = KnowledgeLedger::default();
        ledger
            .add_fact(fact("lot-17", "action_required", "quarantine", "doc#0"))
            .unwrap();
        let proposal = ledger.solve().remove(0);
        let executor = SimulationActionExecutor;
        assert_eq!(
            ledger.simulate(&proposal.id, &executor),
            Err(KnowledgeError::ActionNotApproved(proposal.id.clone()))
        );

        ledger.approve(&proposal.id).unwrap();
        let simulated = ledger.simulate(&proposal.id, &executor).unwrap();
        assert_eq!(simulated.status, ActionStatus::Simulated);
        assert_eq!(
            simulated.execution.as_ref().unwrap().adapter,
            "local-simulator/v1"
        );
        assert!(simulated
            .execution
            .as_ref()
            .unwrap()
            .result
            .contains("no external system was called"));
        assert_eq!(ledger.simulate(&proposal.id, &executor).unwrap(), simulated);
        assert_eq!(ledger.solve()[0], simulated);
        assert_eq!(
            ledger.approve(&proposal.id).unwrap().status,
            ActionStatus::Simulated
        );
    }

    #[test]
    fn facts_are_validated_and_duplicate_source_evidence_is_idempotent() {
        let mut ledger = KnowledgeLedger::default();
        let first = ledger
            .add_fact(fact("lot-17", "ACTION_REQUIRED", "quarantine", "doc#0"))
            .unwrap();
        let duplicate = ledger
            .add_fact(fact("lot-17", "action_required", "quarantine", "doc#0"))
            .unwrap();
        assert_eq!(first.id, duplicate.id);
        assert_eq!(duplicate.evidence.len(), 1);
        assert_eq!(ledger.facts().len(), 1);

        let mut invalid = fact("lot-17", "not valid", "quarantine", "doc#1");
        assert_eq!(
            ledger.add_fact(invalid.clone()),
            Err(KnowledgeError::InvalidPredicate)
        );
        invalid.predicate = "action_required".into();
        invalid.subject = " ".into();
        assert_eq!(
            ledger.add_fact(invalid),
            Err(KnowledgeError::EmptyField("subject"))
        );
    }

    #[test]
    fn directive_extraction_returns_exact_sentences_and_only_known_actions() {
        let text = "For a recall, quarantine each affected lot, then trace shipments. The team should notify distributors. SCG stores and retrieves text.";
        let found = extract_action_candidates(text);
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].action, "quarantine");
        assert_eq!(
            found[0].quote,
            "For a recall, quarantine each affected lot, then trace shipments"
        );
        assert_eq!(found[1].action, "trace");
        assert_eq!(found[1].quote, found[0].quote);
        assert_eq!(found[2].action, "notify");
        assert_eq!(found[2].quote, "The team should notify distributors");
        assert!(
            extract_action_candidates("This prose mentions a complicated procedure.").is_empty()
        );
    }
}
