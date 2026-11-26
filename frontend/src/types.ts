// Mirrors of the server's response types.
//
// Hand-written rather than generated. A codegen step would be the right call for a
// long-lived API; for fourteen endpoints it would add a build stage whose failure mode is
// "the types are stale and nobody noticed", which is the same failure mode as writing
// them by hand except harder to see. The Rust definitions are in
// `crates/scg-server/src/api.rs` and are the authority — if these two disagree, this
// file is wrong.

export type EntityType = "User" | "Device" | "Ip" | "Card" | "Transaction" | "Memory";

export type EdgeType =
  | "UsedDevice"
  | "UsedIp"
  | "UsedCard"
  | "Initiated"
  | "Involved"
  | "Implicit"
  | "Related";

export type HardSignalKind = "Chargeback" | "ManualReport";

/** Scenario ids serialize snake_case; see `Scenario` in `scenarios.rs`. */
export type ScenarioId =
  | "sharded_ring"
  | "shared_tablet"
  | "cafe_wifi"
  | "dark_ring"
  | "twin_rings"
  | "malformed_input";

/**
 * What the scenario said about a node before the graph ran.
 *
 * The graph is never told this. It exists so a screen can show a false alarm as a
 * false alarm instead of leaving the audience to take the colour on trust.
 */
export type Expectation = "fraudulent" | "legitimate";

export interface FanIn {
  users: number;
  devices: number;
  ips: number;
  cards: number;
  transactions: number;
}

export interface RegistryStats {
  live_nodes: number;
  spawned: number;
  pruned: number;
  messages_sent: number;
  /** Messages addressed to an id with no mailbox. A non-zero value is a misspelled id. */
  undeliverable: number;
  diagnoses: number;
  needs_review: number;
  implicit_edges: number;
  in_flight: number;
}

export interface Planted {
  nodes: number;
  edges: number;
  signals: number;
  expected_flagged: string[];
  expected_clean: string[];
}

export interface Agreement {
  expected_fraudulent: number;
  caught: number;
  expected_legitimate: number;
  false_alarms: number;
  needs_review: number;
  note: string;
}

export interface Truncation {
  total_nodes: number;
  shown: number;
  kept_by: string;
}

export interface NodeView {
  id: string;
  entity_type: EntityType;
  confidence: number;
  peak_confidence: number;
  above_line: boolean;
  needs_review: boolean;
  review_reason: string | null;
  degree: number;
  fan_in: FanIn;
  hard_signals: string[];
  diagnoses: number;
  hit_diagnosis_cap: boolean;
  local_pressure: number;
  idle_secs: number;
  audit_len: number;
  expected: Expectation | null;
}

export interface EdgeView {
  from: string;
  to: string;
  kind: EdgeType;
  weight: number;
  implicit: boolean;
  similarity: number | null;
  mutual: boolean;
}

export interface GraphView {
  generation: number;
  scorer: string;
  scenario: ScenarioId | null;
  planted: Planted;
  agreement: Agreement | null;
  display_flag_line: number;
  uncorroborated_ceiling: number;
  stats: RegistryStats;
  nodes: NodeView[];
  edges: EdgeView[];
  truncated: Truncation | null;
}

export interface Health {
  ok: boolean;
  generation: number;
  scorer: string;
  scorer_spec: string;
  default_scorer_spec: string;
  uptime_secs: number;
  scenario: ScenarioId | null;
  stats: RegistryStats;
  display_flag_line: number;
  uncorroborated_ceiling: number;
}

export interface ScenarioInfo {
  id: ScenarioId;
  title: string;
  expect: string;
  requires_scorer: string | null;
}

export interface Edge {
  target: string;
  target_type: EntityType;
  kind: EdgeType;
  weight: number;
  /** Present when the relation was created from content or structural similarity. */
  similarity: number | null;
}

export interface NeighborRef {
  id: string;
  entity_type: EntityType;
  belief: number;
  via: EdgeType;
  fan_in_users: number | null;
}

export type InferenceOutcome =
  | { kind: "Scored"; fraud_score: number; rationale: string; signals: string[] }
  | { kind: "NeedsHumanReview"; reason: string };

/**
 * The exact input a scoring decision saw.
 *
 * Both the rule engine and a model receive this same struct, which is what makes the
 * two comparable at all. Kept in the audit entry rather than the rendered prompt, so
 * a decision can be replayed against a different backend.
 */
export interface ScoringContext {
  node_id: string;
  entity_type: EntityType;
  current_confidence: number;
  trigger: string;
  degree: number;
  edge_histogram: Record<string, number>;
  fan_in: FanIn;
  suspicious_neighbors: NeighborRef[];
  hard_signals: string[];
  /**
   * Hops to the nearest hard signal this node knows about. `0` means it holds one.
   * `null` means none is reachable, which is what the corroboration ceiling keys on.
   */
  hard_evidence_hops: number | null;
  implicit_links: NeighborRef[];
  local_pressure: number;
  age_secs: number;
}

export interface GateRecord {
  local_pressure: number;
  threshold: number;
  opened: boolean;
  reason: string;
}

export interface InferenceRecord {
  backend: string;
  latency_ms: number;
  outcome: InferenceOutcome;
  context: ScoringContext;
}

/**
 * `trigger` is a tagged `Event`, not a string — the audit log records the message that
 * caused the decision, not a description of it. Only the tag is typed here because the
 * one-line rendering comes from the server; the payload is shown as-is when expanded.
 */
export interface AuditEntry {
  seq: number;
  node: string;
  timestamp: string;
  trigger: { event: string } & Record<string, unknown>;
  neighbor_context: NeighborRef[];
  gate: GateRecord;
  inference: InferenceRecord | null;
  confidence_before: number;
  confidence_after: number;
  note: string | null;
}

/** The node's own answer to `Inspect`, verbatim. */
export interface NodeSnapshot {
  id: string;
  entity_type: EntityType;
  confidence: number;
  peak_confidence: number;
  needs_review: boolean;
  review_reason: string | null;
  degree: number;
  edges: Edge[];
  fan_in: FanIn;
  neighbor_beliefs: Record<string, number>;
  hard_signals: string[];
  diagnoses: number;
  hit_diagnosis_cap: boolean;
  local_pressure: number;
  idle_secs: number;
  age_secs: number;
  /** Populated only by `/api/node/{id}`; `/api/graph` asks for snapshots without it. */
  audit: AuditEntry[];
  audit_dropped: number;
  chunks: StoredChunk[];
}

export interface StoredChunk {
  id: string;
  doc: string;
  ordinal: number;
  chars: number;
  text: string;
}

export interface NodeDetail {
  generation: number;
  scorer: string;
  snapshot: NodeSnapshot;
  audit_lines: string[];
  audit_dropped: number;
  expected: Expectation | null;
}

export interface Metrics {
  generation: number;
  scorer: string;
  uptime_secs: number;
  stats: RegistryStats;
  confidence_histogram: number[];
  needs_review: number;
  hit_diagnosis_cap: number;
  below_corroboration_ceiling: number;
  note: string;
}

export interface ScenarioOutcome {
  scenario: ScenarioId;
  planted: Planted;
  settled: boolean;
  settle_ms: number;
  peak_in_flight: number;
  residual_in_flight: number;
  scorer: string;
  generation: number;
  expectation: string;
}

export interface IngestResponse {
  generation: number;
  links_applied: number;
  links_rejected: number;
  signals_applied: number;
  signals_undeliverable: number;
  structure_settled: boolean | null;
  evidence_settled: boolean | null;
  settle_ms: number;
  stats: RegistryStats;
}

export interface MemoryIngestReport {
  doc: string;
  chars: number;
  chunks: number;
  placements: Array<{
    chunk_id: string;
    node_id: string;
    ordinal: number;
    chars: number;
    boundary: string;
    chunks_in_node: number;
  }>;
  skipped: Array<{ chunk_id: string; ordinal: number; chars: number; boundary: string; reason: string }>;
  boundaries: { paragraph: number; sentence: number; word: number; hard: number };
  embedder: string;
  dim: number;
  elapsed_ms: number;
}

export interface MemoryIngestResponse {
  generation: number;
  report: MemoryIngestReport;
}

export interface FactEvidence {
  doc: string;
  chunk_id: string;
  quote: string;
}

export interface KnowledgeFact {
  id: string;
  subject: string;
  predicate: string;
  object: string;
  evidence: FactEvidence[];
}

export type ActionStatus = "proposed" | "approved" | "simulated";

export interface ActionReceipt {
  adapter: string;
  reference: string;
  result: string;
}

export interface ActionProposal {
  id: string;
  rule_id: string;
  action: string;
  target: string;
  evidence: FactEvidence[];
  rationale: string;
  status: ActionStatus;
  approval_required: boolean;
  execution: ActionReceipt | null;
}

export interface KnowledgeResponse {
  generation: number;
  facts: KnowledgeFact[];
  proposals: ActionProposal[];
}

export interface KnowledgeFactResponse {
  generation: number;
  fact: KnowledgeFact;
}

export interface ActionCandidate {
  action: string;
  quote: string;
}

export interface KnowledgeFactCandidate {
  subject: string;
  predicate: string;
  object: string;
  quote: string;
}

export interface ExtractKnowledgeActionsResponse {
  generation: number;
  memory_node: string;
  doc: string;
  chunk_id: string;
  candidates: ActionCandidate[];
  fact_candidates: KnowledgeFactCandidate[];
  rejected_fact_candidates: number;
  reasoner: string;
  fact_extraction_note: string;
  note: string;
}

export interface SolveKnowledgeResponse {
  generation: number;
  proposals: ActionProposal[];
  note: string;
}

export interface KnowledgeActionResponse {
  generation: number;
  proposal: ActionProposal;
  note: string;
}

export type AgentOutcome =
  | { outcome: "Answered"; text: string; sources: string[] }
  | { outcome: "NeedsHumanReview"; reason: string }
  | { outcome: "Declined"; bound: string; detail: string };

export interface AgentReport {
  id: string;
  goal: string;
  depth: number;
  parent: string | null;
  outcome: AgentOutcome;
  elapsed_ms: number;
  inference_calls: number;
  children: string[];
  chunks_retrieved: number;
  nodes_inspected: number;
  trace: string[];
  reasoner: string;
}

export interface AgentAskResponse {
  generation: number;
  report: AgentReport;
}

export interface ResetResponse {
  generation: number;
  scorer: string;
  scorer_spec: string;
}

// ---------------------------------------------------------------------------
// websocket frames
// ---------------------------------------------------------------------------

/**
 * Engine events, forwarded verbatim from `ObservabilityEvent`.
 *
 * `AuditAppended` carries the whole entry, but this client does not render it from the
 * frame — it refetches `/api/node/{id}` so the line on screen is the one the server
 * produced. Two renderings of the same log would drift, and the audit trail is a
 * deliverable.
 */
export type EngineEvent =
  | { type: "NodeSpawned"; id: string; entity_type: EntityType }
  | {
      type: "EdgeAdded";
      from: string;
      to: string;
      kind: EdgeType;
      implicit: boolean;
      similarity: number | null;
    }
  | { type: "EdgeRemoved"; from: string; to: string }
  | { type: "ConfidenceChanged"; id: string; before: number; after: number; cause: string }
  | { type: "DiagnosisStarted"; id: string; local_pressure: number }
  | { type: "DiagnosisCompleted"; id: string; outcome: InferenceOutcome; latency_ms: number }
  | { type: "NeedsHumanReview"; id: string; reason: string }
  | { type: "NodePruned"; id: string; reason: string }
  | { type: "AuditAppended"; node: string; entry: AuditEntry }
  | { type: "ChunkStored"; node: string; chunk_id: string; doc: string; similarity: number | null; spawned: boolean }
  | { type: "PlacementRedone"; chunk_id: string; elected: string; reason: string }
  | { type: "AgentSpawned"; id: string; parent: string | null; depth: number; goal: string }
  | { type: "AgentFinished"; id: string; outcome: string; elapsed_ms: number; inference_calls: number }
  | { type: "Notice"; message: string };

/**
 * Frames the server originates. Every one means the same thing: incremental state is
 * no longer trustworthy, refetch `/api/graph`.
 */
export type ControlFrame =
  | { type: "Hello"; generation: number; scorer: string; node_count: number; action: "refetch" }
  | { type: "Lagged"; dropped: number; action: "refetch" }
  | { type: "GraphReplaced"; generation: number; scorer: string; action: "refetch" };

export type Frame = EngineEvent | ControlFrame;

const CONTROL_TYPES = new Set(["Hello", "Lagged", "GraphReplaced"]);

export function isControl(frame: Frame): frame is ControlFrame {
  return CONTROL_TYPES.has(frame.type);
}
