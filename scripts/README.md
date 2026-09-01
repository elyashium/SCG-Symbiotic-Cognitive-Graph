# Scripts

| script | what it does |
| --- | --- |
| [`fetch-models.sh`](fetch-models.sh) | Downloads a GGUF into `models/` for the `llama` backend. `list` shows the catalogue and what is already local. |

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
