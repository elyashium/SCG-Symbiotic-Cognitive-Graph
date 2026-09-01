import { createRoot } from "react-dom/client";
import App from "./App";
import "./styles.css";

const el = document.getElementById("root");
if (!el) {
  // Same rule as the Rust side: an unexpected state resolves to something explicit, not
  // a stack trace in a console nobody has open.
  document.body.textContent = "index.html is missing #root";
} else {
  // No StrictMode. It double-invokes effects in development, which would open two
  // websockets and create two vis-network instances on the same div — and the second
  // `Hello` frame would trigger a second full `/api/graph` fetch, one round-trip per
  // node. The bugs StrictMode is looking for are handled explicitly instead: every
  // effect here has a teardown, and `useStream` guards against reconnecting after one.
  createRoot(el).render(<App />);
}
