# Scripts

| script | what it does |
| --- | --- |
| [`fetch-models.sh`](fetch-models.sh) | Downloads a GGUF into `models/` for the `llama` backend. `list` shows the catalogue and what is already local. |
| [`wsl-check.sh`](wsl-check.sh) | WSL: `cargo check --workspace --all-targets`. |
| [`wsl-test.sh`](wsl-test.sh) | WSL: the default workspace test suite. |
| [`wsl-build.sh`](wsl-build.sh) | WSL: release binaries in `$HOME/scg-target/release`. |
| [`wsl-eval.sh`](wsl-eval.sh) | WSL: release `scg-eval`, writing `reports/heldout.{txt,json}`. |
| [`wsl-server.sh`](wsl-server.sh) | WSL: runs the release `scg-server`; arguments are forwarded. |
| [`wsl-check-features.sh`](wsl-check-features.sh) | Checks the optional `api` and `llama` feature builds. |
| [`wsl-check-llama.sh`](wsl-check-llama.sh) | The `llama` feature alone, with `LIBCLANG_PATH` set for `bindgen`. |
| [`wsl-test-features.sh`](wsl-test-features.sh) | Runs the `api` and `llama` test suites. |
| [`wsl-smoke-cli.sh`](wsl-smoke-cli.sh) | Replays the Tier-1 CLI sequence from `BUILD.md`. |
| [`ws-smoke.mjs`](ws-smoke.mjs) | Connects to `/ws`, plants `sharded_ring`, and asserts the control and engine frames. |
| [`dashboard-smoke.mjs`](dashboard-smoke.mjs) | Headless Edge: runs all six live scenarios, checks the household control and malformed review-only path, captures a PNG. |

```bash
chmod +x scripts/fetch-models.sh   # once, if the executable bit did not survive
./scripts/fetch-models.sh list
```

Nothing in the default build needs a model. `cargo build --workspace` compiles without one,
`scg-eval` measures the rule scorer and the stub without one, and the demo scenarios —
including the graceful-degradation one — need no weights at all.

Keep generated reports outside version control (`/reports/` is already ignored) and do not
embed secrets in scripts. `fetch-models.sh` pins repository, filename, and quantisation but
deliberately bakes in **no** expected checksum: it prints the SHA-256 for you to compare
against the model card, records it in a sidecar, and re-verifies on later runs. A hash
written from memory into a script would look like provenance without being it.
