# Local models

GGUF weights live here. They are Git-ignored (`/models/*.gguf`) because they are large and
environment-specific, and nothing in the default build needs one.

```bash
./scripts/fetch-models.sh list     # catalogue, and what is already here
./scripts/fetch-models.sh          # the default model
./scripts/fetch-models.sh small    # a smaller one
```

The script writes a `<file>.gguf.sha256` sidecar next to each download and re-verifies it on
later runs, so a truncated or half-overwritten file is caught here rather than showing up as
bad scores in a report. It also checks the downloaded bytes actually begin with the GGUF
magic number, which is what catches a 404 or a login page saved under a `.gguf` name.

Then, noting the feature flag — it needs CMake and a C++ toolchain:

```bash
cargo run --release -p scg-eval --features llama -- --scorer 'llama:models/<file>.gguf#chatml'
```

**There is no embedding model to download.** The structural fingerprint the epistemic
reorganizer indexes is 22 floats computed in-process from a node's own topology
(`scg_core::structural_embedding`): a one-hot entity type, a normalised edge-kind
histogram, degree, the shared-infrastructure ratio, hard-signal count, four fan-in terms,
implicit-edge count, age, and mean edge weight. **Confidence is not one of the inputs** —
deliberately, so two nodes looking alike can never be an artefact of the graph already
believing the same thing about them. No sentence-transformer is involved.

Do not place credentials or API keys in this directory.
