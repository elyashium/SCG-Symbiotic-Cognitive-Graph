# Demo script

1. Start the server and open the dashboard.
2. Ingest a scripted synthetic batch containing normal activity and a planted shared-device/card ring.
3. Apply a chargeback event and show localized confidence changes.
4. Select a flagged node and inspect its audit entries: trigger, neighbour context, scorer output, and confidence transition.
5. Run the malformed-inference scenario and show `NeedsHumanReview` rather than a crash or silent score.
6. Show the held-out evaluation report and state its misses plainly.
