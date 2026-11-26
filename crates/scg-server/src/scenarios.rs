//! Demonstration graphs.
//!
//! These are for the dashboard, and they are **not** where any number comes from.
//! Every measured figure in this project is produced by `scg-eval` against a seeded
//! synthetic dataset and a held-out split. What lives here is small, hand-built, and
//! sized to fit on a screen — six to ten nodes, so the whole causal chain is visible
//! while it happens. Confusing the two would be the easiest way to end up quoting a
//! demo as a result, so they are deliberately in different crates with different
//! entry points, and each scenario carries its own `expect` line saying what it is
//! supposed to show.
//!
//! They are also inputs only. Each one is a list of entities, edges, and chargebacks
//! — the same three things an HTTP client can submit through `/api/ingest`. Nothing
//! here executes, probes, or simulates an attack against anything; a scenario is a
//! labelled fixture describing a fraud pattern that already happened, which is what a
//! defensive detector needs to be pointed at.
//!
//! ## Why the pairs matter
//!
//! [`Scenario::ShardedRing`] and [`Scenario::SharedTablet`] have nearly identical
//! topology: several users on one device, one chargeback among them. The first should
//! escalate and the second should not, and the only thing separating them is the
//! evidence pattern and the edge classes involved. A demo that showed only the ring
//! would prove nothing — any detector that flags shared infrastructure catches it,
//! and then flags every family in the country too. Showing the pair is the point.

use scg_core::{EdgeType, EntityType, Graph, HardSignalKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    /// Four accounts, one device, one card, one chargeback. The pattern the system
    /// is for.
    ShardedRing,
    /// A household: three accounts on one tablet, separate cards, one genuine
    /// dispute. Topologically similar to the ring; must not escalate.
    SharedTablet,
    /// Thirty accounts behind one café IP, two disputes. The classic false-positive
    /// generator for graph detectors, and the reason `UsedIp` is weighted at 0.35.
    CafeWifi,
    /// A ring with no chargeback anywhere. Bounded by the corroboration ceiling to
    /// at most `UNCORROBORATED_CEILING`, so it should sit visibly below the flag
    /// line — the recall this design gives up on purpose.
    DarkRing,
    /// Two rings that share no observed edge but behave identically. Only the
    /// epistemic reorganizer connects them, and it does so by proposing an edge to
    /// both endpoints rather than by editing either.
    TwinRings,
    /// The graceful-degradation path. Runs the same ring as `ShardedRing`, against
    /// a model backend whose every reply is unusable. Handled by the caller, which
    /// swaps the scorer; the graph itself is identical, which is the comparison.
    MalformedInput,
}

impl Scenario {
    pub fn as_str(self) -> &'static str {
        match self {
            Scenario::ShardedRing => "sharded_ring",
            Scenario::SharedTablet => "shared_tablet",
            Scenario::CafeWifi => "cafe_wifi",
            Scenario::DarkRing => "dark_ring",
            Scenario::TwinRings => "twin_rings",
            Scenario::MalformedInput => "malformed_input",
        }
    }

    pub const ALL: [Scenario; 6] = [
        Scenario::ShardedRing,
        Scenario::SharedTablet,
        Scenario::CafeWifi,
        Scenario::DarkRing,
        Scenario::TwinRings,
        Scenario::MalformedInput,
    ];

    /// One line for the UI button.
    pub fn title(self) -> &'static str {
        match self {
            Scenario::ShardedRing => "Sharded ring",
            Scenario::SharedTablet => "Shared tablet (household)",
            Scenario::CafeWifi => "Café wifi (30 accounts, 1 IP)",
            Scenario::DarkRing => "Ring with no chargeback",
            Scenario::TwinRings => "Twin rings (no shared edge)",
            Scenario::MalformedInput => "Model returns garbage",
        }
    }

    /// What the operator should watch for. Shown next to the button, so the demo
    /// makes a claim *before* the result appears rather than narrating whatever
    /// happens after.
    pub fn expect(self) -> &'static str {
        match self {
            Scenario::ShardedRing => {
                "The card is shared by four accounts and one has a chargeback. \
                 Expect the card and all four accounts to escalate above the flag line, \
                 with the chargeback reachable within three hops of each."
            }
            Scenario::SharedTablet => {
                "Three accounts share a tablet, each with its own card, one has a \
                 genuine dispute. Expect that account to cross the line, while the \
                 tablet, separate cards, and other accounts stay below it. The scenario \
                 should show one localized false alarm rather than suspicion spreading \
                 across a household."
            }
            Scenario::CafeWifi => {
                "Thirty unrelated accounts on one IP, two disputes. Expect the IP to \
                 stay low. Fan-in suspicion is band-limited on purpose — a monotone \
                 curve would make this the single largest source of false positives."
            }
            Scenario::DarkRing => {
                "Same shape as the sharded ring, no chargeback anywhere. Expect every \
                 node to stall below the uncorroborated ceiling (0.45) and never reach \
                 the flag line. This is recall traded for precision, visibly."
            }
            Scenario::TwinRings => {
                "Two rings with no observed edge between them. Expect implicit edges \
                 proposed by the reorganizer after its next sweep — dashed in the graph \
                 — created by sending both endpoints an event, never by editing a node."
            }
            Scenario::MalformedInput => {
                "The sharded ring again, with a model backend whose every reply is \
                 unparseable. Expect zero scores, zero panics, and every affected node \
                 marked NEEDS REVIEW with the parse failure recorded in its audit log."
            }
        }
    }

    /// The scorer this scenario needs, if it needs a specific one.
    ///
    /// Only the degradation scenario does. Everything else runs on whatever backend
    /// the server was started with, which is what makes the comparison between a
    /// scenario under `rules` and the same scenario under `llama:` meaningful.
    pub fn required_scorer(self) -> Option<&'static str> {
        match self {
            Scenario::MalformedInput => Some("malformed"),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Scenario::ALL
            .into_iter()
            .find(|sc| sc.as_str() == s.trim().to_ascii_lowercase())
    }
}

/// What a scenario put into the graph.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Planted {
    pub nodes: usize,
    pub edges: usize,
    pub signals: usize,
    /// Ids the scenario considers genuinely fraudulent, for the UI to mark.
    ///
    /// A label, not a hint: it is never sent into the graph, and no node can read
    /// it. It exists so the dashboard can show whether the system agreed, which is
    /// only interesting because the system was not told.
    pub expected_flagged: Vec<String>,
    /// Ids that look structurally similar but are legitimate.
    pub expected_clean: Vec<String>,
}

/// Ingest a scenario through the public `Graph` API.
///
/// Every call here is `link` or `hard_signal` — the same two operations an HTTP
/// client gets. There is no privileged path: the server cannot set a confidence, and
/// a scenario that needed to would be evidence that the demo was staged.
pub fn plant(graph: &Graph, scenario: Scenario) -> Planted {
    match scenario {
        // The degradation demo is the ring, unchanged. The only difference is the
        // scorer behind it, which the caller has already swapped.
        Scenario::ShardedRing | Scenario::MalformedInput => ring(graph, "r1", 4, true),
        Scenario::DarkRing => ring(graph, "d1", 4, false),
        Scenario::SharedTablet => household(graph),
        Scenario::CafeWifi => cafe(graph, 30),
        Scenario::TwinRings => {
            let mut a = ring(graph, "t1", 4, true);
            let b = ring(graph, "t2", 4, true);
            a.nodes += b.nodes;
            a.edges += b.edges;
            a.signals += b.signals;
            a.expected_flagged.extend(b.expected_flagged);
            a.expected_clean.extend(b.expected_clean);
            a
        }
    }
}

/// `members` accounts sharing one device *and* one card.
///
/// Both edge classes, because that is what makes it a ring rather than a household:
/// people share hardware all the time and cards almost never. With `chargeback`,
/// exactly one member disputes — the minimum evidence the corroboration bound needs,
/// which is also the realistic amount.
fn ring(graph: &Graph, tag: &str, members: usize, chargeback: bool) -> Planted {
    let mut p = Planted::default();
    let device = format!("dev-{tag}");
    let card = format!("card-{tag}");

    for i in 0..members {
        let user = format!("u-{tag}-{i}");
        if graph.link(
            &user,
            EntityType::User,
            &device,
            EntityType::Device,
            EdgeType::UsedDevice,
        ) {
            p.edges += 1;
        }
        if graph.link(
            &user,
            EntityType::User,
            &card,
            EntityType::Card,
            EdgeType::UsedCard,
        ) {
            p.edges += 1;
        }
        p.expected_flagged.push(user);
    }
    p.expected_flagged.push(device);
    p.expected_flagged.push(card.clone());
    p.nodes = members + 2;

    if chargeback {
        let victim = format!("u-{tag}-0");
        if graph.hard_signal(&victim, HardSignalKind::Chargeback) {
            p.signals += 1;
        }
    }
    p
}

/// Three accounts on one tablet, each with their own card, one real dispute.
///
/// The separate cards are the whole distinction. A detector that keys on "shared
/// device + a chargeback nearby" flags this, and flagging households is worse than
/// missing rings.
fn household(graph: &Graph) -> Planted {
    let mut p = Planted::default();
    let tablet = "dev-family-tablet";

    for i in 0..3 {
        let user = format!("u-family-{i}");
        let card = format!("card-family-{i}");
        if graph.link(
            &user,
            EntityType::User,
            tablet,
            EntityType::Device,
            EdgeType::UsedDevice,
        ) {
            p.edges += 1;
        }
        if graph.link(
            &user,
            EntityType::User,
            &card,
            EntityType::Card,
            EdgeType::UsedCard,
        ) {
            p.edges += 1;
        }
        p.expected_clean.push(user);
        p.expected_clean.push(card);
    }
    p.expected_clean.push(tablet.to_string());
    p.nodes = 3 + 3 + 1;

    // A genuine dispute. Not omitted to make the scenario easier: an innocent
    // group with no chargeback anywhere is trivially clean, and a precision figure
    // measured against that population would be measuring nothing.
    if graph.hard_signal("u-family-1", HardSignalKind::Chargeback) {
        p.signals += 1;
    }
    p
}

/// `n` unrelated accounts behind one IP, with two disputes among them.
///
/// Separate devices and separate cards: the only thing these accounts share is the
/// NAT, which is true of every café, office, and mobile carrier.
fn cafe(graph: &Graph, n: usize) -> Planted {
    let mut p = Planted::default();
    let ip = "ip-cafe-203-0-113-7";

    for i in 0..n {
        let user = format!("u-cafe-{i}");
        let device = format!("dev-cafe-{i}");
        let card = format!("card-cafe-{i}");
        if graph.link(
            &user,
            EntityType::User,
            ip,
            EntityType::Ip,
            EdgeType::UsedIp,
        ) {
            p.edges += 1;
        }
        if graph.link(
            &user,
            EntityType::User,
            &device,
            EntityType::Device,
            EdgeType::UsedDevice,
        ) {
            p.edges += 1;
        }
        if graph.link(
            &user,
            EntityType::User,
            &card,
            EntityType::Card,
            EdgeType::UsedCard,
        ) {
            p.edges += 1;
        }
        p.expected_clean.push(user);
    }
    p.expected_clean.push(ip.to_string());
    p.nodes = n * 3 + 1;

    for i in [3usize, 17] {
        if i < n && graph.hard_signal(&format!("u-cafe-{i}"), HardSignalKind::Chargeback) {
            p.signals += 1;
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_scenario_round_trips_through_its_wire_name() {
        for s in Scenario::ALL {
            assert_eq!(Scenario::parse(s.as_str()), Some(s), "{}", s.as_str());
        }
        assert_eq!(Scenario::parse("SHARDED_RING"), Some(Scenario::ShardedRing));
        assert_eq!(Scenario::parse("nope"), None);
    }

    #[test]
    fn only_the_degradation_scenario_pins_a_backend() {
        // If this ever grows, the dashboard has silently stopped comparing
        // scenarios on equal footing.
        let pinned: Vec<_> = Scenario::ALL
            .into_iter()
            .filter(|s| s.required_scorer().is_some())
            .collect();
        assert_eq!(pinned, vec![Scenario::MalformedInput]);
    }

    #[test]
    fn every_scenario_states_what_it_expects() {
        for s in Scenario::ALL {
            assert!(s.expect().len() > 60, "{} has no claim", s.as_str());
            assert!(!s.title().is_empty());
        }
    }
}
