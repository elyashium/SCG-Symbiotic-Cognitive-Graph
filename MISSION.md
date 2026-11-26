# Mission: Build an actionable, self-learning cognitive graph

## Why
I want to keep developing SCG into a system that brings memory and compute together: knowledge should be available to local reasoning, support useful actions, and improve through verified outcomes. Learning should help me understand this repository deeply enough to make and evaluate its architectural decisions myself.

## Success looks like
- Trace an event and a document question through the actual Rust code, explaining who owns state and who may change it.
- Distinguish graph reorganization, retrieved memory, feedback-driven improvement, and model training.
- Design one durable observe–remember–reason–act–verify–update loop with evidence, explicit action permissions, and measurable success.
- Compare SCG against simpler baselines and explain where its added complexity earns its place.

## Constraints
- Use the current project as the teaching workspace; teach in short lessons with immediate practice.
- Separate inspected code, executed checks, research results, and proposed extensions.
- User is familiar with machine learning and a Rust beginner; teach Rust through this repository.
- User delegated selection of real tasks. Start with repository maintenance; retain the existing fraud detector as a separate regression workload.
- Available hardware and time budget are not yet established.

## Out of scope
- No adjacent learning topic has been excluded by the user.
- This teaching request does not itself authorize changing the engine or deploying an action system.
