# Demo runbook

## What has to land

Three claims, in this order. Everything else is decoration.

1. A graph update triggers reasoning inside the affected neighbourhood — no central job scanning for work.
2. A flagged decision has an inspectable audit trail: what triggered it, what the node could see, whether the gate opened, what the scorer returned, and how belief moved.
3. When inference is unusable, the node holds no score and escalates, rather than inventing one.

The fourth thing, which decides whether the first three are believed: **the system must keep the household signal local.** A genuine dispute can raise its source account; the tablet, private cards, and other people in the home should stay below the line. Show the one expected false alarm and make clear what caused it.

## Before starting

**Verified 2026-11-26.** The report below was generated, the server and dashboard were
started, all six scenarios were planted, and both smoke tests passed. Use these commands on
this machine:

```bash
wsl -d Ubuntu-24.04 -- bash scripts/wsl-eval.sh
wsl -d Ubuntu-24.04 -- bash scripts/wsl-server.sh --bind 127.0.0.1:8080 --agent-reasoner extractive
```

```bash
cd frontend && npm run dev
```

Then, from the repository root, prove the running system before the audience arrives:

```bash
node scripts/ws-smoke.mjs
node scripts/dashboard-smoke.mjs
node scripts/domain-scenario-smoke.mjs
node scripts/presentation-smoke.mjs
```

`presentation-smoke.mjs` leaves a supply-chain recall graph with one stored memory
document. The dashboard's **Graph memory & agents** card can ingest more notes and ask a
bounded agent; the node panel shows each memory chunk and the answer shows its source IDs
and trace. The default `extractive` reasoner quotes retrieved text and does not plan child
agents. To demonstrate decomposition and child coordination, start the server with a
reachable model backend, for example `--agent-reasoner ollama:<model>`. The answer reports
the reasoner name and child count so a no-model run cannot be mistaken for a coordinated
model run.

The same card now has an **Evidence facts → deterministic actions** step. Ingest the recall
protocol, select its stored chunk, and click **extract fact and action suggestions from this chunk**. Choose
`quarantine`, set subject `lot-17`, keep predicate `action_required`, then add the suggested
fact. The API verifies the exact excerpt and subject against the stored chunk. The solver returns an
approval-gated quarantine proposal with its rule ID and source quote. Approve it to record
approval in the local ledger, then choose **simulate approved action** to show the receipt.
With the default no-model reasoner, the deterministic scanner
recognizes only a small action-word allowlist. With a configured generation model, the same
button also suggests general fact triples; SCG verifies every quote and subject before a
person confirms a candidate. The local simulator is idempotent and does not call an external system.

The last preflight smoke deliberately leaves a supply-chain graph and stored protocol in
memory. Press **reset** before the first scenario if you want to follow the fraud-focused
live flow below from an empty graph.

The generic commands remain:

```bash
mkdir -p reports && cargo run --release -p scg-eval -- --out reports/heldout.txt --json reports/heldout.json
```

```bash
cargo run -p scg-server
```

```bash
cd frontend && npm run dev
```

- Release mode is not optional. The metabolic sweep and the brute-force vector index are hot loops, and a debug build's timings measure the build.
- If `scg-eval` exits non-zero, the graph did not reach a standstill before measurement and the report it just printed is not valid. Do not show it. This is deliberate: a harness that reported unusable results as success is how a bad number ends up on a slide.
- Record the commit hash. The report prints the dataset seed, split counts, engine config, and scorer itself, so those do not need transcribing.
- Read the report's `validity` section before deciding to show the report at all. A non-zero undeliverable-signal count means a chargeback landed nowhere, which is the difference between "the detector missed it" and "the evidence never arrived".
- Have the malformed-inference path ready — it is a scenario button, not a separate build.
- Do not state a precision or recall figure that is not in the report you just generated.
- The seeded generator reproduces the dataset, while concurrent actor delivery can change
  the measured metrics from run to run. Read the report generated immediately before the
  presentation and quote only its values. Say they are the rules baseline on synthetic
  data; they are not a real-world or model-backed result.

## Live flow

On a fresh server the dashboard opens empty. Nothing has happened, and the feed says so.

**1 — Plant the ring.** *Sharded ring.* Four accounts on one device and one card; one of them has a chargeback. Watch the feed rather than the graph: every line in it was pushed by a node when its own state changed. The structural edges land first and settle, then the chargeback arrives and the cascade is a separate, visible burst. That ordering is the claim — reasoning followed the topology change.

**2 — Read one decision.** Click a flagged node, or click a line in the feed to jump straight to the node it was about. The panel is that node's own audit log: the triggering event, the neighbour context it actually used, the gate decision and why, the scorer and its latency, and belief before and after. Point out that the `Device` node *disclosed* its fan-in in a message — the `User` could not have looked it up, because no node can read another node's state.

**3 — Plant the control.** *Shared tablet (household).* Reset first. Three accounts on one tablet, separate cards, one genuine dispute. The account holding the chargeback crosses the line; the tablet, the two other accounts, and all three private cards stay below it. The dashboard counts the source account as one false alarm because the dispute is genuine. Explain that limitation, then show that the suspicion did not spread across the household.

**4 — Plant the café.** *Café wifi.* Thirty unrelated accounts on one IP, two disputes. The IP stays low. Fan-in suspicion rises across the small-group band and then falls, because a device with four users is a ring and an IP with four hundred is infrastructure. A monotone fan-in curve makes this the single largest source of false positives in any graph detector.

**5 — Show what is given up.** *Ring with no chargeback.* Same shape as step 1, no evidence anywhere. Every node stalls under 0.45 and never reaches the flag line. Say plainly that this is recall traded for precision, on purpose, and that the eval report counts these separately from rings that were missed for other reasons.

**6 — Break the model.** *Model returns garbage.* The same ring as step 1, against a backend whose every reply is unparseable. Expect no model score to be applied, no panic, and every affected node marked NEEDS REVIEW with the parse failure recorded in its audit log. The chargeback source can still hold the confidence floor from the hard signal; that is evidence handling, not an invented model score. Open one node and read the parse reason — it names the keys that were present. Then note that the process is still running and the graph is still live.

**7 — Show the measurement.** Switch to the report. Held-out node and ring metrics, the threshold and the fact that it was chosen on tuning data only, at least one named miss with its cause, and the blind-spot section. The demo graphs are six to ten nodes; none of them is evidence, and the report is.

## Narration

> “This chargeback is an event, not a batch-job input. The transaction and the accounts around it react because their mailboxes received something, and each one decides from its own state whether scoring is worth doing. Nothing polled for this. The panel on the right is that node's own record of that decision — not a log line we reconstructed afterwards.”

And for step 3:

> “This is almost the same graph. Three accounts, one shared device, a real chargeback. The difference is that they have separate cards, and people share hardware constantly while they essentially never share cards. If this escalated, we would be flagging every family in the country, and that is a worse outcome than missing rings.”

## What not to overclaim

- An implicit edge is a hypothesis, not evidence. It is dashed for that reason.
- A single striking ring is not an accuracy result. The report is.
- No persistence, no distributed operation, no tamper-proof log. Process restart loses the graph, and that is a stated tradeoff rather than an unfinished feature.
- A shared IP does not prove fraud.
- The miss class — a ring with no observable shared topology — is in the report and should be said out loud, not waited for.
- The 0.55 line in the dashboard's legend is a rendering boundary, not a measured operating point. The threshold that any metric was computed at comes from `scg-eval`, and it is not that number.
