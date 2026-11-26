// The node detail panel — the audit trail, per decision.
//
// This is the deliverable the plan calls a "per-decision audit trail", so it renders the
// server's own one-line summaries rather than re-deriving them from the structured
// entry. Two renderings of the same log drift, and the moment they do, the one on screen
// is the one people believe.
//
// It fetches on selection change and on a revision counter the parent bumps when an
// event names this node. That is event-driven, not polled: no timer here re-reads a node
// that has not changed.

import { useEffect, useRef, useState } from "react";
import { ApiError, getNode } from "./api";
import type { AuditEntry, NodeDetail } from "./types";

/**
 * Trailing debounce on the refetch.
 *
 * A cascade can append twenty audit entries to one node inside a few milliseconds.
 * Firing a fetch per entry would put twenty `Inspect` messages in that node's mailbox
 * — the dashboard would be adding load to the thing it is measuring.
 */
const REFETCH_DEBOUNCE_MS = 150;

export interface NodePanelProps {
  nodeId: string | null;
  /** Bumped by the parent when a frame names this node. */
  revision: number;
  onClose: () => void;
}

export function NodePanel({ nodeId, revision, onClose }: NodePanelProps) {
  const [detail, setDetail] = useState<NodeDetail | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<number | null>(null);

  // Guards against a slow response for a node the user has already navigated away
  // from overwriting a fast response for the one they are looking at now.
  const wantedRef = useRef<string | null>(null);

  useEffect(() => {
    wantedRef.current = nodeId;
    if (nodeId === null) {
      setDetail(null);
      setError(null);
      return;
    }

    const timer = window.setTimeout(() => {
      void getNode(nodeId)
        .then((d) => {
          if (wantedRef.current !== nodeId) return;
          setDetail(d);
          setError(null);
        })
        .catch((e: unknown) => {
          if (wantedRef.current !== nodeId) return;
          setDetail(null);
          // A 404 here is a real outcome, not a bug: metabolism prunes nodes, and a
          // reset replaces the graph. Saying which happened is more useful than
          // clearing the panel silently.
          setError(e instanceof ApiError ? e.full : String(e));
        });
    }, REFETCH_DEBOUNCE_MS);

    return () => window.clearTimeout(timer);
  }, [nodeId, revision]);

  if (nodeId === null) {
    return (
      <aside className="panel">
        <div className="panel-empty">
          Select a node to see the decisions it made and the evidence each one saw.
        </div>
      </aside>
    );
  }

  if (error !== null) {
    return (
      <aside className="panel">
        <header className="panel-head">
          <h2>{nodeId}</h2>
          <button className="ghost" onClick={onClose}>
            close
          </button>
        </header>
        <p className="warn">{error}</p>
      </aside>
    );
  }

  if (detail === null) {
    return (
      <aside className="panel">
        <header className="panel-head">
          <h2>{nodeId}</h2>
          <button className="ghost" onClick={onClose}>
            close
          </button>
        </header>
        <p className="dim">asking the node…</p>
      </aside>
    );
  }

  const s = detail.snapshot;
  const beliefs = Object.entries(s.neighbor_beliefs).sort((a, b) => b[1] - a[1]);

  return (
    <aside className="panel">
      <header className="panel-head">
        <h2>
          {s.id} <span className="dim">{s.entity_type}</span>
        </h2>
        <button className="ghost" onClick={onClose}>
          close
        </button>
      </header>

      {detail.expected && (
        <div className={`label label-${detail.expected}`}>
          scenario label: {detail.expected} — the graph was never told this
        </div>
      )}

      {s.needs_review && (
        <div className="label label-review">
          needs human review — {s.review_reason ?? "no reason recorded"}
          <div className="dim small">
            No score, rather than a low one. This is the terminal state for anything
            unparseable, non-finite, or timed out.
          </div>
        </div>
      )}

      <dl className="facts">
        <Fact k="confidence" v={s.confidence.toFixed(4)} />
        <Fact k="peak" v={s.peak_confidence.toFixed(4)} />
        <Fact k="local pressure" v={s.local_pressure.toFixed(4)} />
        <Fact k="degree" v={String(s.degree)} />
        <Fact
          k="diagnoses"
          v={`${s.diagnoses}${s.hit_diagnosis_cap ? "  (cap reached)" : ""}`}
        />
        <Fact k="idle" v={`${s.idle_secs.toFixed(1)}s`} />
        <Fact k="age" v={`${s.age_secs.toFixed(1)}s`} />
        <Fact
          k="fan-in"
          v={`users ${s.fan_in.users} · devices ${s.fan_in.devices} · ips ${s.fan_in.ips} · cards ${s.fan_in.cards} · txns ${s.fan_in.transactions}`}
        />
        <Fact
          k="hard signals"
          v={s.hard_signals.length > 0 ? s.hard_signals.join(", ") : "none"}
        />
      </dl>

      <section>
        <h3>Edges ({s.edges.length})</h3>
        <ul className="rows">
          {s.edges.map((e) => (
            <li key={`${e.kind}:${e.target}`} className={e.kind === "Implicit" ? "implicit" : ""}>
              <code>{e.target}</code>
              <span className="dim">
                {e.kind} · w {e.weight.toFixed(2)}
                {e.similarity !== null && ` · cos ${e.similarity.toFixed(3)}`}
              </span>
            </li>
          ))}
          {s.edges.length === 0 && <li className="dim">none</li>}
        </ul>
      </section>

      {s.entity_type === "Memory" && (
        <section>
          <h3>Stored text ({s.chunks.length} chunks)</h3>
          <ul className="rows memory-chunks">
            {s.chunks.map((chunk) => (
              <li key={chunk.id} className="memory-chunk">
                <div className="memory-chunk-meta">
                  <code>{chunk.id}</code>
                  <span className="dim">{chunk.chars} chars</span>
                </div>
                <p>{chunk.text}</p>
              </li>
            ))}
            {s.chunks.length === 0 && <li className="dim">no stored text</li>}
          </ul>
        </section>
      )}

      <section>
        <h3>Neighbour beliefs ({beliefs.length})</h3>
        <p className="dim small">
          Copies of what neighbours <em>disclosed</em>, with the age they arrived at. Not
          live reads — this node cannot see another node's state, which is why a device
          has to volunteer its fan-in rather than a user going to look.
        </p>
        <ul className="rows">
          {beliefs.map(([id, belief]) => (
            <li key={id}>
              <code>{id}</code>
              <span className="dim">{belief.toFixed(3)}</span>
            </li>
          ))}
          {beliefs.length === 0 && <li className="dim">nothing disclosed yet</li>}
        </ul>
      </section>

      <section>
        <h3>Audit log ({detail.audit_lines.length})</h3>
        {detail.audit_dropped > 0 && (
          <p className="warn small">
            {detail.audit_dropped} earlier {detail.audit_dropped === 1 ? "entry" : "entries"}{" "}
            evicted by the retention window.
          </p>
        )}
        <ol className="audit">
          {detail.audit_lines.map((line, i) => {
            const entry = s.audit[i];
            const open = expanded === i;
            return (
              <li key={entry?.seq ?? i}>
                <button
                  className="audit-line"
                  onClick={() => setExpanded(open ? null : i)}
                  title={entry ? "show the evidence this decision saw" : undefined}
                >
                  {line}
                </button>
                {open && entry && <AuditDetail entry={entry} />}
              </li>
            );
          })}
          {detail.audit_lines.length === 0 && (
            <li className="dim">nothing yet — this node has not been asked to re-think</li>
          )}
        </ol>
      </section>
    </aside>
  );
}

function Fact({ k, v }: { k: string; v: string }) {
  return (
    <>
      <dt>{k}</dt>
      <dd>{v}</dd>
    </>
  );
}

/**
 * The structured entry behind one audit line.
 *
 * The point of showing the `ScoringContext` is that it is the *entire* input to the
 * decision — the same struct the rule engine and a model both receive. A decision that
 * cannot be re-derived from what is displayed here is not auditable, so this shows the
 * whole thing rather than a summary of it.
 */
function AuditDetail({ entry }: { entry: AuditEntry }) {
  const inf = entry.inference;
  return (
    <div className="audit-detail">
      <div className="kv">
        <span>trigger</span>
        <code>{entry.trigger.event}</code>
      </div>
      <div className="kv">
        <span>gate</span>
        <code>
          {entry.gate.opened ? "opened" : "closed"} at{" "}
          {entry.gate.local_pressure.toFixed(3)} vs {entry.gate.threshold.toFixed(2)} —{" "}
          {entry.gate.reason}
        </code>
      </div>
      <div className="kv">
        <span>confidence</span>
        <code>
          {entry.confidence_before.toFixed(4)} → {entry.confidence_after.toFixed(4)}
        </code>
      </div>
      {entry.note && (
        <div className="kv">
          <span>note</span>
          <code>{entry.note}</code>
        </div>
      )}

      {inf === null ? (
        <p className="dim small">No scorer was called for this entry.</p>
      ) : (
        <>
          <div className="kv">
            <span>backend</span>
            <code>
              {inf.backend} · {inf.latency_ms}ms
            </code>
          </div>
          {inf.outcome.kind === "Scored" ? (
            <>
              <div className="kv">
                <span>score</span>
                <code>{inf.outcome.fraud_score.toFixed(3)}</code>
              </div>
              <div className="kv">
                <span>rationale</span>
                <code>{inf.outcome.rationale}</code>
              </div>
              {inf.outcome.signals.length > 0 && (
                <div className="kv">
                  <span>signals</span>
                  <code>{inf.outcome.signals.join(", ")}</code>
                </div>
              )}
            </>
          ) : (
            <div className="kv">
              <span className="warn">review</span>
              <code>{inf.outcome.reason}</code>
            </div>
          )}

          <div className="kv">
            <span>evidence hops</span>
            <code>
              {inf.context.hard_evidence_hops === null
                ? "none reachable — the corroboration ceiling applies"
                : `${inf.context.hard_evidence_hops} hop${inf.context.hard_evidence_hops === 1 ? "" : "s"} to a hard signal`}
            </code>
          </div>
          {inf.context.suspicious_neighbors.length > 0 && (
            <div className="kv">
              <span>saw</span>
              <code>
                {inf.context.suspicious_neighbors
                  .map((n) => `${n.id} ${n.belief.toFixed(2)} via ${n.via}`)
                  .join("  ·  ")}
              </code>
            </div>
          )}
          {inf.context.implicit_links.length > 0 && (
            <div className="kv">
              <span>implicit</span>
              <code>
                {inf.context.implicit_links.map((n) => `${n.id} ${n.belief.toFixed(2)}`).join("  ·  ")}
              </code>
            </div>
          )}
        </>
      )}
    </div>
  );
}
