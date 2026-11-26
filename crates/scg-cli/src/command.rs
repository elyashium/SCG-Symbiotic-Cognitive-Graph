//! Turning a typed line into something to execute.
//!
//! Parsing is separated from execution for one reason: every parse decision here is a
//! pure function over a string, so the whole command surface is tested without starting
//! an engine, opening a socket, or loading a model. What is left in `exec` is the part
//! that genuinely needs a live graph.
//!
//! ## Rules
//!
//! One command per line, verb first. Arguments are whitespace-separated except for the
//! ones that are obviously prose — `ask` and `search` take the rest of the line verbatim,
//! because quoting a question is a tax on every use to buy nothing.
//!
//! Nothing here fails by panicking, and nothing guesses. An unparseable word produces a
//! [`ParseError`] naming what was expected, because a CLI that silently defaults is a CLI
//! that stores a chunk under the wrong entity type and tells you it worked.

use scg_core::{EdgeType, EntityType, HardSignalKind};

/// A parsed line, ready to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Read a file or directory, chunk it, and file the chunks.
    Ingest {
        path: String,
        name: Option<String>,
    },
    /// Ask the agent supervisor. Retrieval, inspection, reasoning, bounded children.
    Ask {
        question: String,
    },
    /// Similarity search only — no model, no reasoning. The retrieval layer on its own.
    Search {
        question: String,
    },
    /// The full trace of the last `ask`.
    Trace,
    /// Documents this session has ingested.
    Docs,
    /// Memory nodes, with their chunk counts.
    Memories,
    /// Nodes, optionally filtered by entity type.
    Nodes {
        entity_type: Option<EntityType>,
    },
    /// One node's snapshot.
    Node {
        id: String,
        audit: bool,
    },
    /// Running agents and the supervisor's counters.
    Agents,
    /// Registry, memory, and agent counters together.
    Stats,
    /// Deliver a hard signal — the topology change the fraud half reacts to.
    Signal {
        id: String,
        kind: HardSignalKind,
    },
    /// Create two nodes and the edge between them.
    Link {
        a: String,
        a_type: EntityType,
        b: String,
        b_type: EntityType,
        kind: EdgeType,
    },
    /// Print observability events as they happen, for a bounded number of seconds.
    Watch {
        secs: u64,
    },
    /// Wait for the graph to stop reacting.
    Settle,
    Help {
        topic: Option<String>,
    },
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    /// The one-line usage for whatever the user was trying to do, when the verb was
    /// recognised. `None` when it was not, because guessing at a misspelling and
    /// printing usage for the wrong command is worse than saying so.
    pub usage: Option<&'static str>,
}

impl ParseError {
    fn new(message: impl Into<String>, usage: Option<&'static str>) -> Self {
        ParseError {
            message: message.into(),
            usage,
        }
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)?;
        if let Some(usage) = self.usage {
            write!(f, "\n  usage: {usage}")?;
        }
        Ok(())
    }
}

const U_INGEST: &str = "ingest <path> [as <name>]";
const U_ASK: &str = "ask <question>";
const U_SEARCH: &str = "search <text>";
const U_NODES: &str = "nodes [user|device|ip|card|transaction|memory]";
const U_NODE: &str = "node <id> [audit]";
const U_SIGNAL: &str = "signal <node-id> [chargeback|manual]";
const U_LINK: &str = "link <a>:<type> <b>:<type> [edge-kind]";
const U_WATCH: &str = "watch [seconds]";

/// Parse one line.
///
/// `Ok(None)` for a line with nothing on it — blank lines and comments are not errors,
/// because a script piped into stdin is a legitimate way to drive this.
pub fn parse(line: &str) -> Result<Option<Command>, ParseError> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }

    // Split once, so the tail stays intact for the commands that take prose.
    let (verb, rest) = match line.split_once(char::is_whitespace) {
        Some((v, r)) => (v, r.trim()),
        None => (line, ""),
    };

    match verb.to_lowercase().as_str() {
        "ingest" | "load" | "add" => parse_ingest(rest),
        "ask" | "?" => require_prose(rest, U_ASK).map(|question| Some(Command::Ask { question })),
        "search" | "find" | "s" => {
            require_prose(rest, U_SEARCH).map(|question| Some(Command::Search { question }))
        }
        "trace" => Ok(Some(Command::Trace)),
        "docs" | "documents" => Ok(Some(Command::Docs)),
        "memories" | "memory" | "mem" => Ok(Some(Command::Memories)),
        "nodes" => parse_nodes(rest),
        "node" => parse_node(rest),
        "agents" => Ok(Some(Command::Agents)),
        "stats" | "status" => Ok(Some(Command::Stats)),
        "signal" => parse_signal(rest),
        "link" => parse_link(rest),
        "watch" => parse_watch(rest),
        "settle" | "quiesce" => Ok(Some(Command::Settle)),
        "help" | "h" => Ok(Some(Command::Help {
            topic: (!rest.is_empty()).then(|| rest.to_lowercase()),
        })),
        "quit" | "exit" | "q" => Ok(Some(Command::Quit)),
        other => Err(ParseError::new(
            format!("unknown command {other:?}; `help` lists what exists"),
            None,
        )),
    }
}

/// The rest of the line, as prose. Rejects empty rather than treating it as a question.
fn require_prose(rest: &str, usage: &'static str) -> Result<String, ParseError> {
    if rest.is_empty() {
        return Err(ParseError::new("nothing was asked", Some(usage)));
    }
    Ok(rest.to_string())
}

fn parse_ingest(rest: &str) -> Result<Option<Command>, ParseError> {
    if rest.is_empty() {
        return Err(ParseError::new("no path given", Some(U_INGEST)));
    }
    // `as` splits a path from a document name, and a path containing the word "as" as a
    // whole component is not something to be clever about: the last one wins, which is
    // the one a user typing `... as name` meant.
    match rest.rsplit_once(" as ") {
        Some((path, name)) => {
            let (path, name) = (path.trim(), name.trim());
            if path.is_empty() || name.is_empty() {
                return Err(ParseError::new(
                    "`as` needs a path before it and a name after it",
                    Some(U_INGEST),
                ));
            }
            Ok(Some(Command::Ingest {
                path: path.to_string(),
                name: Some(name.to_string()),
            }))
        }
        None => Ok(Some(Command::Ingest {
            path: rest.to_string(),
            name: None,
        })),
    }
}

fn parse_nodes(rest: &str) -> Result<Option<Command>, ParseError> {
    if rest.is_empty() {
        return Ok(Some(Command::Nodes { entity_type: None }));
    }
    Ok(Some(Command::Nodes {
        entity_type: Some(entity_type(rest).ok_or_else(|| {
            ParseError::new(format!("{rest:?} is not an entity type"), Some(U_NODES))
        })?),
    }))
}

fn parse_node(rest: &str) -> Result<Option<Command>, ParseError> {
    let mut words = rest.split_whitespace();
    let Some(id) = words.next() else {
        return Err(ParseError::new("no node id given", Some(U_NODE)));
    };
    let mut audit = false;
    for w in words {
        match w.to_lowercase().as_str() {
            "audit" | "-a" | "--audit" => audit = true,
            other => {
                return Err(ParseError::new(
                    format!("{other:?} is not an option here; only `audit` is"),
                    Some(U_NODE),
                ))
            }
        }
    }
    Ok(Some(Command::Node {
        id: id.to_string(),
        audit,
    }))
}

fn parse_signal(rest: &str) -> Result<Option<Command>, ParseError> {
    let mut words = rest.split_whitespace();
    let Some(id) = words.next() else {
        return Err(ParseError::new("no node id given", Some(U_SIGNAL)));
    };
    let kind = match words.next() {
        None => HardSignalKind::Chargeback,
        Some(w) => signal_kind(w).ok_or_else(|| {
            ParseError::new(format!("{w:?} is not a signal kind"), Some(U_SIGNAL))
        })?,
    };
    if let Some(extra) = words.next() {
        return Err(ParseError::new(
            format!("unexpected {extra:?}"),
            Some(U_SIGNAL),
        ));
    }
    Ok(Some(Command::Signal {
        id: id.to_string(),
        kind,
    }))
}

fn parse_link(rest: &str) -> Result<Option<Command>, ParseError> {
    let words: Vec<&str> = rest.split_whitespace().collect();
    if words.len() < 2 {
        return Err(ParseError::new("link needs two endpoints", Some(U_LINK)));
    }
    if words.len() > 3 {
        return Err(ParseError::new(
            format!("unexpected {:?}", words[3]),
            Some(U_LINK),
        ));
    }
    let (a, a_type) = endpoint(words[0])?;
    let (b, b_type) = endpoint(words[1])?;

    let kind = match words.get(2) {
        Some(w) => edge_kind(w)
            .ok_or_else(|| ParseError::new(format!("{w:?} is not an edge kind"), Some(U_LINK)))?,
        // Inferred from the endpoint types, because there is exactly one edge kind that
        // means anything between a user and a device — and getting it wrong silently
        // changes what fan-in counts. `Involved` covers the transaction cases.
        None => match (a_type, b_type) {
            (EntityType::User, EntityType::Device) | (EntityType::Device, EntityType::User) => {
                EdgeType::UsedDevice
            }
            (EntityType::User, EntityType::Ip) | (EntityType::Ip, EntityType::User) => {
                EdgeType::UsedIp
            }
            (EntityType::User, EntityType::Card) | (EntityType::Card, EntityType::User) => {
                EdgeType::UsedCard
            }
            (EntityType::User, EntityType::Transaction)
            | (EntityType::Transaction, EntityType::User) => EdgeType::Initiated,
            (EntityType::Transaction, _) | (_, EntityType::Transaction) => EdgeType::Involved,
            _ => {
                return Err(ParseError::new(
                    format!("no edge kind is implied between {a_type} and {b_type}; name one",),
                    Some(U_LINK),
                ))
            }
        },
    };

    // `Implicit` is the reorganizer's own label and `Related` is the memory index's.
    // Letting a user type either would put a hand-made edge into the audit trail
    // attributed to a mechanism that did not propose it.
    if matches!(kind, EdgeType::Implicit | EdgeType::Related) {
        return Err(ParseError::new(
            format!(
                "{} edges are proposed by the graph itself, not declared; \
                 they would otherwise be attributed to a mechanism that did not make them",
                kind.as_str()
            ),
            Some(U_LINK),
        ));
    }

    Ok(Some(Command::Link {
        a,
        a_type,
        b,
        b_type,
        kind,
    }))
}

/// `id:type`, or a bare id whose prefix names its type.
fn endpoint(word: &str) -> Result<(String, EntityType), ParseError> {
    if let Some((id, t)) = word.rsplit_once(':') {
        let Some(entity) = entity_type(t) else {
            return Err(ParseError::new(
                format!("{t:?} is not an entity type"),
                Some(U_LINK),
            ));
        };
        if id.is_empty() {
            return Err(ParseError::new("an endpoint needs an id", Some(U_LINK)));
        }
        return Ok((id.to_string(), entity));
    }
    // `user-17` is unambiguous and typing `user-17:user` is noise. A bare id with no
    // recognised prefix is an error rather than a `User`, because defaulting here would
    // silently create a node of the wrong type and fan-in would then be read off it.
    let prefix = word.split(['-', '_', '/']).next().unwrap_or(word);
    match entity_type(prefix) {
        Some(t) => Ok((word.to_string(), t)),
        None => Err(ParseError::new(
            format!(
                "{word:?} does not say what it is; write {word}:user, {word}:device, \
                 or name a prefix like `user-17`"
            ),
            Some(U_LINK),
        )),
    }
}

fn parse_watch(rest: &str) -> Result<Option<Command>, ParseError> {
    if rest.is_empty() {
        return Ok(Some(Command::Watch { secs: 10 }));
    }
    match rest.trim().parse::<u64>() {
        // Bounded, because this blocks the prompt: an unbounded watch in a REPL with no
        // signal handling of its own is a hang.
        Ok(secs) => Ok(Some(Command::Watch {
            secs: secs.clamp(1, 600),
        })),
        Err(_) => Err(ParseError::new(
            format!("{rest:?} is not a number of seconds"),
            Some(U_WATCH),
        )),
    }
}

pub fn entity_type(word: &str) -> Option<EntityType> {
    match word.trim().to_lowercase().as_str() {
        "user" | "users" | "u" => Some(EntityType::User),
        "device" | "devices" | "d" => Some(EntityType::Device),
        "ip" | "ips" => Some(EntityType::Ip),
        "card" | "cards" | "c" => Some(EntityType::Card),
        "transaction" | "transactions" | "txn" | "tx" | "t" => Some(EntityType::Transaction),
        "memory" | "memories" | "mem" | "m" => Some(EntityType::Memory),
        _ => None,
    }
}

pub fn edge_kind(word: &str) -> Option<EdgeType> {
    match word.trim().to_lowercase().replace(['-', '_'], "").as_str() {
        "useddevice" | "device" => Some(EdgeType::UsedDevice),
        "usedip" | "ip" => Some(EdgeType::UsedIp),
        "usedcard" | "card" => Some(EdgeType::UsedCard),
        "initiated" => Some(EdgeType::Initiated),
        "involved" => Some(EdgeType::Involved),
        "implicit" => Some(EdgeType::Implicit),
        "related" => Some(EdgeType::Related),
        _ => None,
    }
}

pub fn signal_kind(word: &str) -> Option<HardSignalKind> {
    match word.trim().to_lowercase().replace(['-', '_'], "").as_str() {
        "chargeback" | "cb" => Some(HardSignalKind::Chargeback),
        "manual" | "manualreport" | "report" => Some(HardSignalKind::ManualReport),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(line: &str) -> Command {
        match parse(line) {
            Ok(Some(c)) => c,
            other => panic!("expected a command from {line:?}, got {other:?}"),
        }
    }

    fn err(line: &str) -> ParseError {
        match parse(line) {
            Err(e) => e,
            other => panic!("expected an error from {line:?}, got {other:?}"),
        }
    }

    #[test]
    fn blank_lines_and_comments_are_not_errors() {
        // A script piped into stdin is a supported way to drive this.
        assert_eq!(parse(""), Ok(None));
        assert_eq!(parse("   \t "), Ok(None));
        assert_eq!(parse("# plant the ring"), Ok(None));
    }

    #[test]
    fn a_question_keeps_its_whitespace_and_punctuation() {
        // Requiring quotes around every question would be a tax on the most common
        // command in the shell.
        assert_eq!(
            ok("ask why is user-17 flagged?"),
            Command::Ask {
                question: "why is user-17 flagged?".into()
            }
        );
        assert_eq!(
            ok("search  chargeback   fees  "),
            Command::Search {
                question: "chargeback   fees".into()
            }
        );
    }

    #[test]
    fn an_empty_question_is_refused_rather_than_sent() {
        let e = err("ask");
        assert!(e.message.contains("nothing was asked"));
        assert_eq!(e.usage, Some(U_ASK));
    }

    #[test]
    fn a_path_can_be_renamed_on_the_way_in() {
        assert_eq!(
            ok("ingest docs/refunds.md"),
            Command::Ingest {
                path: "docs/refunds.md".into(),
                name: None
            }
        );
        assert_eq!(
            ok("ingest docs/refunds.md as refunds"),
            Command::Ingest {
                path: "docs/refunds.md".into(),
                name: Some("refunds".into())
            }
        );
    }

    #[test]
    fn a_path_with_spaces_survives_as_long_as_it_is_not_ambiguous() {
        assert_eq!(
            ok("ingest C:/my documents/faq.md"),
            Command::Ingest {
                path: "C:/my documents/faq.md".into(),
                name: None
            }
        );
        // The last ` as ` wins, so a path containing one still renames the way it reads.
        assert_eq!(
            ok("ingest notes as drafts/x.md as x"),
            Command::Ingest {
                path: "notes as drafts/x.md".into(),
                name: Some("x".into())
            }
        );
    }

    #[test]
    fn an_entity_type_filter_is_optional_and_checked() {
        assert_eq!(ok("nodes"), Command::Nodes { entity_type: None });
        assert_eq!(
            ok("nodes memory"),
            Command::Nodes {
                entity_type: Some(EntityType::Memory)
            }
        );
        assert!(err("nodes wombat").message.contains("not an entity type"));
    }

    #[test]
    fn a_node_id_is_required_and_audit_is_the_only_option() {
        assert_eq!(
            ok("node user-17 audit"),
            Command::Node {
                id: "user-17".into(),
                audit: true
            }
        );
        assert!(!matches!(
            ok("node user-17"),
            Command::Node { audit: true, .. }
        ));
        assert!(err("node").message.contains("no node id"));
        assert!(err("node user-17 everything")
            .message
            .contains("not an option"));
    }

    #[test]
    fn a_signal_defaults_to_the_one_the_architecture_is_built_around() {
        // Chargeback is the canonical topology-change trigger; `manual` has to be asked
        // for by name.
        assert_eq!(
            ok("signal txn-4"),
            Command::Signal {
                id: "txn-4".into(),
                kind: HardSignalKind::Chargeback
            }
        );
        assert_eq!(
            ok("signal user-17 manual"),
            Command::Signal {
                id: "user-17".into(),
                kind: HardSignalKind::ManualReport
            }
        );
        assert!(err("signal user-17 maybe")
            .message
            .contains("not a signal kind"));
    }

    #[test]
    fn an_endpoint_says_what_it_is_by_prefix_or_by_suffix() {
        assert_eq!(
            ok("link user-17 device-3"),
            Command::Link {
                a: "user-17".into(),
                a_type: EntityType::User,
                b: "device-3".into(),
                b_type: EntityType::Device,
                kind: EdgeType::UsedDevice,
            }
        );
        assert_eq!(
            ok("link alice:user laptop:device"),
            Command::Link {
                a: "alice".into(),
                a_type: EntityType::User,
                b: "laptop".into(),
                b_type: EntityType::Device,
                kind: EdgeType::UsedDevice,
            }
        );
    }

    #[test]
    fn an_endpoint_that_does_not_say_what_it_is_is_refused_rather_than_assumed() {
        // Defaulting to `User` would create a node of the wrong type, and fan-in — the
        // whole collusion signal — is read off the type.
        let e = err("link alice device-3");
        assert!(
            e.message.contains("does not say what it is"),
            "{}",
            e.message
        );
        assert_eq!(e.usage, Some(U_LINK));
    }

    #[test]
    fn the_edge_kind_is_inferred_only_where_exactly_one_is_meaningful() {
        assert!(matches!(
            ok("link txn-1 device-3"),
            Command::Link {
                kind: EdgeType::Involved,
                ..
            }
        ));
        // Device-to-device implies nothing, so it must be named.
        assert!(err("link device-1 device-2")
            .message
            .contains("no edge kind is implied"));
    }

    #[test]
    fn edges_the_graph_proposes_for_itself_cannot_be_declared_by_hand() {
        // `Implicit` is what the reorganizer calls its own conclusions and `Related` is
        // the memory index's. A hand-made one would be attributed to a mechanism that
        // did not propose it, in the audit trail that is meant to be the evidence.
        for line in ["link user-1 user-2 implicit", "link user-1 user-2 related"] {
            let e = err(line);
            assert!(
                e.message.contains("proposed by the graph itself"),
                "{}",
                e.message
            );
        }
    }

    #[test]
    fn watch_is_bounded_because_it_holds_the_prompt() {
        assert_eq!(ok("watch"), Command::Watch { secs: 10 });
        assert_eq!(ok("watch 30"), Command::Watch { secs: 30 });
        assert_eq!(ok("watch 99999"), Command::Watch { secs: 600 });
        assert_eq!(ok("watch 0"), Command::Watch { secs: 1 });
        assert!(err("watch soon").message.contains("not a number"));
    }

    #[test]
    fn verbs_are_case_insensitive_and_have_the_obvious_short_forms() {
        assert_eq!(ok("QUIT"), Command::Quit);
        assert_eq!(ok("q"), Command::Quit);
        assert_eq!(ok("Stats"), Command::Stats);
        assert!(matches!(ok("? what is a chargeback"), Command::Ask { .. }));
    }

    #[test]
    fn an_unknown_verb_says_so_rather_than_guessing_at_a_near_match() {
        let e = err("ingset docs/faq.md");
        assert!(e.message.contains("unknown command"));
        // No usage line: printing `ingest` usage for a word that might have been
        // anything is worse than saying it was not recognised.
        assert_eq!(e.usage, None);
    }
}
