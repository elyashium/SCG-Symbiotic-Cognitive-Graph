// The graph canvas.
//
// `vis-network` is imperative and owns its own layout state, so the DataSets live in
// refs and are mutated in place rather than rebuilt each render. Rebuilding would reset
// every node's position on every event, which at one event per confidence change means
// the layout would never stop moving and the thing the graph is supposed to show — which
// nodes lit up, and in what order — would be lost in the churn.
//
// ## Colour is banded, not a gradient
//
// Five bands, each corresponding to an actual constant in the engine: the corroboration
// ceiling, the display line, and the degraded state. A smooth gradient would look better
// and imply a resolution these numbers do not have — the difference between 0.61 and 0.68
// is not meaningful to a human reading a canvas, whereas "crossed the line" is. Magnitude
// is carried by node size, which is continuous and obviously approximate.

import { useEffect, useRef } from "react";
import { DataSet, Network } from "vis-network/standalone";
import "vis-network/styles/vis-network.css";
import type { EdgeState, NodeState } from "./graphState";
import type { EntityType } from "./types";

export interface Band {
  key: string;
  label: string;
  colour: string;
  /** What the band means in terms of the engine's own constants. */
  note: string;
}

/**
 * The five bands, brightest last.
 *
 * `degraded` is first because it is not a point on the confidence axis at all — a node
 * in `NeedsHumanReview` has no score, and colouring it by whatever its confidence
 * happened to be before the scorer failed would show a belief the system does not hold.
 */
export function bands(flagLine: number, ceiling: number): Band[] {
  return [
    {
      key: "degraded",
      label: "needs human review",
      colour: "#a855f7",
      note: "the scorer returned nothing usable; the node holds no score, not a low one",
    },
    {
      key: "flagged",
      label: `at or above ${flagLine.toFixed(2)}`,
      colour: "#e11d48",
      note: "the display line, which matches contagion_threshold — a rendering choice, not a measured operating point",
    },
    {
      key: "suspected",
      label: `${ceiling.toFixed(2)} to ${flagLine.toFixed(2)}`,
      colour: "#ea580c",
      note: "believed, but not enough to make a neighbour re-think",
    },
    {
      key: "capped",
      label: `up to ${ceiling.toFixed(2)}`,
      colour: "#0284c7",
      note: "UNCORROBORATED_CEILING — suspicion with no hard evidence within CORROBORATION_HORIZON hops cannot exceed this, by construction",
    },
    {
      key: "quiet",
      label: "under 0.05",
      colour: "#334155",
      note: "no belief worth drawing",
    },
  ];
}

function bandOf(node: NodeState, all: Band[], flagLine: number, ceiling: number): Band {
  // Index-safe reads: `bands` returns a fixed five, but the compiler does not know that
  // and a fallback beats a non-null assertion on rendering code.
  const fallback: Band = { key: "quiet", label: "", colour: "#334155", note: "" };
  if (node.needs_review) return all[0] ?? fallback;
  if (node.confidence >= flagLine) return all[1] ?? fallback;
  if (node.confidence > ceiling) return all[2] ?? fallback;
  if (node.confidence > 0.05) return all[3] ?? fallback;
  return all[4] ?? fallback;
}

/** Ground truth, when a scenario supplied it. Border only; fill is always the graph's own conclusion. */
const EXPECTED_BORDER = {
  fraudulent: "#fbbf24",
  legitimate: "#22c55e",
} as const;

const UNLABELLED_BORDER = "#0f172a";

const SHAPES: Record<EntityType, string> = {
  User: "dot",
  Device: "square",
  Ip: "diamond",
  Card: "triangle",
  Transaction: "hexagon",
  Memory: "database",
};

export const ENTITY_SHAPE_LEGEND: [EntityType, string][] = [
  ["User", "circle"],
  ["Device", "square"],
  ["Ip", "diamond"],
  ["Card", "triangle"],
  ["Transaction", "hexagon"],
  ["Memory", "database"],
];

interface VisNode {
  id: string;
  label: string;
  title: HTMLElement;
  shape: string;
  size: number;
  color: {
    background: string;
    border: string;
    highlight: { background: string; border: string };
  };
  borderWidth: number;
  borderWidthSelected: number;
  font: { color: string; size: number };
  shadow: { enabled: boolean; color: string; size: number; x: number; y: number };
}

interface VisEdge {
  id: string;
  from: string;
  to: string;
  title: HTMLElement;
  label: string;
  width: number;
  dashes: boolean | number[];
  color: { color: string; highlight: string; opacity: number };
  font: { color: string; size: number; strokeWidth: number };
}

/**
 * Tooltips as a DOM node rather than a string.
 *
 * `vis-network` puts a string title through `innerHTML`, which drops the newlines these
 * tooltips are built out of and would interpolate ids that came in over `/api/ingest`
 * into markup. `textContent` per line does neither.
 */
function titleEl(lines: string[]): HTMLElement {
  const el = document.createElement("div");
  el.className = "vis-tip";
  for (const line of lines) {
    const row = document.createElement("div");
    row.textContent = line;
    el.appendChild(row);
  }
  return el;
}

const EXPLICIT_EDGE = "#475569";
/** The reorganizer's own hypothesis. Deliberately the only coloured edge on the canvas. */
const IMPLICIT_EDGE = "#a78bfa";
/** One endpoint holds it and the other does not — a cascade mid-flight, not a bug. */
const ONE_SIDED_EDGE = "#64748b";

function nodeTitle(node: NodeState, flagLine: number): HTMLElement {
  const lines = [
    `${node.id}  (${node.entity_type})`,
    `confidence ${node.confidence.toFixed(3)}   peak ${node.peak_confidence.toFixed(3)}`,
    `${node.confidence >= flagLine ? "at or above" : "below"} the display line ${flagLine.toFixed(2)}`,
    `degree ${node.degree}   local pressure ${node.local_pressure.toFixed(3)}`,
    `fan-in  users ${node.fan_in.users}  devices ${node.fan_in.devices}  ips ${node.fan_in.ips}  cards ${node.fan_in.cards}`,
    `diagnoses ${node.diagnoses}${node.hit_diagnosis_cap ? " (hit the per-node cap)" : ""}`,
  ];
  if (node.hard_signals.length > 0) {
    lines.push(`hard signals: ${node.hard_signals.join(", ")}`);
  }
  if (node.needs_review) {
    lines.push(`NEEDS REVIEW: ${node.review_reason ?? "no reason recorded"}`);
  }
  if (node.last_cause) lines.push(`last change: ${node.last_cause}`);
  if (node.expected) lines.push(`scenario label: ${node.expected}`);
  if (node.from_stream) {
    lines.push("(seen on the stream only; some fields fill in on the next snapshot)");
  }
  return titleEl(lines);
}

function toVisNode(node: NodeState, all: Band[], flagLine: number, ceiling: number): VisNode {
  const band = bandOf(node, all, flagLine, ceiling);
  const border = node.expected ? EXPECTED_BORDER[node.expected] : UNLABELLED_BORDER;
  return {
    id: node.id,
    label: node.id,
    title: nodeTitle(node, flagLine),
    shape: SHAPES[node.entity_type],
    size: 11 + node.confidence * 21,
    color: {
      background: band.colour,
      border,
      highlight: { background: band.colour, border: "#f8fafc" },
    },
    borderWidth: node.expected ? 3 : 1,
    borderWidthSelected: 4,
    font: { color: "#e2e8f0", size: 12 },
    // A diagnosis in flight is the one transient worth animating: it is the moment the
    // node is doing the reasoning this whole design is about.
    shadow: node.diagnosing
      ? { enabled: true, color: "#fde68a", size: 26, x: 0, y: 0 }
      : { enabled: false, color: "#000000", size: 0, x: 0, y: 0 },
  };
}

function edgeTitle(edge: EdgeState): HTMLElement {
  const lines = [`${edge.from} — ${edge.to}`, `kind ${edge.kind}   weight ${edge.weight.toFixed(2)}`];
  if (edge.implicit) {
    lines.push(
      `proposed by the epistemic reorganizer at cosine ${edge.similarity?.toFixed(3) ?? "?"}`,
      "structural similarity only — the fingerprint excludes confidence, so this is not the graph agreeing with itself",
    );
  }
  if (!edge.mutual) {
    lines.push("only one endpoint holds this edge; the other has not applied it yet");
  }
  return titleEl(lines);
}

function toVisEdge(edge: EdgeState): VisEdge {
  const colour = edge.implicit ? IMPLICIT_EDGE : edge.mutual ? EXPLICIT_EDGE : ONE_SIDED_EDGE;
  return {
    id: edge.key,
    from: edge.from,
    to: edge.to,
    title: edgeTitle(edge),
    label: edge.implicit && edge.similarity !== null ? edge.similarity.toFixed(2) : "",
    // Weight is the engine's own per-kind figure, so a shared card is visibly heavier
    // than a shared IP without a separate colour scheme to learn.
    width: 1 + edge.weight * 3,
    dashes: edge.implicit ? [6, 4] : edge.mutual ? false : [2, 4],
    color: { color: colour, highlight: "#f8fafc", opacity: edge.mutual ? 0.85 : 0.5 },
    font: { color: IMPLICIT_EDGE, size: 10, strokeWidth: 0 },
  };
}

/** Everything that would change a rendered node, joined. Cheaper than a deep compare. */
function nodeSignature(node: NodeState): string {
  return [
    node.entity_type,
    node.confidence.toFixed(3),
    node.needs_review ? 1 : 0,
    node.diagnosing ? 1 : 0,
    node.expected ?? "-",
    node.degree,
    node.diagnoses,
    node.hard_signals.length,
    node.last_cause ?? "-",
  ].join("|");
}

function edgeSignature(edge: EdgeState): string {
  return `${edge.kind}|${edge.weight.toFixed(2)}|${edge.implicit ? 1 : 0}|${edge.mutual ? 1 : 0}|${edge.similarity ?? "-"}`;
}

export interface GraphCanvasProps {
  nodes: Map<string, NodeState>;
  edges: Map<string, EdgeState>;
  flagLine: number;
  ceiling: number;
  selected: string | null;
  onSelect: (id: string | null) => void;
  /** Stop the layout moving. Useful once a graph has settled and is being talked over. */
  frozen: boolean;
}

export function GraphCanvas(props: GraphCanvasProps) {
  const { nodes, edges, flagLine, ceiling, selected, onSelect, frozen } = props;

  const containerRef = useRef<HTMLDivElement | null>(null);
  const networkRef = useRef<Network | null>(null);
  const nodesDsRef = useRef<DataSet<VisNode> | null>(null);
  const edgesDsRef = useRef<DataSet<VisEdge> | null>(null);
  const nodeSigRef = useRef(new Map<string, string>());
  const edgeSigRef = useRef(new Map<string, string>());
  // Read inside the vis callback, which is registered once and must not close over a
  // stale prop.
  const onSelectRef = useRef(onSelect);
  onSelectRef.current = onSelect;

  // Create the network exactly once.
  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;

    const nodesDs = new DataSet<VisNode>([]);
    const edgesDs = new DataSet<VisEdge>([]);
    nodesDsRef.current = nodesDs;
    edgesDsRef.current = edgesDs;

    const network = new Network(
      el,
      { nodes: nodesDs, edges: edgesDs },
      {
        autoResize: true,
        interaction: { hover: true, tooltipDelay: 120, navigationButtons: false },
        physics: {
          solver: "barnesHut",
          barnesHut: {
            gravitationalConstant: -6000,
            centralGravity: 0.25,
            springLength: 110,
            springConstant: 0.05,
            damping: 0.4,
            avoidOverlap: 0.2,
          },
          stabilization: { enabled: true, iterations: 220, fit: true },
        },
        nodes: { shapeProperties: { interpolation: false } },
        edges: { smooth: { enabled: true, type: "dynamic", roundness: 0.4 } },
      },
    );
    networkRef.current = network;

    network.on("selectNode", (params: { nodes: unknown[] }) => {
      const first = params.nodes[0];
      onSelectRef.current(typeof first === "string" ? first : null);
    });
    network.on("deselectNode", () => onSelectRef.current(null));

    return () => {
      network.destroy();
      networkRef.current = null;
      nodesDsRef.current = null;
      edgesDsRef.current = null;
      nodeSigRef.current.clear();
      edgeSigRef.current.clear();
    };
  }, []);

  // Sync nodes. Only changed ids are pushed; an unchanged `update` still triggers a
  // redraw in vis and would nudge the physics for no reason.
  useEffect(() => {
    const ds = nodesDsRef.current;
    if (!ds) return;

    const bandList = bands(flagLine, ceiling);
    const sigs = nodeSigRef.current;
    const updates: VisNode[] = [];
    for (const node of nodes.values()) {
      const sig = nodeSignature(node);
      if (sigs.get(node.id) === sig) continue;
      sigs.set(node.id, sig);
      updates.push(toVisNode(node, bandList, flagLine, ceiling));
    }

    const gone: string[] = [];
    for (const id of sigs.keys()) {
      if (!nodes.has(id)) gone.push(id);
    }
    for (const id of gone) sigs.delete(id);

    // Removed before added, so an id that was pruned and respawned lands cleanly.
    if (gone.length > 0) ds.remove(gone);
    if (updates.length > 0) ds.update(updates);
  }, [nodes, flagLine, ceiling]);

  useEffect(() => {
    const ds = edgesDsRef.current;
    if (!ds) return;

    const sigs = edgeSigRef.current;
    const updates: VisEdge[] = [];
    for (const edge of edges.values()) {
      const sig = edgeSignature(edge);
      if (sigs.get(edge.key) === sig) continue;
      sigs.set(edge.key, sig);
      updates.push(toVisEdge(edge));
    }

    const gone: string[] = [];
    for (const key of sigs.keys()) {
      if (!edges.has(key)) gone.push(key);
    }
    for (const key of gone) sigs.delete(key);

    if (gone.length > 0) ds.remove(gone);
    if (updates.length > 0) ds.update(updates);
  }, [edges]);

  // Selection is driven from both directions: a click on the canvas and a click in the
  // node list have to end up in the same place. `nodes` is a dependency so a node named
  // in the URL-less "selected" state gets selected once it appears, but a no-op is
  // skipped — re-issuing a selection on every event would fight the user's own clicks.
  useEffect(() => {
    const network = networkRef.current;
    if (!network) return;
    const current = network.getSelectedNodes();
    if (selected === null) {
      if (current.length > 0) network.unselectAll();
      return;
    }
    if (current.length === 1 && current[0] === selected) return;
    if (nodesDsRef.current?.get(selected)) network.selectNodes([selected], false);
  }, [selected, nodes]);

  useEffect(() => {
    networkRef.current?.setOptions({ physics: { enabled: !frozen } });
  }, [frozen]);

  return <div className="graph-canvas" ref={containerRef} />;
}
