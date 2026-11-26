// HTTP calls into scg-server.
//
// Every one of these is either a snapshot after a control frame told us our incremental
// state went stale, or a direct consequence of a click. None of them is on a timer. That
// is not a performance decision — a dashboard that polled `/api/graph` every second
// would render the same picture while demonstrating a central reader pulling on a
// schedule, in the demo of the argument against exactly that.

import type {
  GraphView,
  AgentAskResponse,
  ExtractKnowledgeActionsResponse,
  KnowledgeActionResponse,
  KnowledgeFactResponse,
  KnowledgeResponse,
  MemoryIngestResponse,
  Health,
  IngestResponse,
  Metrics,
  NodeDetail,
  ResetResponse,
  ScenarioId,
  ScenarioInfo,
  ScenarioOutcome,
  SolveKnowledgeResponse,
} from "./types";

/**
 * A 4xx from the server, carrying the hint it attached.
 *
 * The server goes to some trouble to distinguish a bad scorer spec from an unknown
 * scenario from a generated similarity edge in an ingest body, each with a different fix.
 * Collapsing those back into "request failed" on the client would throw that away.
 */
export class ApiError extends Error {
  readonly status: number;
  readonly hint: string | null;

  constructor(status: number, message: string, hint: string | null) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.hint = hint;
  }

  /** Message and hint on one line, for a status bar. */
  get full(): string {
    return this.hint ? `${this.message} — ${this.hint}` : this.message;
  }
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  let res: Response;
  try {
    res = await fetch(path, init);
  } catch {
    // A network-level failure here means the server is not there. Worth saying
    // plainly rather than as a stack trace, because during a demo it usually means
    // `cargo run -p scg-server` is not running.
    throw new ApiError(
      0,
      `cannot reach the server (${path})`,
      "is `cargo run -p scg-server` running on 127.0.0.1:8080?",
    );
  }

  if (!res.ok) {
    // The error body is the server's `{error, hint}`. If it is not — a proxy 502, say
    // — fall back to the status line rather than crashing on the parse.
    let message = `${res.status} ${res.statusText}`;
    let hint: string | null = null;
    try {
      const body = (await res.json()) as { error?: unknown; hint?: unknown };
      if (typeof body.error === "string") message = body.error;
      if (typeof body.hint === "string") hint = body.hint;
    } catch {
      /* keep the status line */
    }
    throw new ApiError(res.status, message, hint);
  }

  return (await res.json()) as T;
}

const POST_JSON = {
  method: "POST",
  headers: { "content-type": "application/json" },
} as const;

export const getHealth = () => request<Health>("/api/health");
export const getGraph = () => request<GraphView>("/api/graph");
export const getMetrics = () => request<Metrics>("/api/metrics");
export const getScenarios = () => request<ScenarioInfo[]>("/api/scenarios");

export const getNode = (id: string) =>
  request<NodeDetail>(`/api/node/${encodeURIComponent(id)}`);

export const runScenario = (scenario: ScenarioId) =>
  request<ScenarioOutcome>("/api/scenario", {
    ...POST_JSON,
    body: JSON.stringify({ scenario }),
  });

/** `scorer` omitted keeps the backend the server started with. */
export const reset = (scorer?: string) => {
  const q = scorer ? `?scorer=${encodeURIComponent(scorer)}` : "";
  return request<ResetResponse>(`/api/reset${q}`, { method: "POST" });
};

/**
 * Raw pass-through of an `IngestRequest` body.
 *
 * Not validated here. The server rejects generated `Implicit` and `Related` edges with a 400 and an
 * explanation, and duplicating that check in the client would mean the demo of the
 * integrity check never actually reaches the code that enforces it.
 */
export const ingest = (body: unknown) =>
  request<IngestResponse>("/api/ingest", { ...POST_JSON, body: JSON.stringify(body) });

export const ingestMemory = (doc: string, text: string) =>
  request<MemoryIngestResponse>("/api/memory", {
    ...POST_JSON,
    body: JSON.stringify({ doc, text }),
  });

export const askAgent = (goal: string, focus: string[] = []) =>
  request<AgentAskResponse>("/api/agent", {
    ...POST_JSON,
    body: JSON.stringify({ goal, focus }),
  });

export const getKnowledge = () => request<KnowledgeResponse>("/api/knowledge");

export const extractKnowledgeActions = (memory_node: string, chunk_id: string) =>
  request<ExtractKnowledgeActionsResponse>("/api/knowledge/extract", {
    ...POST_JSON,
    body: JSON.stringify({ memory_node, chunk_id }),
  });

export const addKnowledgeFact = (body: {
  memory_node: string;
  chunk_id: string;
  subject: string;
  predicate: string;
  object: string;
  quote: string;
}) =>
  request<KnowledgeFactResponse>("/api/knowledge/facts", {
    ...POST_JSON,
    body: JSON.stringify(body),
  });

export const solveKnowledge = () =>
  request<SolveKnowledgeResponse>("/api/knowledge/solve", {
    ...POST_JSON,
    body: "{}",
  });

export const approveKnowledgeAction = (id: string) =>
  request<KnowledgeActionResponse>(
    `/api/knowledge/actions/${encodeURIComponent(id)}/approve`,
    { ...POST_JSON, body: "{}" },
  );

export const simulateKnowledgeAction = (id: string) =>
  request<KnowledgeActionResponse>(
    `/api/knowledge/actions/${encodeURIComponent(id)}/simulate`,
    { ...POST_JSON, body: "{}" },
  );
