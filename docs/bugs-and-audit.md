# SCG Multidisciplinary Audit and Bug Register

**Updated:** 2026-11-26  
**Purpose:** Describe SCG as it is implemented, evaluate its presentation claims, record cross-domain experiments, and track defects found and repaired.

## What SCG does

SCG is an in-memory actor graph for topology-driven risk reasoning. Each graph entity owns its state, confidence, audit trail, and message handler. A registry routes messages to entities; it does not expose a shared map of their beliefs. Observed topology changes and hard signals wake affected entities, whose local gate decides whether a scoring call is justified.

The current system has six related capabilities:

1. **Local graph reaction:** entity tasks disclose selected facts to neighbours through messages. They do not inspect another entity's state.
2. **Bounded belief propagation:** structural overlap can raise suspicion, while the corroboration ceiling prevents unsupported nodes from crossing the configured flag threshold.
3. **Graph metabolism:** confidence decays with time. Pruning is guarded by prior peak confidence and idle time so quiet baseline nodes are retained.
4. **Similarity reorganization:** the epistemic reorganizer may propose `Implicit` hypothesis edges. A separate memory index can connect `Memory` nodes with zero-pressure `Related` edges.
5. **Co-located memory and bounded agents:** memory nodes keep their own text chunks. A bounded agent retrieves chunks and inspects nodes through messages; it has no API to change confidence or graph topology.
6. **Evidence-linked action planning:** candidate facts cite exact memory chunks. Deterministic rules produce allowlisted proposals, detect conflicting facts, and require explicit approval before a proposal changes status.

The current fraud benchmark and scorer are still domain-specific. The other domains below demonstrate structural mappings and exercise memory, agents, and metabolism; they do not establish real-world detection accuracy in those fields.

## Judge's view: novelty and efficiency

The most defensible contribution is the combination of actor-owned graph state, push-based disclosure, an event-triggered local gate, explicit corroboration limits, time-based forgetting, and an agent supervisor that reads without mutating beliefs. The code and tests support those architectural properties.

Novelty is not established by architecture alone. A judge should treat SCG as a systems prototype and ask for comparative measurements before accepting any claim that this design is new or better than prior event-driven graph systems.

Efficiency is also only partially measured. Evaluation reports message counts, diagnosis counts, and phase timings for the synthetic workload. There is no matched global-scan baseline, throughput benchmark, memory-per-node measurement, or cost comparison. The claim that work is triggered locally is visible in the event flow, but a speedup over a scan has not been measured.

## Cross-domain mappings exercised

The fixtures map domain-specific concepts onto the existing SCG ontology and enter through the same public ingest API.

| Domain | `User` | `Device` | `Ip` | `Card` | `Transaction` | hard signal |
|---|---|---|---|---|---|---|
| Healthcare response | patient | clinic | regional service | care plan | encounter | `ManualReport` |
| Cybersecurity | host | jump box | network address | credential | login session | `ManualReport` |
| Supply-chain recall | distributor | warehouse | logistics region | product lot | shipment | `ManualReport` |

The three fixtures were imported over HTTP with all expected links and signals accepted and both ingest phases settled. A separate supply-chain smoke stored a recall protocol as graph memory, retrieved it with a cited agent answer, and read the stored chunk back from its memory node. Core tests also run coordinated child-agent plans and metabolism decay against the three mappings.

These mappings are examples, not domain profiles. Signal vocabulary, edge weights, feature semantics, and the held-out dataset remain fraud-oriented. Healthcare, cybersecurity, and supply-chain accuracy require domain-specific labeled data, validated features, and evaluation before any operational claim.

## Findings and remediation

| Finding | Status | Fix and verification |
|---|---|---|
| Hypothesis edges could leak corroboration and join unrelated nodes into large components. | Fixed | Hard-evidence provenance now excludes generated similarity edges; structural fingerprints and eligibility were tightened. Regression coverage exercises provenance and similarity behavior. Current default and no-epistemic results are close, and only 6 implicit edges appeared in the latest held-out default run. |
| Hop disclosures could retain stale corroboration after edge removal. | Fixed | Per-neighbour split-horizon disclosure and re-evaluation clear invalid paths. Core tests cover pruning and propagation. |
| Shared-device corroboration could stall just below the ceiling. | Fixed | The peer support threshold was aligned with the corroboration bound and checked against both a shared-device ring and the household control. |
| The evaluation stress flag decayed tuning data and measured held-out before metabolism could act. | Fixed | Threshold tuning now uses baseline settings; stress runs a separate 2-second post-cascade held-out window and records pre/post metrics, confidence decay, and pruning. The latest isolated run decayed 1,100 nodes; none met the guarded prune conditions. |
| Confidence decay could trigger new scoring at every neighbour. | Fixed | `NeighborConfidenceChanged` marks decay-originated propagation as ineligible to reopen scoring. Regression test: `propagated_decay_updates_do_not_reopen_scoring`. |
| Pruned labeled nodes could disappear from node-metric denominators. | Fixed | Missing labeled nodes count as unflagged; a regression test pins false-negative accounting. The report exposes the missing-label count. |
| Memory retrieval was diluted by stop words, related-hop expansion and the extractive planner path had gaps, and prompts assumed fraud analysis. | Fixed | Hash embeddings filter stop words, retrieval and planning paths are covered, and agent prompts are domain-neutral. Core tests cover retrieval, source attribution, planning bounds, and cross-domain coordination. |
| Memory, `Related`, and agent events were absent from the dashboard client types and node panel. | Fixed | The dashboard now renders memory nodes and stored chunks, recognizes `Related` edges, logs memory/agent events, and includes memory ingestion and agent question controls. Frontend typecheck and production build pass. |
| Server had no public route for memory ingestion or bounded agent questions. | Fixed | Added `POST /api/memory` and `POST /api/agent`, input bounds, handler tests, and a live HTTP smoke. |
| Similarity-derived `Related` edges could be injected through `/api/ingest`, although CLI input already refused generated edges. | Fixed | The server now rejects both `Implicit` and `Related` input and names the producing subsystem and valid observed-edge alternatives. A handler validation test covers both types. |
| Memory placement spawned a new topic when the closest centroid was full even if another above-threshold node had space. | Fixed | Placement now searches all indexed candidates in similarity order and selects the first eligible node; a regression test covers the full-best/available-second case. |
| A partial or zero-store document ingest could reserve its name forever, preventing a retry after an embedder outage. | Fixed | In-flight reservations are separated from committed chunks. Same-content partial retries write only missing ordinals; zero-store attempts release the reservation, and completed documents remain protected against duplication. Two ingest tests cover both cases. |
| Document chunks stopped at read-only RAG; there was no fact provenance or deterministic workflow proposal. | Implemented with a local simulation adapter | A configured generation reasoner can suggest general triples in structured JSON mode; a local scanner also detects a small allowlist of actions when no model is available. Candidates preserve exact quotes. The generation-scoped ledger accepts a fact only when its memory source, exact quote, and subject phrase match the stored chunk. Deterministic rules create allowlisted `action_required` proposals and conflict reviews. After human approval, a deterministic local simulator returns an idempotent receipt without external effects. Core and API tests cover model output validation, fallback extraction, provenance rejection, determinism, conflicts, approval, and simulation. |
| The server always used an extractive reasoner, so the live API could not run a planning model or demonstrate child agents. | Partially resolved | Added `--agent-reasoner` and preserve that reasoner across graph resets. The default remains `extractive` and intentionally does not plan. Core scripted tests verify bounded child coordination. No Ollama service or model was available on this machine for a live model-backed child-agent run. |
| The work claims local efficiency without a global-scan baseline. | Open | Add a matched workload and measure throughput, message volume, memory, and scan cost on the same machine before making a comparative efficiency claim. |
| Cross-domain runs have no labeled ground truth or domain-specific scoring policies. | Open | Treat the current fixtures as integration demonstrations only. Build and validate data and policies for each field before reporting domain accuracy. |

## Verified evaluation results

The latest default run used dataset seed `20260830`, 24 tuning cohorts and 6 held-out cohorts (14,434 nodes total). The threshold was selected on tuning data only.

| Measure | Default | Epistemic disabled |
|---|---:|---:|
| Node precision | 0.709 | 0.704 |
| Node recall | 0.199 | 0.197 |
| Node F1 | 0.311 | 0.308 |
| Ring recall, all planted rings | 60.0% | 60.0% |
| Ring recall, structurally addressable | 75.0% | 75.0% |
| Detected-component precision | 75.0% | 78.3% |

In the default run, 6 implicit edges were present. The ring-component measure uses observed explicit edges only; it excludes both `Implicit` and `Related` edges. These numbers are synthetic fraud-benchmark results and vary with concurrent message delivery. Quote the generated report for the presentation, not this table.

In the isolated metabolism stress run, tuning remained on baseline settings. During the 2,000 ms held-out observation, 1,100 nodes lost confidence and 0 were pruned. Node recall moved from 0.199 before the window to 0.000 after it; there were no flagged predictions, so precision and F1 are undefined after decay. This verifies decay, not that pruning happens in every graph. The configured prior-peak and idle-time guards correctly prevented those nodes from being pruned.

Reports: [default held-out](../reports/heldout.txt), [no-epistemic comparison](../reports/heldout-no-epistemic.txt), and [isolated metabolism stress](../reports/metabolism-stress-isolated.txt). The normal report was restored after comparison runs.

## Presentation limits and setup

- The server's default agent reasoner is `extractive-no-model`. It quotes retrieved text with source IDs but never decomposes a goal, so a normal no-model demo will show zero child agents.
- Structured fact extraction requires a configured generation-capable reasoner. It returns untrusted JSON suggestions, and the server discards malformed predicates, invented quotes, unsupported subjects, and action claims whose verb is absent from the citation. The offline fallback only scans a small action-word allowlist. A scripted reasoner tests the structured output and validation paths; no live model backend was available for an end-to-end generation run. A person confirms each fact; only confirmed facts reach the deterministic solvers.
- The action layer includes a local simulator. Approval is required, and simulation stores an idempotent receipt; no email, ticket, quarantine, isolation, or other external action is executed.
- A websocket client should refetch `/api/graph` after `GraphReplaced`. The server announces the replacement but does not replay the new graph's earlier node and edge events to a subscriber that connects afterward; the websocket smoke now waits for replacement, then ingests and observes a fresh event sequence.
- To exercise recursive planning live, run the server with a reachable, configured planning backend, for example `cargo run -p scg-server -- --agent-reasoner ollama:<model>`. The answer panel reports the selected reasoner, child count, source IDs, and trace. A model must be installed and running; none was available during this audit.
- `node scripts/domain-scenario-smoke.mjs` checks all three domain imports. `node scripts/presentation-smoke.mjs` leaves a supply-chain graph with retrievable memory and checks cited fact review, deterministic solving, approval, local simulation, the agent API, and memory node detail.
- SCG is single-process and in-memory. Restarting the server loses graph and memory state. Persistence, distributed operation, and tamper-proof audit storage are not implemented.
- The frontend production bundle is 808.22 kB minified for its largest JavaScript chunk, above Vite's 500 kB advisory. The production build passes; this is a performance follow-up, not a runtime failure.

## Research references

The graph records documents and facts as source entities, extraction as an activity, and the human or configured tool as an agent, following the provenance concepts in [W3C PROV-O](https://www.w3.org/TR/prov-o/). The roadmap can express validation constraints with [W3C SHACL](https://www.w3.org/TR/shacl/) and report results instead of silently discarding invalid claims. Evaluation and oversight should record test context, observed behavior, and known limits as described in the [NIST AI RMF Measure function](https://airc.nist.gov/airmf-resources/playbook/measure/).
