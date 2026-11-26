// Leave a live cross-domain graph with retrievable memory and run a read-only agent.
// Usage: node scripts/presentation-smoke.mjs
// The server must be running; set SCG_BASE_URL to use a different address.
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const base = (process.env.SCG_BASE_URL ?? "http://127.0.0.1:8080").replace(/\/$/, "");
const root = resolve(dirname(fileURLToPath(import.meta.url)), "../examples/scenarios/domains");
const fixture = JSON.parse(readFileSync(resolve(root, "supply-chain-recall.json"), "utf8"));

async function post(path, body) {
  const response = await fetch(`${base}${path}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  const result = await response.json();
  if (!response.ok) throw new Error(`${path} ${response.status}: ${JSON.stringify(result)}`);
  return result;
}

await post("/api/reset", {});
const generatedEdge = await fetch(`${base}/api/ingest`, {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({
    links: [{ from: "mem-a", from_type: "Memory", to: "mem-b", to_type: "Memory", kind: "Related" }],
    signals: [],
  }),
});
const refusal = await generatedEdge.json();
if (generatedEdge.status !== 400 || !refusal.error?.includes("Related") || !refusal.hint?.includes("memory index")) {
  throw new Error(`server accepted or misreported a generated Related edge: ${JSON.stringify(refusal)}`);
}

const graph = await post("/api/ingest", fixture.ingest);
if (graph.links_rejected || graph.signals_undeliverable || !graph.structure_settled || !graph.evidence_settled) {
  throw new Error(`domain graph did not settle cleanly: ${JSON.stringify(graph)}`);
}

const document = "Recall response protocol: lot-17 is an affected lot; isolate the affected lot, trace each shipment to its receiving warehouse, notify distributors, and record which quality team approved the release. The report must list the lot identifier and shipment dates.";
const memory = await post("/api/memory", { doc: "recall-response-protocol", text: document });
if (memory.report.placements.length === 0 || memory.report.skipped.length !== 0) {
  throw new Error(`memory ingest incomplete: ${JSON.stringify(memory.report)}`);
}

const placement = memory.report.placements[0];
const extracted = await post("/api/knowledge/extract", {
  memory_node: placement.node_id,
  chunk_id: placement.chunk_id,
});
if (extracted.fact_candidates.length !== 0 || !extracted.fact_extraction_note.includes("does not generate structured facts")) {
  throw new Error(`no-model fact extraction did not report its limits honestly: ${JSON.stringify(extracted)}`);
}
const isolateCandidate = extracted.candidates.find((item) => item.action === "isolate");
if (!isolateCandidate || !isolateCandidate.quote.includes("isolate the affected lot")) {
  throw new Error(`action candidate extraction missed the cited directive: ${JSON.stringify(extracted)}`);
}
const factBody = {
  memory_node: placement.node_id,
  chunk_id: placement.chunk_id,
  subject: "lot-17",
  predicate: "action_required",
  object: "isolate",
  quote: isolateCandidate.quote,
};
const unsupportedAction = await fetch(`${base}/api/knowledge/facts`, {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({ ...factBody, object: "quarantine" }),
});
if (unsupportedAction.status !== 400) {
  throw new Error("fact with an action absent from its citation was accepted");
}
const fact = await post("/api/knowledge/facts", factBody);
if (fact.fact.evidence[0]?.chunk_id !== placement.chunk_id) {
  throw new Error(`fact lost its source chunk: ${JSON.stringify(fact.fact)}`);
}
const solved = await post("/api/knowledge/solve", {});
const proposal = solved.proposals.find((item) => item.action === "isolate" && item.target === "lot-17");
if (!proposal || !proposal.approval_required || proposal.evidence[0]?.quote !== factBody.quote) {
  throw new Error(`deterministic solver did not return a grounded proposal: ${JSON.stringify(solved)}`);
}
const approved = await post(`/api/knowledge/actions/${encodeURIComponent(proposal.id)}/approve`, {});
if (approved.proposal.status !== "approved" || !approved.note.includes("no external side effect")) {
  throw new Error(`approval boundary was not clear: ${JSON.stringify(approved)}`);
}
const simulated = await post(`/api/knowledge/actions/${encodeURIComponent(proposal.id)}/simulate`, {});
if (simulated.proposal.status !== "simulated"
  || simulated.proposal.execution?.adapter !== "local-simulator/v1"
  || !simulated.proposal.execution.result.includes("no external system was called")) {
  throw new Error(`local action simulation did not return a safe receipt: ${JSON.stringify(simulated)}`);
}
const repeatedSimulation = await post(`/api/knowledge/actions/${encodeURIComponent(proposal.id)}/simulate`, {});
if (repeatedSimulation.proposal.execution?.reference !== simulated.proposal.execution.reference) {
  throw new Error("repeating simulation changed its receipt");
}

const question = "What should the team do with an affected lot and its shipments?";
const asked = await post("/api/agent", { goal: question });
if (asked.report.outcome.outcome !== "Answered") {
  throw new Error(`agent did not answer: ${JSON.stringify(asked.report)}`);
}
const cited = asked.report.outcome.sources.some((source) => source.includes("recall-response-protocol"));
if (!cited || !asked.report.trace.length) {
  throw new Error(`agent answer lacks source provenance or trace: ${JSON.stringify(asked.report)}`);
}

const memoryNode = memory.report.placements[0].node_id;
const detailResponse = await fetch(`${base}/api/node/${encodeURIComponent(memoryNode)}`);
const detail = await detailResponse.json();
if (!detailResponse.ok || !detail.snapshot.chunks.some((chunk) => chunk.doc === "recall-response-protocol")) {
  throw new Error(`memory node detail is missing stored text: ${JSON.stringify(detail)}`);
}

console.log(`PASS supply-chain graph: ${graph.links_applied} links, ${graph.signals_applied} signals`);
console.log("PASS generated Related edge refused as client input");
console.log(`PASS memory API: ${memory.report.placements.length} chunks in ${new Set(memory.report.placements.map((p) => p.node_id)).size} node(s)`);
console.log(`PASS deterministic action extraction: ${extracted.candidates.length} candidate(s) from stored chunk ${placement.chunk_id}`);
console.log(`PASS fact provenance and deterministic solver: ${fact.fact.id} -> ${proposal.action} ${proposal.target}`);
console.log(`PASS approval and local action simulation: ${simulated.proposal.status} · ${simulated.proposal.execution.adapter} · idempotent receipt`);
console.log(`PASS read-only agent: ${asked.report.outcome.sources.length} source(s), ${asked.report.children.length} child agent(s), ${asked.report.trace.length} trace step(s)`);
console.log(`PASS node detail: ${detail.snapshot.chunks.length} stored chunk(s) visible for ${memoryNode}`);
