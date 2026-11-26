import { useEffect, useState, type FormEvent } from "react";
import {
  ApiError,
  addKnowledgeFact,
  approveKnowledgeAction,
  askAgent,
  simulateKnowledgeAction,
  extractKnowledgeActions,
  getKnowledge,
  getNode,
  ingestMemory,
  solveKnowledge,
} from "./api";
import type {
  ActionCandidate,
  ActionProposal,
  AgentReport,
  KnowledgeFact,
  KnowledgeFactCandidate,
  MemoryIngestResponse,
} from "./types";

const SAMPLE_TEXT = `Field response notes: When an exposure is confirmed, notify the care lead, isolate exposed contacts, and schedule follow-up testing after five days. For a product recall, lot-17 is an affected lot; quarantine each affected lot, identify affected lots, and trace every shipment to its receiving warehouse before contacting distributors. For a suspected compromised host, preserve authentication logs, isolate the host from the network, and record which systems it contacted. SCG stores passages as memory chunks, retrieves relevant text with source identifiers, and lets bounded agents inspect the graph without changing node confidence.`;

export function MemoryAgentPanel({
  disabled,
  onBusyChange,
  onRefresh,
}: {
  disabled: boolean;
  onBusyChange: (busy: boolean) => void;
  onRefresh: () => void;
}) {
  const [doc, setDoc] = useState("field-response-notes");
  const [text, setText] = useState(SAMPLE_TEXT);
  const [goal, setGoal] = useState("How should a team trace affected product lots and shipments?");
  const [focus, setFocus] = useState("");
  const [busy, setBusy] = useState(false);
  const [ingested, setIngested] = useState<MemoryIngestResponse | null>(null);
  const [answer, setAnswer] = useState<AgentReport | null>(null);
  const [facts, setFacts] = useState<KnowledgeFact[]>([]);
  const [proposals, setProposals] = useState<ActionProposal[]>([]);
  const [selectedSource, setSelectedSource] = useState("");
  const [sourceText, setSourceText] = useState("");
  const [actionCandidates, setActionCandidates] = useState<ActionCandidate[]>([]);
  const [factCandidates, setFactCandidates] = useState<KnowledgeFactCandidate[]>([]);
  const [extractNote, setExtractNote] = useState("");
  const [factExtractionNote, setFactExtractionNote] = useState("");
  const [extractionReasoner, setExtractionReasoner] = useState("");
  const [rejectedFactCandidates, setRejectedFactCandidates] = useState(0);
  const [subject, setSubject] = useState("lot-17");
  const [predicate, setPredicate] = useState("action_required");
  const [object, setObject] = useState("quarantine");
  const [quote, setQuote] = useState("quarantine each affected lot");
  const [knowledgeNote, setKnowledgeNote] = useState("");
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    void getKnowledge()
      .then((result) => {
        setFacts(result.facts);
        setProposals(result.proposals);
      })
      .catch((reason) => setError(reason instanceof ApiError ? reason.full : String(reason)));
  }, []);

  async function loadSource(nodeId: string, chunkId: string) {
    const detail = await getNode(nodeId);
    const chunk = detail.snapshot.chunks.find((item) => item.id === chunkId);
    if (!chunk) throw new Error(`Chunk ${chunkId} is no longer on memory node ${nodeId}`);
    setSelectedSource(`${nodeId}|${chunkId}`);
    setSourceText(chunk.text);
    setActionCandidates([]);
    setFactCandidates([]);
    setExtractNote("");
    setFactExtractionNote("");
    setExtractionReasoner("");
    setRejectedFactCandidates(0);
    setQuote((current) => current && chunk.text.includes(current) ? current : "");
  }

  async function run(event: FormEvent, action: "ingest" | "ask") {
    event.preventDefault();
    setBusy(true);
    onBusyChange(true);
    setError(null);
    try {
      if (action === "ingest") {
        const result = await ingestMemory(doc.trim(), text);
        setIngested(result);
        setAnswer(null);
        setSelectedSource("");
        setSourceText("");
        setActionCandidates([]);
        setFactCandidates([]);
        setExtractNote("");
        setFactExtractionNote("");
        setExtractionReasoner("");
        setRejectedFactCandidates(0);
        setQuote("quarantine each affected lot");
        onRefresh();
        const first = result.report.placements[0];
        if (first) await loadSource(first.node_id, first.chunk_id);
      } else {
        const ids = focus.split(",").map((id) => id.trim()).filter(Boolean);
        const result = await askAgent(goal.trim(), ids);
        setAnswer(result.report);
      }
    } catch (reason) {
      setError(reason instanceof ApiError ? reason.full : String(reason));
    } finally {
      setBusy(false);
      onBusyChange(false);
    }
  }

  async function saveFact(event: FormEvent) {
    event.preventDefault();
    const placement = ingested?.report.placements.find(
      (item) => `${item.node_id}|${item.chunk_id}` === selectedSource,
    );
    if (!placement) {
      setError("Select a stored chunk before adding a fact.");
      return;
    }
    setBusy(true);
    onBusyChange(true);
    setError(null);
    try {
      const result = await addKnowledgeFact({
        memory_node: placement.node_id,
        chunk_id: placement.chunk_id,
        subject,
        predicate,
        object,
        quote,
      });
      setFacts((current) => {
        const withoutSame = current.filter((fact) => fact.id !== result.fact.id);
        return [...withoutSame, result.fact];
      });
      const solved = await solveKnowledge();
      setProposals(solved.proposals);
      setKnowledgeNote(solved.note);
    } catch (reason) {
      setError(reason instanceof ApiError ? reason.full : String(reason));
    } finally {
      setBusy(false);
      onBusyChange(false);
    }
  }

  async function approve(id: string) {
    setBusy(true);
    onBusyChange(true);
    setError(null);
    try {
      const result = await approveKnowledgeAction(id);
      setProposals((current) => current.map((item) => item.id === id ? result.proposal : item));
      setKnowledgeNote(result.note);
    } catch (reason) {
      setError(reason instanceof ApiError ? reason.full : String(reason));
    } finally {
      setBusy(false);
      onBusyChange(false);
    }
  }

  async function simulate(id: string) {
    setBusy(true);
    onBusyChange(true);
    setError(null);
    try {
      const result = await simulateKnowledgeAction(id);
      setProposals((current) => current.map((item) => item.id === id ? result.proposal : item));
      setKnowledgeNote(result.note);
    } catch (reason) {
      setError(reason instanceof ApiError ? reason.full : String(reason));
    } finally {
      setBusy(false);
      onBusyChange(false);
    }
  }

  async function suggestActions() {
    const [memoryNode, chunkId] = selectedSource.split("|");
    if (!memoryNode || !chunkId) return;
    setBusy(true);
    onBusyChange(true);
    setError(null);
    try {
      const result = await extractKnowledgeActions(memoryNode, chunkId);
      setActionCandidates(result.candidates);
      setExtractNote(result.note);
      setFactCandidates(result.fact_candidates);
      setFactExtractionNote(result.fact_extraction_note);
      setExtractionReasoner(result.reasoner);
      setRejectedFactCandidates(result.rejected_fact_candidates);
    } catch (reason) {
      setError(reason instanceof ApiError ? reason.full : String(reason));
    } finally {
      setBusy(false);
      onBusyChange(false);
    }
  }

  const outcome = answer?.outcome;

  return (
    <section className="card memory-agent-card">
      <h3>Graph memory & agents</h3>
      <p className="dim small">
        Store domain notes as graph memory, then ask a bounded, read-only agent to retrieve
        evidence and inspect selected nodes. The default extractive reasoner quotes its
        sources without planning; configure <code>--agent-reasoner</code> with a model
        backend to enable decomposition and child agents.
      </p>

      <form onSubmit={(event) => void run(event, "ingest")}>
        <label className="field-label" htmlFor="memory-doc">Document name</label>
        <input
          id="memory-doc"
          required
          maxLength={120}
          value={doc}
          onChange={(event) => setDoc(event.target.value)}
        />
        <label className="field-label" htmlFor="memory-text">Document text</label>
        <textarea
          id="memory-text"
          required
          rows={5}
          maxLength={50_000}
          value={text}
          onChange={(event) => setText(event.target.value)}
        />
        <button className="wide" type="submit" disabled={disabled || busy}>
          {busy ? "working…" : "store in graph memory"}
        </button>
      </form>

      {ingested && (
        <div className="tool-result">
          <strong>{ingested.report.placements.length} chunks stored</strong>
          <span className="dim">
            {new Set(ingested.report.placements.map((p) => p.node_id)).size} memory nodes · {ingested.report.embedder} · {ingested.report.elapsed_ms}ms
          </span>
          {ingested.report.skipped.length > 0 && (
            <span className="warn">
              {ingested.report.skipped.length} chunks skipped: {ingested.report.skipped[0]?.reason ?? "no reason provided"}
            </span>
          )}
        </div>
      )}

      <div className="knowledge-workflow">
        <h4>Evidence facts â†’ deterministic actions</h4>
        <p className="dim small">
          A configured generation model can suggest source-linked fact triples, and an
          offline allowlist scan finds operational action words. Every suggestion is checked
          against the stored passage. Select a subject that appears in the quote and confirm
          the fact before deterministic rules create an approval-gated proposal.
        </p>
        {ingested?.report.placements.length ? (
          <form onSubmit={(event) => void saveFact(event)}>
            <label className="field-label" htmlFor="knowledge-source">Evidence chunk</label>
            <select
              id="knowledge-source"
              required
              value={selectedSource}
              onChange={(event) => {
                const value = event.target.value;
                const selected = ingested.report.placements.find(
                  (item) => `${item.node_id}|${item.chunk_id}` === value,
                );
                if (selected) {
                  void loadSource(selected.node_id, selected.chunk_id).catch((reason) =>
                    setError(reason instanceof ApiError ? reason.full : String(reason)),
                  );
                }
              }}
            >
              <option value="" disabled>Select a stored chunk</option>
              {ingested.report.placements.map((placement) => (
                <option key={`${placement.node_id}|${placement.chunk_id}`} value={`${placement.node_id}|${placement.chunk_id}`}>
                  {placement.chunk_id} Â· {placement.node_id}
                </option>
              ))}
            </select>
            {sourceText && (
              <details className="knowledge-source">
                <summary>view stored source chunk</summary>
                <p>{sourceText}</p>
              </details>
            )}
            <button
              className="wide"
              type="button"
              disabled={disabled || busy || !selectedSource}
              onClick={() => void suggestActions()}
            >
              {busy ? "extracting…" : "extract fact and action suggestions from this chunk"}
            </button>
            {actionCandidates.length > 0 && (
              <div className="knowledge-candidates">
                <strong>{actionCandidates.length} deterministic candidate{actionCandidates.length === 1 ? "" : "s"}</strong>
                {actionCandidates.map((candidate, index) => (
                  <div className="knowledge-candidate" key={`${candidate.action}:${index}`}>
                    <span><code>{candidate.action}</code> · “{candidate.quote}”</span>
                    <button
                      type="button"
                      disabled={disabled || busy}
                      onClick={() => { setObject(candidate.action); setQuote(candidate.quote); }}
                    >
                      use suggestion
                    </button>
                  </div>
                ))}
              </div>
            )}
            {factCandidates.length > 0 && (
              <div className="knowledge-candidates">
                <strong>{factCandidates.length} fact suggestion{factCandidates.length === 1 ? "" : "s"} · {extractionReasoner}</strong>
                {factCandidates.map((candidate, index) => (
                  <div className="knowledge-candidate" key={`${candidate.subject}:${candidate.predicate}:${index}`}>
                    <span>
                      ({candidate.subject}, {candidate.predicate}, {candidate.object}) · “{candidate.quote}”
                    </span>
                    <button
                      type="button"
                      disabled={disabled || busy}
                      onClick={() => {
                        setSubject(candidate.subject);
                        setPredicate(candidate.predicate);
                        setObject(candidate.object);
                        setQuote(candidate.quote);
                      }}
                    >
                      review this fact
                    </button>
                  </div>
                ))}
              </div>
            )}
            {factExtractionNote && (
              <p className="dim small">
                Structured extraction ({extractionReasoner}): {factExtractionNote}
                {rejectedFactCandidates > 0 && ` · ${rejectedFactCandidates} unsupported candidate(s) discarded`}
              </p>
            )}
            {extractNote && actionCandidates.length === 0 && (
              <p className="dim small">
                No supported action words were found. {extractNote}
              </p>
            )}
            <label className="field-label" htmlFor="knowledge-subject">Subject</label>
            <input id="knowledge-subject" required maxLength={200} value={subject} onChange={(event) => setSubject(event.target.value)} />
            <label className="field-label" htmlFor="knowledge-predicate">Predicate</label>
            <input id="knowledge-predicate" required maxLength={200} value={predicate} onChange={(event) => setPredicate(event.target.value)} />
            <label className="field-label" htmlFor="knowledge-object">Object / action</label>
            <input id="knowledge-object" required maxLength={200} value={object} onChange={(event) => setObject(event.target.value)} />
            <label className="field-label" htmlFor="knowledge-quote">Exact evidence quote</label>
            <textarea id="knowledge-quote" required rows={2} maxLength={512} value={quote} onChange={(event) => setQuote(event.target.value)} />
            <button className="wide" type="submit" disabled={disabled || busy || !selectedSource}>
              {busy ? "workingâ€¦" : "add cited fact and run rules"}
            </button>
          </form>
        ) : (
          <p className="dim small">Ingest a document to choose a chunk as fact evidence.</p>
        )}
        <div className="tool-result">
          <strong>{facts.length} evidence-linked fact{facts.length === 1 ? "" : "s"} Â· {proposals.length} action proposal{proposals.length === 1 ? "" : "s"}</strong>
          {facts.slice(-4).map((fact) => (
            <span className="dim small" key={fact.id}>
              {fact.id}: ({fact.subject}, {fact.predicate}, {fact.object}) Â· {fact.evidence.map((item) => item.chunk_id).join(", ")}
            </span>
          ))}
          {proposals.map((proposal) => (
            <div className="knowledge-action" key={proposal.id}>
              <strong>{proposal.action} â†’ {proposal.target}</strong>
              <span className="dim small">{proposal.rule_id} Â· {proposal.status} Â· evidence {proposal.evidence.map((item) => item.chunk_id).join(", ")}</span>
              <span className="small">{proposal.rationale}</span>
              {proposal.execution && (
                <span className="dim small">{proposal.execution.adapter} Â· {proposal.execution.result}</span>
              )}
              {proposal.status === "proposed" && (
                <button type="button" disabled={disabled || busy} onClick={() => void approve(proposal.id)}>
                  approve proposal
                </button>
              )}
              {proposal.status === "approved" && (
                <button type="button" disabled={disabled || busy} onClick={() => void simulate(proposal.id)}>
                  simulate approved action
                </button>
              )}
            </div>
          ))}
          {knowledgeNote && <span className="dim small">{knowledgeNote}</span>}
        </div>
      </div>

      <form className="agent-form" onSubmit={(event) => void run(event, "ask")}>
        <label className="field-label" htmlFor="agent-goal">Ask the graph agent</label>
        <textarea
          id="agent-goal"
          required
          rows={2}
          maxLength={600}
          value={goal}
          onChange={(event) => setGoal(event.target.value)}
        />
        <label className="field-label" htmlFor="agent-focus">Focus node IDs (optional, comma separated)</label>
        <input
          id="agent-focus"
          value={focus}
          placeholder="mem-… or entity ID"
          onChange={(event) => setFocus(event.target.value)}
        />
        <button className="wide" type="submit" disabled={disabled || busy}>
          {busy ? "working…" : "ask bounded agent"}
        </button>
      </form>

      {error && <p className="warn small">{error}</p>}
      {answer && outcome && (
        <div className="tool-result agent-result">
          <div className="agent-outcome">
            <strong>{outcome.outcome.replace(/([a-z])([A-Z])/g, "$1 $2")}</strong>
            <span className="dim">{answer.reasoner} · {answer.elapsed_ms}ms</span>
          </div>
          {outcome.outcome === "Answered" ? (
            <>
              <p>{outcome.text}</p>
              <div className="dim small">
                sources: {outcome.sources.length ? outcome.sources.join(", ") : "none returned"}
              </div>
            </>
          ) : outcome.outcome === "NeedsHumanReview" ? (
            <p className="warn small">{outcome.reason}</p>
          ) : (
            <p className="warn small">{outcome.bound}: {outcome.detail}</p>
          )}
          <div className="agent-stats dim small">
            {answer.chunks_retrieved} chunks · {answer.nodes_inspected} nodes · {answer.inference_calls} calls · {answer.children.length} child agents
          </div>
          <details>
            <summary>coordination trace ({answer.trace.length})</summary>
            <ol className="agent-trace">
              {answer.trace.map((line, i) => <li key={`${i}:${line}`}>{line}</li>)}
            </ol>
          </details>
        </div>
      )}
    </section>
  );
}
