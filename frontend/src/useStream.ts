// The websocket connection.
//
// One socket, opened once, reconnecting with backoff when it drops. Frames arrive as
// JSON and are dispatched on `type` — engine events go to the reducer, the three control
// frames mean "your incremental state is stale, refetch".
//
// The hook deliberately does not own the graph state. It owns the socket and hands
// frames to callbacks the caller supplies, because the caller also owns the snapshot
// fetch, and the ordering between "apply this frame" and "replace everything from a
// snapshot" has to be decided in one place or the two race.

import { useCallback, useEffect, useRef, useState } from "react";
import type { ControlFrame, EngineEvent, Frame } from "./types";
import { isControl } from "./types";

export type ConnectionState = "connecting" | "open" | "closed";

/** Backoff schedule in ms. Caps rather than growing without bound. */
const BACKOFF = [250, 500, 1000, 2000, 4000, 8000];

export interface StreamHandlers {
  onEvent: (ev: EngineEvent) => void;
  onControl: (frame: ControlFrame) => void;
  /** A frame that did not parse, or a type this client does not know. */
  onUnknown: (raw: string, reason: string) => void;
}

export interface Stream {
  state: ConnectionState;
  /** Frames received since the page loaded, control frames included. */
  received: number;
  /** Reconnect attempts since the last successful open. */
  attempts: number;
}

/**
 * Same-origin `/ws`, so the vite proxy and a built bundle served by anything both work
 * without a configured host. `wss` when the page is https, which costs one line and
 * removes a class of mixed-content failure that is confusing to debug.
 */
function socketUrl(): string {
  const scheme = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${scheme}//${window.location.host}/ws`;
}

export function useStream(handlers: StreamHandlers): Stream {
  const [state, setState] = useState<ConnectionState>("connecting");
  const [received, setReceived] = useState(0);
  const [attempts, setAttempts] = useState(0);

  // Handlers change every render; the socket must not. Kept in a ref and read at
  // dispatch time so a re-render never tears down a working connection.
  const handlersRef = useRef(handlers);
  handlersRef.current = handlers;

  const socketRef = useRef<WebSocket | null>(null);
  const timerRef = useRef<number | null>(null);
  const attemptRef = useRef(0);
  // Set on unmount. Without it, a close that happens during teardown schedules a
  // reconnect into a component that is gone.
  const stoppedRef = useRef(false);

  const dispatch = useCallback((raw: string) => {
    let frame: Frame;
    try {
      frame = JSON.parse(raw) as Frame;
    } catch (e) {
      handlersRef.current.onUnknown(raw, e instanceof Error ? e.message : "unparseable");
      return;
    }
    if (typeof frame?.type !== "string") {
      handlersRef.current.onUnknown(raw, "frame has no `type`");
      return;
    }
    setReceived((n) => n + 1);
    if (isControl(frame)) {
      handlersRef.current.onControl(frame);
    } else {
      handlersRef.current.onEvent(frame);
    }
  }, []);

  useEffect(() => {
    stoppedRef.current = false;

    const connect = () => {
      if (stoppedRef.current) return;
      setState("connecting");

      const ws = new WebSocket(socketUrl());
      socketRef.current = ws;

      ws.onopen = () => {
        attemptRef.current = 0;
        setAttempts(0);
        setState("open");
      };

      ws.onmessage = (msg) => {
        if (typeof msg.data === "string") {
          dispatch(msg.data);
        } else {
          // The server only ever sends text. A binary frame means something else is
          // answering on this path, which is worth surfacing rather than ignoring.
          handlersRef.current.onUnknown("<binary>", "unexpected binary frame");
        }
      };

      // `onclose` fires after `onerror`, so reconnecting from here alone avoids
      // scheduling two attempts for one failure.
      ws.onclose = () => {
        socketRef.current = null;
        if (stoppedRef.current) return;
        setState("closed");
        const i = Math.min(attemptRef.current, BACKOFF.length - 1);
        const delay = BACKOFF[i] ?? 8000;
        attemptRef.current += 1;
        setAttempts(attemptRef.current);
        timerRef.current = window.setTimeout(connect, delay);
      };
    };

    connect();

    return () => {
      stoppedRef.current = true;
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
      const ws = socketRef.current;
      socketRef.current = null;
      if (ws) {
        // Clear the handler first: closing triggers `onclose`, and a reconnect
        // scheduled during teardown would outlive the component.
        ws.onclose = null;
        ws.close();
      }
    };
  }, [dispatch]);

  return { state, received, attempts };
}
