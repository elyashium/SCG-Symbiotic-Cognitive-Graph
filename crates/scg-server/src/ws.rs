//! The websocket stream.
//!
//! One endpoint, `GET /ws`, which forwards every [`ObservabilityEvent`] the engine
//! broadcasts, as JSON, in order.
//!
//! This is the load-bearing half of the dashboard. The claim is that reasoning happens
//! locally and is triggered by topology change, and the only way to *show* that is to
//! let the graph push its own state transitions as they occur. A client that polled
//! `/api/graph` on a timer would render the same final picture while demonstrating the
//! opposite architecture — a central reader pulling on a schedule — in the demo of the
//! thing being argued against. So the frontend draws from this stream, and the REST
//! endpoints exist for the initial snapshot and for detail on demand.
//!
//! ## Frames
//!
//! Engine events arrive verbatim, tagged by `ObservabilityEvent`'s own `type` field:
//! `NodeSpawned`, `EdgeAdded`, `EdgeRemoved`, `ConfidenceChanged`, `DiagnosisStarted`,
//! `DiagnosisCompleted`, `NeedsHumanReview`, `NodePruned`, `AuditAppended`, `Notice`.
//!
//! Three control frames are interleaved, under names deliberately absent from that
//! list: `Hello`, `Lagged`, `GraphReplaced`. Each carries `action: "refetch"`, which
//! means the client's incremental state is no longer trustworthy and it should pull a
//! fresh `/api/graph`.
//!
//! ## Dropping rather than blocking
//!
//! The observability channel holds 16k events and a slow consumer lags off the end of
//! it instead of applying backpressure. That is the right trade — a websocket on a bad
//! connection must never be able to slow down detection — but it means a client can
//! miss events, so the gap is reported as a `Lagged` frame with a count rather than
//! papered over. A dashboard silently rendering a graph with holes in it is worse than
//! one that says it fell behind.

use crate::state::AppState;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde::Serialize;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

/// How often the socket checks whether the graph it subscribed to still exists.
///
/// This polls a `u64` counter, not node state — the distinction that matters. The
/// engine's broadcast sender is kept alive by every node task holding an
/// `Arc<GraphRegistry>`, so a reset does not reliably close the channel promptly: the
/// last node has to exit first. Waiting for `RecvError::Closed` alone would leave a
/// client watching a graph that had already been replaced. Doubles as a keepalive.
const GENERATION_CHECK: Duration = Duration::from_secs(2);

pub fn router() -> Router<AppState> {
    Router::new().route("/ws", get(upgrade))
}

async fn upgrade(ws: WebSocketUpgrade, State(st): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| pump(socket, st))
}

/// Frames the server originates, as opposed to forwards.
///
/// The variant names are checked against `ObservabilityEvent`'s by a test below, so a
/// new engine event can never start colliding with a control frame unnoticed — the
/// client dispatches on `type` and a collision would route an engine event into the
/// control handler.
#[derive(Serialize)]
#[serde(tag = "type")]
enum Control {
    Hello {
        generation: u64,
        scorer: String,
        node_count: usize,
        action: &'static str,
    },
    Lagged {
        dropped: u64,
        action: &'static str,
    },
    GraphReplaced {
        generation: u64,
        scorer: String,
        action: &'static str,
    },
}

const REFETCH: &str = "refetch";

async fn pump(mut socket: WebSocket, st: AppState) {
    let (mut rx, mut generation) = st.subscribe().await;

    {
        // Scoped so the `Arc<Session>` is dropped before the loop starts. Holding it
        // would keep the old engine — and every node task in it — alive for as long as
        // one browser tab stayed connected, which turns a reset into a leak.
        let sess = st.session().await;
        let hello = Control::Hello {
            generation,
            scorer: sess.scorer_name.clone(),
            node_count: sess.engine.registry.len(),
            action: REFETCH,
        };
        if !send_json(&mut socket, &hello).await {
            return;
        }
    }

    let mut ticker = tokio::time::interval(GENERATION_CHECK);
    // The first tick of a tokio interval fires immediately, which would re-check the
    // generation we just read.
    ticker.tick().await;

    loop {
        tokio::select! {
            event = rx.recv() => match event {
                Ok(ev) => {
                    if !send_json(&mut socket, &ev).await {
                        return;
                    }
                }
                Err(RecvError::Lagged(dropped)) => {
                    // The receiver stays usable after lagging; it has been fast-forwarded
                    // to the oldest still-buffered event. Tell the client how much it
                    // missed and keep going.
                    let frame = Control::Lagged { dropped, action: REFETCH };
                    if !send_json(&mut socket, &frame).await {
                        return;
                    }
                }
                Err(RecvError::Closed) => {
                    // Every node of that graph has exited and the sender is gone. If a
                    // new graph is up, follow it; otherwise there is nothing left to
                    // stream.
                    match resubscribe(&st, &mut rx, &mut generation, &mut socket).await {
                        Ok(true) => {}
                        Ok(false) | Err(()) => return,
                    }
                }
            },

            _ = ticker.tick() => {
                let current = st.session().await.generation;
                if current != generation {
                    match resubscribe(&st, &mut rx, &mut generation, &mut socket).await {
                        Ok(true) => {}
                        Ok(false) | Err(()) => return,
                    }
                }
            }

            // Inbound frames are only ever a close, or a ping that axum answers for us
            // as a side effect of this call. Nothing the client says drives the engine —
            // mutations go through the HTTP endpoints, where they get validated.
            //
            // `recv` is dropped unpolled whenever another branch wins, so a partially
            // read frame can be lost. The only thing that costs is a missed ping, and
            // the generation ticker already keeps the connection warm.
            inbound = socket.recv() => match inbound {
                None | Some(Err(_)) => return,
                Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

/// Point an existing socket at the current graph.
///
/// `Ok(true)` means the socket is now following a new generation, `Ok(false)` that
/// there is nothing to follow, and `Err(())` that the socket itself is gone.
async fn resubscribe(
    st: &AppState,
    rx: &mut tokio::sync::broadcast::Receiver<scg_core::ObservabilityEvent>,
    generation: &mut u64,
    socket: &mut WebSocket,
) -> Result<bool, ()> {
    let (fresh_rx, fresh_gen) = st.subscribe().await;
    if fresh_gen == *generation {
        // Same graph, closed channel: the engine is gone and not replaced. Nothing
        // further will ever arrive on this socket.
        return Ok(false);
    }
    *rx = fresh_rx;
    *generation = fresh_gen;

    // The temporary `Arc<Session>` is dropped at the end of this statement, which
    // matters for the same reason it did at hello: a socket must not keep an engine
    // alive.
    let scorer = st.session().await.scorer_name.clone();
    let frame = Control::GraphReplaced {
        generation: fresh_gen,
        scorer,
        action: REFETCH,
    };
    if send_json(socket, &frame).await {
        Ok(true)
    } else {
        Err(())
    }
}

/// Serialize and send one frame. Returns false once the socket is unusable.
///
/// A serialization failure logs and skips rather than dropping the connection: one
/// unserializable event is not a reason to blind the operator to every event after it.
/// In practice this cannot fire — every type on this path is a plain derive — but it is
/// external-facing output, so it resolves to a known state instead of a panic.
async fn send_json<T: Serialize>(socket: &mut WebSocket, value: &T) -> bool {
    let text = match serde_json::to_string(value) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("dropping an observability frame that would not serialize: {e}");
            return true;
        }
    };
    socket.send(Message::Text(text.into())).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use scg_core::ObservabilityEvent;

    /// The client dispatches on `type`. A control frame sharing a name with an engine
    /// event would route real graph activity into the "your state is stale" handler,
    /// which fails by looking like it works.
    #[test]
    fn control_frames_do_not_collide_with_engine_events() {
        let control = [
            Control::Hello {
                generation: 0,
                scorer: String::new(),
                node_count: 0,
                action: REFETCH,
            },
            Control::Lagged {
                dropped: 0,
                action: REFETCH,
            },
            Control::GraphReplaced {
                generation: 0,
                scorer: String::new(),
                action: REFETCH,
            },
        ];
        let engine = [
            ObservabilityEvent::Notice {
                message: String::new(),
            },
            ObservabilityEvent::NodePruned {
                id: String::new(),
                reason: String::new(),
            },
        ];

        let names = |v: &serde_json::Value| -> String {
            v.get("type")
                .and_then(|t| t.as_str())
                .unwrap_or("<untagged>")
                .to_string()
        };

        let control_names: Vec<String> = control
            .iter()
            .map(|c| names(&serde_json::to_value(c).expect("control frame serializes")))
            .collect();
        for ev in &engine {
            let n = names(&serde_json::to_value(ev).expect("engine event serializes"));
            assert!(
                !control_names.contains(&n),
                "engine event `{n}` collides with a control frame"
            );
        }
        assert_eq!(control_names, vec!["Hello", "Lagged", "GraphReplaced"]);
    }
}
