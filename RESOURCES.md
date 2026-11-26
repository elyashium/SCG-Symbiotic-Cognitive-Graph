# SCG Resources

## Knowledge

- [SCG project atlas](reference/project-atlas.html), [architecture](docs/architecture.md), and [implementation status](docs/implementation-status.md)
  Starting map and repository design intent. Resolve claims against source and executed checks; status prose is stale about compilation. Use for every project-specific lesson.
- [The Rust Book: message passing](https://doc.rust-lang.org/book/ch16-02-message-passing.html)
  Official foundation for ownership transfer through channels. Use before reading the node mailbox and registry.
- [Tokio tutorial: channels](https://tokio.rs/tokio/tutorial/channels)
  Official async channel and request/reply examples. Primary reading for lesson 0001; explains the pattern behind `mpsc` and `oneshot`.
- [W3C: RDF 1.1 Concepts and Abstract Syntax](https://www.w3.org/TR/rdf11-concepts/)
  Standard for triples and graph terms. Use to reason about typed claims and identity; SCG is not currently an RDF implementation.
- [Lewis et al.: Retrieval-Augmented Generation](https://arxiv.org/abs/2005.11401)
  Primary research distinguishing retrieved external memory from model parameters. Use for memory and retrieval lessons; does not validate SCG's implementation.
- [Edge et al.: From Local to Global, Graph RAG](https://arxiv.org/abs/2404.16130)
  Primary research on graph-supported query-focused summarization. Use to compare extracted semantic graphs and community summaries with SCG's content-similarity graph.
- [Yao et al.: ReAct](https://arxiv.org/abs/2210.03629)
  Primary research on interleaving reasoning and environment actions. Use to design action loops; SCG agents currently lack a tool-execution path.
- [Shinn et al.: Reflexion](https://arxiv.org/abs/2303.11366)
  Primary research on feedback retained as language memory. Use to distinguish memory-based improvement from updating model weights.
- [Wang et al.: A Comprehensive Survey of Continual Learning](https://arxiv.org/abs/2302.00487)
  Research overview of learning over time and catastrophic forgetting. Use when the mission reaches parameter updates and regression evaluation.
- [PostgreSQL: Write-Ahead Logging](https://www.postgresql.org/docs/current/wal-intro.html)
  Official explanation of durable logging before data changes. Use as a durability foundation, not a prescription to implement a new database.
- [scikit-learn: common pitfalls](https://scikit-learn.org/stable/common_pitfalls.html)
  Official guidance on data leakage and separating fitting from evaluation. Use alongside SCG's cohort-level tuning/held-out split.

## Wisdom (Communities)

- [Rust users forum](https://users.rust-lang.org/)
  Practitioner discussion for ownership, async, and concurrency. Bring one small reproducible event-handling example rather than the whole vision.
- [Neo4j Graph + AI community](https://community.neo4j.com/c/ai-ml-nlp/23)
  Practitioner feedback on graph modeling and retrieval. Bring a proposed schema and a question set; discussion is not evidence of measured performance.

## Gaps

- No user-selected first action task or domain-specific ground-truth dataset yet.
- No measured SCG retrieval benchmark, action benchmark, longitudinal learning benchmark, or comparison to a simpler architecture in this teaching session.
- Hardware-level processing-in-memory, graph neural networks, causal reasoning, and distributed recovery need dedicated primary-source research before their detailed lessons. They are mapped in the curriculum, not taught as established SCG capabilities.

External sources checked 2026-10-13. Community participation is optional; no messages were sent.
