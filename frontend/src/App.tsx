// The dashboard.
//
// Reads from two places, in a fixed relationship: the websocket for everything that
// happens, and `/api/graph` for a snapshot when the server says the stream has a hole in
// it. There is no `setInterval` in this file, and adding one would be the single easiest
// way to make this page demonstrate the opposite of what it is for.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ApiError, getGraph, getScenarios, ingest, reset, runScenario } from "./api";
import { GraphCanvas, ENTITY_SHAPE_LEGEND, bands } from "./GraphCanvas";
import { MemoryAgentPanel } from "./MemoryAgentPanel";
import { NodePanel } from "./NodePanel";
import { applyEvent, emptyGraph, fromSnapshot } from "./graphState";
import type { GraphState } from "./graphState";
import { useStream } from "./useStream";
import type { ControlFrame, EngineEvent, ScenarioInfo } from "./types";

/** Lines kept in the event feed. Old lines are dropped, and the count says how many. */
const LOG_LIMIT = 400;

const INGEST_EXAMPLE = `{
  "links": [
    { "from": "u-r1-4", "from_type": "User",
      "to": "dev-r1", "to_type": "Device", "kind": "UsedDevice" },
    { "from": "u-r1-4", "from_type": "User",
      "to": "card-r1", "to_type": "Card", "kind": "UsedCard" }
  ],
  "signals": []
}`;

interface LogLine {
  seq: number;
  kind: "event" | "note" | "warn";
  text: string;
  /** The node the line is about, so a line in the feed can open the audit trail behind it. */
  node: string | null;
}

/** Which node a frame is about, for the detail panel's refetch. */
function subjectOf(ev: EngineEvent): string | null {
  switch (ev.type) {
    case "NodeSpawned":
    case "ConfidenceChanged":
    case "DiagnosisStarted":
    case "DiagnosisCompleted":
    case "NeedsHumanReview":
    case "NodePruned":
      return ev.id;
    case "AuditAppended":
      return ev.node;
    case "ChunkStored":
      return ev.node;
    case "EdgeAdded":
    case "EdgeRemoved":
      return ev.from;
    case "PlacementRedone":
    case "AgentSpawned":
    case "AgentFinished":
    case "Notice":
      return null;
  }
}

function describe(ev: EngineEvent): string {
  switch (ev.type) {
    case "NodeSpawned":
      return `spawned ${ev.id} (${ev.entity_type})`;
    case "EdgeAdded":
      return ev.implicit
        ? `implicit ${ev.from} ~ ${ev.to} at cos ${ev.similarity?.toFixed(3) ?? "?"}`
        : `${ev.kind}  ${ev.from} → ${ev.to}`;
    case "EdgeRemoved":
      return `dropped ${ev.from} — ${ev.to}`;
    case "ConfidenceChanged":
      return `${ev.id}  ${ev.before.toFixed(3)} → ${ev.after.toFixed(3)}   ${ev.cause}`;
    case "DiagnosisStarted":
      return `${ev.id} self_diagnose (pressure ${ev.local_pressure.toFixed(3)})`;
    case "DiagnosisCompleted":
      return ev.outcome.kind === "Scored"
        ? `${ev.id} scored ${ev.outcome.fraud_score.toFixed(3)} in ${ev.latency_ms}ms — ${ev.outcome.rationale}`
        : `${ev.id} NEEDS REVIEW after ${ev.latency_ms}ms — ${ev.outcome.reason}`;
    case "NeedsHumanReview":
      return `${ev.id} degraded: ${ev.reason}`;
    case "NodePruned":
      return `pruned ${ev.id}: ${ev.reason}`;
    case "AuditAppended":
      return `audit ${ev.node} #${ev.entry.seq}`;
    case "ChunkStored":
      return `memory stored ${ev.chunk_id} on ${ev.node}${ev.spawned ? " (new node)" : ""}`;
    case "PlacementRedone":
      return `memory placement retried for ${ev.chunk_id}: ${ev.reason}`;
    case "AgentSpawned":
      return `agent ${ev.id} d${ev.depth} started: ${ev.goal.slice(0, 100)}`;
    case "AgentFinished":
      return `agent ${ev.id} ${ev.outcome} in ${ev.elapsed_ms}ms (${ev.inference_calls} calls)`;
    case "Notice":
      return ev.message;
  }
}

function severity(ev: EngineEvent): LogLine["kind"] {
  if (ev.type === "NeedsHumanReview") return "warn";
  if (ev.type === "DiagnosisCompleted" && ev.outcome.kind === "NeedsHumanReview") return "warn";
  if (ev.type === "Notice") return "note";
  return "event";
}

export default function App() {
  const [graph, setGraph] = useState<GraphState>(emptyGraph);
  const [log, setLog] = useState<LogLine[]>([]);
  const [dropped, setDropped] = useState(0);
  const [scenarios, setScenarios] = useState<ScenarioInfo[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const [revision, setRevision] = useState(0);
  const [status, setStatus] = useState<string>("");
  const [statusKind, setStatusKind] = useState<"ok" | "warn">("ok");
  const [busy, setBusy] = useState(false);
  const [frozen, setFrozen] = useState(false);
  const [showIngest, setShowIngest] = useState(false);
  const [ingestBody, setIngestBody] = useState(INGEST_EXAMPLE);
  const [scorerSpec, setScorerSpec] = useState("");

  const seqRef = useRef(0);
  const selectedRef = useRef<string | null>(null);
  selectedRef.current = selected;

  const push = useCallback((kind: LogLine["kind"], text: string, node: string | null = null) => {
    seqRef.current += 1;
    const line: LogLine = { seq: seqRef.current, kind, text, node };
    setLog((prev) => {
      const next = prev.length >= LOG_LIMIT ? prev.slice(prev.length - LOG_LIMIT + 1) : prev.slice();
      next.push(line);
      return next;
    });
  }, []);

  // `/api/graph`, coalesced. Several control frames can arrive together — a reset emits
  // a Notice and a GraphReplaced — and each one asking for its own snapshot would mean
  // one round-trip per node, several times over, for one change.
  const refreshing = useRef(false);
  const refreshAgain = useRef(false);
  const refresh = useCallback(async () => {
    if (refreshing.current) {
      refreshAgain.current = true;
      return;
    }
    refreshing.current = true;
    try {
      for (;;) {
        refreshAgain.current = false;
        const view = await getGraph();
        setGraph(fromSnapshot(view));
        if (!refreshAgain.current) break;
      }
    } catch (e) {
      push("warn", e instanceof ApiError ? e.full : String(e));
    } finally {
      refreshing.current = false;
    }
  }, [push]);

  const onEvent = useCallback(
    (ev: EngineEvent) => {
      setGraph((prev) => applyEvent(prev, ev));
      const subject = subjectOf(ev);
      push(severity(ev), describe(ev), subject);
      if (subject !== null && subject === selectedRef.current) {
        setRevision((n) => n + 1);
      }
    },
    [push],
  );

  const onControl = useCallback(
    (frame: ControlFrame) => {
      switch (frame.type) {
        case "Hello":
          push("note", `stream open — graph ${frame.generation}, ${frame.scorer}, ${frame.node_count} nodes`);
          break;
        case "Lagged":
          // Not smoothed over. The observability channel drops rather than applying
          // backpressure, because a slow dashboard must never be able to slow down
          // detection. The cost is that the client can miss events, and saying so is
          // better than rendering a graph with holes in it.
          setDropped((n) => n + frame.dropped);
          push("warn", `fell behind: ${frame.dropped} events dropped — refetching`);
          break;
        case "GraphReplaced":
          push("note", `graph replaced — generation ${frame.generation}, ${frame.scorer}`);
          setSelected(null);
          break;
      }
      void refresh();
    },
    [push, refresh],
  );

  const onUnknown = useCallback(
    (raw: string, reason: string) => {
      push("warn", `unrecognised frame (${reason}): ${raw.slice(0, 160)}`);
    },
    [push],
  );

  const stream = useStream({ onEvent, onControl, onUnknown });

  useEffect(() => {
    void getScenarios()
      .then(setScenarios)
      .catch((e: unknown) => push("warn", e instanceof ApiError ? e.full : String(e)));
    void refresh();
  }, [push, refresh]);

  const act = useCallback(
    async (label: string, fn: () => Promise<string>) => {
      setBusy(true);
      setStatus(`${label}…`);
      setStatusKind("ok");
      try {
        const message = await fn();
        setStatus(message);
        setStatusKind("ok");
      } catch (e) {
        setStatus(e instanceof ApiError ? e.full : String(e));
        setStatusKind("warn");
      } finally {
        setBusy(false);
        void refresh();
      }
    },
    [refresh],
  );

  const flagged = useMemo(
    () => [...graph.nodes.values()].filter((n) => n.confidence >= graph.displayFlagLine).length,
    [graph],
  );
  const review = useMemo(
    () => [...graph.nodes.values()].filter((n) => n.needs_review).length,
    [graph],
  );
  const implicit = useMemo(
    () => [...graph.edges.values()].filter((e) => e.implicit).length,
    [graph],
  );

  const bandList = bands(graph.displayFlagLine, graph.uncorroboratedCeiling);

  return (
    <div className="app">
      <header className="top">
        <div className="brand">
          <strong>SCG</strong>
          <span className="dim">symbiotic cognitive graph</span>
        </div>
        <div className={`conn conn-${stream.state}`}>
          {stream.state === "open"
            ? `stream open · ${stream.received} frames`
            : stream.state === "connecting"
              ? "connecting…"
              : `disconnected · retry ${stream.attempts}`}
        </div>
        <div className="meta">
          <span>graph {graph.generation}</span>
          <span>scorer {graph.scorer}</span>
          {graph.scenario && <span>scenario {graph.scenario}</span>}
          <span>{graph.nodes.size} nodes</span>
          <span>{graph.edges.size} edges</span>
          {graph.stats && <span>{graph.stats.messages_sent} messages</span>}
          {graph.stats && graph.stats.in_flight > 0 && (
            <span className="hot">{graph.stats.in_flight} in flight</span>
          )}
        </div>
      </header>

      <div className="body">
        <div className="left">
          <section className="card">
            <h3>Scenarios</h3>
            <p className="dim small">
              Each one states its expected outcome before it runs. Planting replaces the
              graph; scenario labels explain results and never set confidence.
            </p>
            <div className="scenarios">
              {scenarios.map((s) => (
                <button
                  key={s.id}
                  disabled={busy}
                  onClick={() =>
                    void act(`planting ${s.id}`, async () => {
                      const out = await runScenario(s.id);
                      setSelected(null);
                      return `${s.id}: ${out.planted.nodes} nodes, ${out.planted.signals} signals, ${
                        out.settled ? `settled in ${out.settle_ms}ms` : `still reacting after ${out.settle_ms}ms`
                      } (peak ${out.peak_in_flight} in flight)`;
                    })
                  }
                >
                  <span className="sc-title">{s.title}</span>
                  <span className="sc-expect">{s.expect}</span>
                  {s.requires_scorer && (
                    <span className="sc-scorer">switches the backend to “{s.requires_scorer}”</span>
                  )}
                </button>
              ))}
              {scenarios.length === 0 && <span className="dim">no server</span>}
            </div>
          </section>

          <section className="card">
            <h3>Graph</h3>
            <div className="row">
              <input
                value={scorerSpec}
                placeholder="scorer (blank keeps current)"
                onChange={(e) => setScorerSpec(e.target.value)}
              />
              <button
                disabled={busy}
                onClick={() =>
                  void act("resetting", async () => {
                    const out = await reset(scorerSpec.trim() || undefined);
                    setSelected(null);
                    return `empty graph ${out.generation} on ${out.scorer} (${out.scorer_spec})`;
                  })
                }
              >
                reset
              </button>
            </div>
            <label className="check">
              <input type="checkbox" checked={frozen} onChange={(e) => setFrozen(e.target.checked)} />
              freeze layout
            </label>
            <button className="ghost wide" onClick={() => setShowIngest((v) => !v)}>
              {showIngest ? "hide" : "show"} ingest
            </button>
            {showIngest && (
              <>
                <p className="dim small">
                  Links first, then signals, each phase allowed to settle — the order the
                  eval harness uses. <code>Implicit</code> and <code>Related</code> edges are
                  refused because they are generated by the reorganizer and memory index.
                </p>
                <textarea
                  rows={9}
                  spellCheck={false}
                  value={ingestBody}
                  onChange={(e) => setIngestBody(e.target.value)}
                />
                <button
                  disabled={busy}
                  onClick={() =>
                    void act("ingesting", async () => {
                      let parsed: unknown;
                      try {
                        parsed = JSON.parse(ingestBody);
                      } catch (e) {
                        throw new ApiError(0, "that is not valid JSON", e instanceof Error ? e.message : null);
                      }
                      const out = await ingest(parsed);
                      const bad =
                        out.links_rejected + out.signals_undeliverable > 0
                          ? `; ${out.links_rejected} links rejected, ${out.signals_undeliverable} signals landed nowhere`
                          : "";
                      return `${out.links_applied} links, ${out.signals_applied} signals in ${out.settle_ms}ms${bad}`;
                    })
                  }
                >
                  ingest
                </button>
              </>
            )}
            {status && <p className={statusKind === "warn" ? "warn small" : "dim small"}>{status}</p>}
          </section>

          <MemoryAgentPanel
            disabled={busy}
            onBusyChange={setBusy}
            onRefresh={() => void refresh()}
          />

          <section className="card">
            <h3>Legend</h3>
            <ul className="legend">
              {bandList.map((b) => (
                <li key={b.key} title={b.note}>
                  <span className="swatch" style={{ background: b.colour }} />
                  {b.label}
                </li>
              ))}
            </ul>
            <ul className="legend">
              <li>
                <span className="swatch ring-fraud" /> border: scenario said fraudulent
              </li>
              <li>
                <span className="swatch ring-clean" /> border: scenario said legitimate
              </li>
              <li>
                <span className="swatch dash-implicit" /> dashed violet: implicit edge, with
                cosine
              </li>
            </ul>
            <ul className="legend shapes">
              {ENTITY_SHAPE_LEGEND.map(([type, shape]) => (
                <li key={type}>
                  <span className="dim">{shape}</span> {type}
                </li>
              ))}
            </ul>
            <p className="dim small">
              The line at {graph.displayFlagLine.toFixed(2)} is a rendering choice, not a
              measured operating point. The threshold that produces a precision or recall
              figure is selected by <code>scg-eval</code> on the tuning split and printed
              in its report. Nothing on this page is that number.
            </p>
          </section>

          <section className="card">
            <h3>This graph</h3>
            <dl className="facts">
              <dt>at or above the line</dt>
              <dd>{flagged}</dd>
              <dt>needs review</dt>
              <dd>{review}</dd>
              <dt>implicit edges</dt>
              <dd>{implicit}</dd>
              {graph.stats && (
                <>
                  <dt>diagnoses</dt>
                  <dd>{graph.stats.diagnoses}</dd>
                  <dt>pruned</dt>
                  <dd>{graph.stats.pruned}</dd>
                  {graph.stats.undeliverable > 0 && (
                    <>
                      <dt className="warn">undeliverable</dt>
                      <dd className="warn">{graph.stats.undeliverable}</dd>
                    </>
                  )}
                </>
              )}
              <dt>events since snapshot</dt>
              <dd>{graph.appliedSinceSnapshot}</dd>
            </dl>

            {graph.agreement && (
              <>
                <h4>Against the scenario's labels</h4>
                <dl className="facts">
                  <dt>labelled fraudulent</dt>
                  <dd>{graph.agreement.expected_fraudulent}</dd>
                  <dt>of those, above the line</dt>
                  <dd>{graph.agreement.caught}</dd>
                  <dt>labelled legitimate</dt>
                  <dd>{graph.agreement.expected_legitimate}</dd>
                  <dt>of those, above the line</dt>
                  <dd className={graph.agreement.false_alarms > 0 ? "warn" : ""}>
                    {graph.agreement.false_alarms}
                  </dd>
                </dl>
                <p className="dim small">{graph.agreement.note}</p>
              </>
            )}

            {graph.truncated && (
              <p className="warn small">
                {graph.truncated.total_nodes} nodes, {graph.truncated.shown} drawn, kept by{" "}
                {graph.truncated.kept_by}.
              </p>
            )}
            {dropped > 0 && (
              <p className="warn small">
                {dropped} events dropped by this client since it connected. The graph below
                came from a snapshot; the feed has gaps.
              </p>
            )}
          </section>
        </div>

        <main className="center">
          <GraphCanvas
            nodes={graph.nodes}
            edges={graph.edges}
            flagLine={graph.displayFlagLine}
            ceiling={graph.uncorroboratedCeiling}
            selected={selected}
            onSelect={setSelected}
            frozen={frozen}
          />
          <section className="feed">
            <h3>
              Events <span className="dim">newest last · {log.length} shown</span>
            </h3>
            <Feed log={log} onPick={setSelected} />
          </section>
        </main>

        <NodePanel nodeId={selected} revision={revision} onClose={() => setSelected(null)} />
      </div>
    </div>
  );
}

/** Autoscrolls only while already at the bottom, so reading back is not interrupted. */
function Feed({ log, onPick }: { log: LogLine[]; onPick: (id: string) => void }) {
  const ref = useRef<HTMLDivElement | null>(null);
  const pinned = useRef(true);

  useEffect(() => {
    const el = ref.current;
    if (el && pinned.current) el.scrollTop = el.scrollHeight;
  }, [log]);

  return (
    <div
      className="feed-lines"
      ref={ref}
      onScroll={(e) => {
        const el = e.currentTarget;
        pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
      }}
    >
      {log.map((line) => {
        const node = line.node;
        if (node === null) {
          return (
            <div key={line.seq} className={`line line-${line.kind}`}>
              {line.text}
            </div>
          );
        }
        // Clicking a line opens that node's audit log. The line and the log are two views
        // of the same append — the feed is the broadcast copy, the panel is the node's own
        // record — so being able to get from one to the other is the point of keeping the
        // node id on the line.
        return (
          <button
            key={line.seq}
            className={`line line-${line.kind} line-pick`}
            onClick={() => onPick(node)}
            title={`open ${node}`}
          >
            {line.text}
          </button>
        );
      })}
      {log.length === 0 && (
        <div className="dim">
          Nothing yet. Plant a scenario, or post to <code>/api/ingest</code> — every line
          here was pushed by a node, not read on a timer.
        </div>
      )}
    </div>
  );
}
