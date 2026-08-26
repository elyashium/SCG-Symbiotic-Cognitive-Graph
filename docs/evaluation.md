# Evaluation protocol

1. Generate labelled synthetic entities and transactions with a recorded seed.
2. Partition planted rings before tuning. Approximately 20% are held out.
3. Select score thresholds using only the tuning split.
4. Run the unchanged graph and harness over the held-out split.
5. Report precision, recall, F1, false-positive rate, latency, diagnosis-cap hits, and explicit misses.

The negative set must include plausible coincidence: public Wi-Fi, family card/device sharing, and shared-office infrastructure. A result is not acceptable if it is based on a hand-selected ring.

Any comparison between an in-process model and an API model must use the same dataset, split, scoring context, and metric calculation.
