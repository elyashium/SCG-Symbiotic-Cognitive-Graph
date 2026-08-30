import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// The dev server proxies to scg-server rather than the frontend talking to
// http://127.0.0.1:8080 directly. Two reasons, both about not lying in the demo:
//
//  1. The page and the API share an origin, so CORS is not in the loop. The
//     server's permissive `CorsLayer` exists for people who open the built
//     bundle from a file:// URL or another port; it should not be load-bearing
//     for the normal path.
//  2. `/ws` proxies too (`ws: true`). Without that the websocket would need an
//     absolute URL with a hardcoded port, and the one connection the whole
//     architecture depends on would be the one thing configured by hand.
//
// `SCG_SERVER` overrides the target for a server on another port.
const target = process.env.SCG_SERVER ?? "http://127.0.0.1:8080";

export default defineConfig({
  plugins: [react()],
  server: {
    port: 5173,
    strictPort: true,
    proxy: {
      "/api": { target, changeOrigin: true },
      "/ws": { target, ws: true, changeOrigin: true },
    },
  },
  build: {
    outDir: "dist",
    sourcemap: true,
  },
});
