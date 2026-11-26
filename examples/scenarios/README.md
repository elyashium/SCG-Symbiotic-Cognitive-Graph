# Demo fixtures

## Mapped domain fixtures

Three additional fixtures exercise the same graph, memory, agent, and metabolism
mechanisms with different domain labels:

| fixture | primary mapping | shared resource | external evidence mapping |
| --- | --- | --- | --- |
| [`domains/healthcare-outbreak.json`](domains/healthcare-outbreak.json) | patient â†’ `User` | clinic â†’ `Device` | report â†’ `ManualReport` |
| [`domains/cyber-lateral-movement.json`](domains/cyber-lateral-movement.json) | host â†’ `Device` | jump infrastructure â†’ `Ip` | alert â†’ `ManualReport` |
| [`domains/supply-chain-recall.json`](domains/supply-chain-recall.json) | distributor â†’ `User` | warehouse â†’ `Device` | quality report â†’ `ManualReport` |

Import each fixture through the public API and check that every edge, signal, and
settle result is accepted:

```bash
node scripts/domain-scenario-smoke.mjs
```

These are ontology-mapping and lifecycle demonstrations. The scorer still uses the
current SCG entity and signal vocabulary, including fraud-derived `UsedDevice`,
`UsedIp`, and `UsedCard` weights. A passing fixture proves that ingest, graph
coordination, evidence propagation, memory retrieval, and bounded agent delegation
run on the mapped structures; it does not establish clinical, cybersecurity, or
supply-chain detection accuracy. Those domains need their own signal definitions,
scorer policy, labels, and held-out datasets before accuracy claims are appropriate.

Two labelled inputs for `POST /api/ingest`, and the reason there are two of them.

```bash
curl -s -X POST localhost:8080/api/ingest \
  -H 'content-type: application/json' \
  --data @examples/scenarios/sharded-ring.json
```

| file | what it is | should it escalate? |
| --- | --- | --- |
| [`sharded-ring.json`](sharded-ring.json) | four accounts on one device **and** one card, one chargeback | yes |
| [`shared-tablet.json`](shared-tablet.json) | three accounts on one tablet, **separate** cards, one genuine dispute | no |

Post the second one. It is the fixture that matters. Its topology is almost the first
one's — several users, one shared device, a chargeback in the neighbourhood — and a
detector that keys on that shape flags it, which means flagging every household that
shares a tablet. The distinction the graph has to find is that people share hardware
constantly and cards essentially never, which is why `UsedCard` carries weight 1.00 and
`UsedDevice` 0.90. A run that escalates both is not a partial success; it is the failure
mode this pair exists to expose.

## These are not evidence

Nothing measured comes from this directory. Six-node graphs are sized to be legible on a
screen while the cascade happens, and a precision figure computed over two of them would
mean nothing. Every number goes through `scg-eval` against a seeded dataset and a held-out
split — see [the evaluation protocol](../../docs/evaluation.md).

They are also inputs only: a list of edges and a chargeback that already happened, which
is what a defensive detector needs to be pointed at. Nothing here executes or probes
anything.

## The relationship to the dashboard buttons

The dashboard's scenario buttons do **not** read these files. They call
[`crates/scg-server/src/scenarios.rs`](../../crates/scg-server/src/scenarios.rs), which
plants the same graphs through `Graph::link` and `Graph::hard_signal` — the same two
operations the HTTP handler above ends up calling. That is deliberate: a scenario that
needed a privileged path into the engine would be evidence the demo was staged.

The ids here are identical to the ones that code plants (`u-r1-*`, `dev-r1`, `card-r1`;
`u-family-*`, `dev-family-tablet`), so the two paths are comparable and any drift between
them shows up as a different `nodes` count in the response rather than as a quiet
divergence. The Rust definitions are authoritative; these files are the curl equivalents
for the ring and its control. The other four scenarios — café wifi, the ring with no
chargeback, twin rings, and the malformed-model degradation — exist only there, because
the first two are large or need a specific backend and the last two need the reorganizer's
sweep timing.

## Wire format

`links` and `signals` both default to empty, so either may be omitted.

- `from` / `to` — entity ids, created on first mention.
- `from_type` / `to_type` — `User`, `Device`, `Ip`, `Card`, `Transaction`.
- `kind` on a link — `UsedDevice`, `UsedCard`, `UsedIp`, `Initiated`, `Involved`,
  `Implicit`. Do not post `Implicit`: it is the reorganizer's hypothesis class, and
  asserting one by hand is claiming as observed the thing the system is supposed to infer.
- `kind` on a signal — `Chargeback` (the default) or `ManualReport`.
- `magnitude` on a signal — optional, overrides `hard_signal_floor`, clamped to `[0, 1]`.
- `settle` — defaults to `true`, so the response describes a finished cascade rather than
  one in progress.

The handler applies every link first, lets the structure settle, and only then delivers
the signals. That ordering is not cosmetic: the claim under test is that reasoning is
triggered by topology change, so a device crossing its fan-in threshold and a chargeback
arriving afterwards are two observable events rather than one smeared through ingest.

Check `links_rejected` and `signals_undeliverable` in the response before reading anything
into the result. A non-zero `links_rejected` almost always means an id was misspelled in
one of the two records that were supposed to share it, and a non-zero
`signals_undeliverable` means a chargeback landed on a node that does not exist — which is
the difference between "the detector missed it" and "the evidence never arrived".
