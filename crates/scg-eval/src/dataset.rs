//! Synthetic dataset generator.
//!
//! Every number SCG reports comes from data generated here, so the generator's
//! job is to be *hard*, not flattering. Three choices matter more than the rest:
//!
//! 1. **Innocent overlaps get chargebacks too.** A family sharing one device and
//!    one card, where one member genuinely disputes a charge, is structurally
//!    indistinguishable from a two-instrument collusion ring — same fan-in, same
//!    multi-kind overlap, and now hard evidence in range. If innocent groups were
//!    always clean, the corroboration bound would clear every false positive for
//!    free and the reported precision would be meaningless. See
//!    [`GenConfig::innocent_chargeback_rate`].
//!
//! 2. **Ring sizes and innocent group sizes overlap deliberately.** Rings are
//!    3–6 users; families are 3–5. Nothing can be separated on size alone.
//!
//! 3. **Two ring kinds are near-undetectable by construction and are still
//!    planted.** `NoSharedInfra` leaves no trace in a graph of shared
//!    infrastructure, and `SharedIpOnly` sits behind a scorer term that
//!    deliberately discounts IP overlap. Both drag recall down, both are reported
//!    by kind, and neither is quietly dropped from the dataset.
//!
//! The generator is seeded (`ChaCha8Rng`), so a reported figure is re-runnable
//! from its seed on any platform.

use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use scg_core::{EdgeType, EntityType, HardSignalKind, NodeId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// How a planted ring shares infrastructure. The whole point of enumerating
/// these is that recall is reported *per kind* — an aggregate recall number hides
/// which shapes the detector actually finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RingKind {
    /// Several accounts on one phone. The canonical case.
    SharedDevice,
    /// Several accounts on one card. Rarer, and the strongest signal there is.
    SharedCard,
    /// Several accounts behind one IP and nothing else. Deliberately hard: the
    /// scorer discounts IP overlap because cafés and carrier NAT produce it by
    /// the thousand, so this kind is expected to score poorly. That is a tradeoff
    /// with a number attached rather than an oversight.
    SharedIpOnly,
    /// One device *and* one card. Strongest structural signature, and the exact
    /// shape a family also has.
    DeviceAndCard,
    /// Correlated only by timing and amount. This graph encodes shared
    /// infrastructure, not temporal correlation, so these rings are invisible to
    /// it by construction. Planted anyway, and reported as a blind spot.
    NoSharedInfra,
}

impl RingKind {
    pub const ALL: [RingKind; 5] = [
        RingKind::SharedDevice,
        RingKind::SharedCard,
        RingKind::SharedIpOnly,
        RingKind::DeviceAndCard,
        RingKind::NoSharedInfra,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RingKind::SharedDevice => "SharedDevice",
            RingKind::SharedCard => "SharedCard",
            RingKind::SharedIpOnly => "SharedIpOnly",
            RingKind::DeviceAndCard => "DeviceAndCard",
            RingKind::NoSharedInfra => "NoSharedInfra",
        }
    }

    /// Does this kind leave any trace in a shared-infrastructure graph?
    ///
    /// False for `NoSharedInfra`, which is why its recall is reported separately
    /// instead of being averaged into a headline number it cannot contribute to.
    pub fn is_structurally_visible(self) -> bool {
        !matches!(self, RingKind::NoSharedInfra)
    }
}

impl std::fmt::Display for RingKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A legitimate group that shares infrastructure. These are the false positives
/// the system has to *not* produce, and they are the reason precision is worth
/// measuring at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum InnocentKind {
    /// Café or carrier NAT: tens of unrelated users on one IP. The largest
    /// fan-in in the dataset, by design — a monotonic fan-in term makes this the
    /// top false positive.
    PublicWifi,
    /// A household: one tablet, one card, three to five people. Structurally
    /// identical to a `DeviceAndCard` ring.
    Family,
    /// One office: shared desktop and shared IP, eight to fifteen people.
    SharedOffice,
}

impl InnocentKind {
    pub const ALL: [InnocentKind; 3] = [
        InnocentKind::PublicWifi,
        InnocentKind::Family,
        InnocentKind::SharedOffice,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            InnocentKind::PublicWifi => "PublicWifi",
            InnocentKind::Family => "Family",
            InnocentKind::SharedOffice => "SharedOffice",
        }
    }
}

impl std::fmt::Display for InnocentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One ingest instruction. Deliberately just the two operations the graph's
/// public surface exposes, so the harness cannot accidentally reach past the
/// ingest API to set up state a real deployment could not.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Record {
    Link {
        a: NodeId,
        a_type: EntityType,
        b: NodeId,
        b_type: EntityType,
        kind: EdgeType,
    },
    HardSignal {
        node: NodeId,
        kind: HardSignalKind,
    },
}

/// Ground truth for one planted ring.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ring {
    pub id: String,
    pub kind: RingKind,
    pub users: Vec<NodeId>,
    /// Infrastructure created exclusively for this ring and shared by its members.
    pub shared_infra: Vec<NodeId>,
    /// Every node planted as part of the ring, transactions included. This is the
    /// label set for node-level metrics.
    pub members: BTreeSet<NodeId>,
    /// Did any member end up with a chargeback? A ring with no hard evidence
    /// anywhere in range cannot cross the flag line — see
    /// `scg_core::UNCORROBORATED_CEILING` — so recall is reported both over all
    /// rings and over the rings that had any evidence to work from.
    pub has_hard_evidence: bool,
}

impl Ring {
    /// The set ring-level matching is scored against: the accounts and the
    /// instruments, not the individual payments.
    ///
    /// Transactions are excluded on purpose. A transaction is an event, not an
    /// actor — the actionable output of a ring detector is "freeze these accounts
    /// and this card", and including dozens of low-scoring payment nodes in the
    /// truth set would depress Jaccard for reasons that have nothing to do with
    /// whether the ring was found.
    pub fn core(&self) -> BTreeSet<NodeId> {
        self.users
            .iter()
            .chain(self.shared_infra.iter())
            .cloned()
            .collect()
    }
}

/// Ground truth for one planted innocent group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InnocentGroup {
    pub id: String,
    pub kind: InnocentKind,
    pub users: Vec<NodeId>,
    pub shared_infra: Vec<NodeId>,
    pub members: BTreeSet<NodeId>,
    /// True when a member has a genuine dispute. These are the hard false
    /// positives: real evidence next to real shared infrastructure, and still
    /// nobody should be flagged as a ring.
    pub has_hard_evidence: bool,
}

impl InnocentGroup {
    pub fn core(&self) -> BTreeSet<NodeId> {
        self.users
            .iter()
            .chain(self.shared_infra.iter())
            .cloned()
            .collect()
    }
}

/// A self-contained population: a few rings, a few innocent groups, and
/// unaffiliated background traffic. No edges cross cohort boundaries, which is
/// what makes splitting on cohorts a genuine held-out split — see
/// [`Dataset::split`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cohort {
    pub index: usize,
    pub records: Vec<Record>,
    pub rings: Vec<Ring>,
    pub innocents: Vec<InnocentGroup>,
    /// `true` = planted as part of a ring. Every node the generator creates is in
    /// here, so there are no unlabeled nodes to quietly exclude from a metric.
    pub labels: BTreeMap<NodeId, bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenConfig {
    pub seed: u64,
    pub cohorts: usize,
    pub rings_per_cohort: usize,
    pub innocents_per_cohort: usize,
    pub background_users_per_cohort: usize,
    /// Fraction of rings that get *no* chargeback anywhere. These are
    /// undetectable under the corroboration bound and are reported as such.
    /// Default 0.0: the headline run gives every ring something to be found by,
    /// and `--dark-ring-rate` measures what the bound costs when it does not.
    pub dark_ring_rate: f64,
    /// Fraction of innocent groups where a member has a genuine dispute. This is
    /// the knob that decides whether the precision figure means anything.
    pub innocent_chargeback_rate: f64,
    /// Fraction of unaffiliated background users with a genuine dispute. A lone
    /// chargeback with no shared infrastructure must flag nobody.
    pub background_chargeback_rate: f64,
    /// Fraction of cohorts held out. Threshold selection never sees these.
    pub holdout_fraction: f64,
}

impl Default for GenConfig {
    fn default() -> Self {
        GenConfig {
            seed: 20260830,
            cohorts: 30,
            // Five rings and three innocent groups per cohort, matching the number
            // of kinds of each. Combined with global round-robin assignment, every
            // cohort ends up holding exactly one ring of each kind and one
            // innocent group of each kind — so *both* splits are guaranteed to
            // cover every shape, and a per-kind recall figure is never computed
            // over zero examples.
            rings_per_cohort: 5,
            innocents_per_cohort: 3,
            background_users_per_cohort: 15,
            dark_ring_rate: 0.0,
            innocent_chargeback_rate: 0.35,
            background_chargeback_rate: 0.12,
            holdout_fraction: 0.20,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dataset {
    pub config: GenConfig,
    pub cohorts: Vec<Cohort>,
}

/// The split threshold selection is allowed to see.
///
/// A newtype rather than a `Vec<Cohort>` so that handing the held-out data to
/// `metrics::select_threshold` is a type error instead of a code-review
/// question. The hard constraint is that no number in front of a judge was tuned
/// on the data it was measured on; this makes the compiler hold that line.
pub struct TuningSplit(pub Vec<Cohort>);

/// The split every reported figure is measured on. Never used for tuning.
pub struct HeldOutSplit(pub Vec<Cohort>);

impl TuningSplit {
    pub fn cohorts(&self) -> &[Cohort] {
        &self.0
    }
}

impl HeldOutSplit {
    pub fn cohorts(&self) -> &[Cohort] {
        &self.0
    }
}

impl Dataset {
    pub fn generate(config: GenConfig) -> Dataset {
        let mut rng = ChaCha8Rng::seed_from_u64(config.seed);
        let mut cohorts = Vec::with_capacity(config.cohorts);
        // Global counters, so ring/innocent kinds round-robin across the whole
        // dataset rather than per cohort. With only a handful of held-out
        // cohorts, random kind assignment can leave a kind entirely absent from
        // the held-out split, and a recall figure that silently omits the hardest
        // kind is worse than no figure.
        let mut ring_seq = 0usize;
        let mut innocent_seq = 0usize;

        for index in 0..config.cohorts {
            let mut b = CohortBuilder::new(index, &mut rng);
            for _ in 0..config.rings_per_cohort {
                let kind = RingKind::ALL[ring_seq % RingKind::ALL.len()];
                let dark = b.rng.gen_bool(config.dark_ring_rate.clamp(0.0, 1.0));
                b.add_ring(ring_seq, kind, dark);
                ring_seq += 1;
            }
            for _ in 0..config.innocents_per_cohort {
                let kind = InnocentKind::ALL[innocent_seq % InnocentKind::ALL.len()];
                let disputed = b
                    .rng
                    .gen_bool(config.innocent_chargeback_rate.clamp(0.0, 1.0));
                b.add_innocent(innocent_seq, kind, disputed);
                innocent_seq += 1;
            }
            b.add_background(
                config.background_users_per_cohort,
                config.background_chargeback_rate.clamp(0.0, 1.0),
            );
            cohorts.push(b.finish());
        }

        Dataset { config, cohorts }
    }

    /// Split on whole cohorts.
    ///
    /// Cohorts share no edges, so a cohort is the largest unit that can be moved
    /// wholesale without cutting a ring in half. Splitting on individual nodes
    /// would put some members of a ring in tuning and the rest in held-out, and
    /// the threshold would then have been chosen while looking at part of every
    /// ring it is later evaluated on. That is leakage, and it is the specific
    /// mistake this function exists to avoid.
    ///
    /// The held-out cohorts are taken from the tail of a seeded shuffle, so the
    /// split is reproducible from the dataset seed alone.
    pub fn split(&self) -> (TuningSplit, HeldOutSplit) {
        let mut order: Vec<usize> = (0..self.cohorts.len()).collect();
        // Independent stream, so changing the split fraction does not perturb the
        // graphs themselves.
        let mut rng = ChaCha8Rng::seed_from_u64(self.config.seed ^ 0x5f1e_a71c);
        order.shuffle(&mut rng);

        let n_holdout = ((self.cohorts.len() as f64) * self.config.holdout_fraction.clamp(0.0, 1.0))
            .round()
            .max(1.0) as usize;
        let n_holdout = n_holdout.min(self.cohorts.len().saturating_sub(1)).max(1);
        let cut = self.cohorts.len() - n_holdout;

        let tuning = order[..cut]
            .iter()
            .map(|&i| self.cohorts[i].clone())
            .collect();
        let held = order[cut..]
            .iter()
            .map(|&i| self.cohorts[i].clone())
            .collect();
        (TuningSplit(tuning), HeldOutSplit(held))
    }

    pub fn node_count(&self) -> usize {
        self.cohorts.iter().map(|c| c.labels.len()).sum()
    }

    pub fn ring_count(&self) -> usize {
        self.cohorts.iter().map(|c| c.rings.len()).sum()
    }

    pub fn innocent_count(&self) -> usize {
        self.cohorts.iter().map(|c| c.innocents.len()).sum()
    }
}

/// Flatten a split's cohorts into one ingest stream plus one label map.
///
/// Structural links come first and hard signals last. That ordering is the
/// scenario the architecture is built for: the graph is already settled when
/// evidence arrives, so the chargeback is what triggers reasoning, and the
/// cascade it causes is measurable on its own rather than smeared through
/// ingest.
pub fn flatten(cohorts: &[Cohort]) -> (Vec<Record>, Vec<Record>, BTreeMap<NodeId, bool>) {
    let mut links = Vec::new();
    let mut signals = Vec::new();
    let mut labels = BTreeMap::new();
    for c in cohorts {
        for r in &c.records {
            match r {
                Record::Link { .. } => links.push(r.clone()),
                Record::HardSignal { .. } => signals.push(r.clone()),
            }
        }
        for (k, v) in &c.labels {
            labels.insert(k.clone(), *v);
        }
    }
    (links, signals, labels)
}

pub fn all_rings(cohorts: &[Cohort]) -> Vec<Ring> {
    cohorts.iter().flat_map(|c| c.rings.clone()).collect()
}

pub fn all_innocents(cohorts: &[Cohort]) -> Vec<InnocentGroup> {
    cohorts.iter().flat_map(|c| c.innocents.clone()).collect()
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

struct CohortBuilder<'a> {
    index: usize,
    rng: &'a mut ChaCha8Rng,
    records: Vec<Record>,
    labels: BTreeMap<NodeId, bool>,
    rings: Vec<Ring>,
    innocents: Vec<InnocentGroup>,
    txn_seq: usize,
}

impl<'a> CohortBuilder<'a> {
    fn new(index: usize, rng: &'a mut ChaCha8Rng) -> Self {
        CohortBuilder {
            index,
            rng,
            records: Vec::new(),
            labels: BTreeMap::new(),
            rings: Vec::new(),
            innocents: Vec::new(),
            txn_seq: 0,
        }
    }

    fn finish(mut self) -> Cohort {
        // Shuffle the structural records only. Real ingest does not arrive
        // grouped by ring, and the engine's behaviour genuinely depends on
        // arrival order — a device that reaches its fan-in threshold early
        // reasons about a smaller neighbourhood than one that reaches it late.
        // Leaving them grouped would flatter the detector.
        let mut links: Vec<Record> = Vec::new();
        let mut signals: Vec<Record> = Vec::new();
        for r in self.records.drain(..) {
            match r {
                Record::Link { .. } => links.push(r),
                Record::HardSignal { .. } => signals.push(r),
            }
        }
        links.shuffle(&mut *self.rng);
        signals.shuffle(&mut *self.rng);
        links.extend(signals);

        Cohort {
            index: self.index,
            records: links,
            rings: self.rings,
            innocents: self.innocents,
            labels: self.labels,
        }
    }

    fn id(&self, parts: &str) -> NodeId {
        format!("c{}-{}", self.index, parts)
    }

    fn label(&mut self, id: &NodeId, fraud: bool) {
        // Fraud wins on collision. Nothing in the generator should produce one —
        // ring infrastructure is created per ring and never reused — but if a
        // future change did, silently relabelling a ring node as clean would
        // corrupt every metric below rather than failing loudly.
        let e = self.labels.entry(id.clone()).or_insert(fraud);
        *e = *e || fraud;
    }

    fn link(
        &mut self,
        a: &NodeId,
        a_type: EntityType,
        b: &NodeId,
        b_type: EntityType,
        kind: EdgeType,
    ) {
        self.records.push(Record::Link {
            a: a.clone(),
            a_type,
            b: b.clone(),
            b_type,
            kind,
        });
    }

    fn chargeback(&mut self, node: &NodeId) {
        self.records.push(Record::HardSignal {
            node: node.clone(),
            kind: HardSignalKind::Chargeback,
        });
    }

    /// Mint a piece of infrastructure that a group's members will share.
    ///
    /// Always created fresh per group, never reused across groups, so a shared
    /// device belonging to one ring can never accidentally become the same node as
    /// another ring's — which would fuse two planted rings into one and make the
    /// ring-level match ambiguous.
    fn mint_shared(&mut self, tag: &str, t: EntityType, fraud: bool) -> (NodeId, EntityType) {
        let id = self.id(tag);
        self.label(&id, fraud);
        (id, t)
    }

    /// One payment: a transaction node linked to its initiator and to every piece
    /// of infrastructure it touched.
    ///
    /// The `Involved` edges are what make a chargeback reach the shared device at
    /// all — the transaction is the only node that sees both the user and the
    /// instrument, so it is the join point evidence travels through.
    fn transaction(
        &mut self,
        user: &NodeId,
        infra: &[(NodeId, EntityType)],
        fraud: bool,
    ) -> NodeId {
        self.txn_seq += 1;
        let txn = self.id(&format!("txn{}", self.txn_seq));
        self.label(&txn, fraud);
        self.link(
            user,
            EntityType::User,
            &txn,
            EntityType::Transaction,
            EdgeType::Initiated,
        );
        for (id, t) in infra {
            self.link(&txn, EntityType::Transaction, id, *t, EdgeType::Involved);
        }
        txn
    }

    /// Attach a user to its own private device/card/IP for the slots a group does
    /// not share, so no user is structurally degenerate. Returns everything the
    /// user's transactions should reference.
    fn outfit_user(
        &mut self,
        user: &NodeId,
        shared: &[(NodeId, EntityType)],
        fraud: bool,
    ) -> Vec<(NodeId, EntityType)> {
        self.label(user, fraud);
        let mut infra: Vec<(NodeId, EntityType)> = shared.to_vec();
        let shared_types: BTreeSet<EntityType> = shared.iter().map(|(_, t)| *t).collect();

        for (t, edge) in [
            (EntityType::Device, EdgeType::UsedDevice),
            (EntityType::Card, EdgeType::UsedCard),
            (EntityType::Ip, EdgeType::UsedIp),
        ] {
            if shared_types.contains(&t) {
                continue;
            }
            let own = self.id(&format!(
                "{}-own-{}",
                user_suffix(user),
                t.as_str().to_lowercase()
            ));
            self.label(&own, fraud);
            self.link(user, EntityType::User, &own, t, edge);
            infra.push((own, t));
        }

        for (id, t) in shared {
            let edge = match t {
                EntityType::Device => EdgeType::UsedDevice,
                EntityType::Card => EdgeType::UsedCard,
                EntityType::Ip => EdgeType::UsedIp,
                // Users are not linked to shared transactions; nothing else is
                // shareable in this schema.
                EntityType::User | EntityType::Transaction | EntityType::Memory => continue,
            };
            self.link(user, EntityType::User, id, *t, edge);
        }

        infra
    }

    fn add_ring(&mut self, seq: usize, kind: RingKind, dark: bool) {
        let ring_id = self.id(&format!("ring{seq}"));
        let size = self.rng.gen_range(3..=6);

        // Infrastructure the members share. Created per ring, so it is never
        // confused with a legitimately shared entity.
        let mut shared: Vec<(NodeId, EntityType)> = Vec::new();
        match kind {
            RingKind::SharedDevice => {
                shared.push(self.mint_shared(&format!("ring{seq}-dev"), EntityType::Device, true))
            }
            RingKind::SharedCard => {
                shared.push(self.mint_shared(&format!("ring{seq}-card"), EntityType::Card, true))
            }
            RingKind::SharedIpOnly => {
                shared.push(self.mint_shared(&format!("ring{seq}-ip"), EntityType::Ip, true))
            }
            RingKind::DeviceAndCard => {
                shared.push(self.mint_shared(&format!("ring{seq}-dev"), EntityType::Device, true));
                shared.push(self.mint_shared(&format!("ring{seq}-card"), EntityType::Card, true));
            }
            RingKind::NoSharedInfra => {}
        }

        let mut users = Vec::with_capacity(size);
        let mut txns: Vec<NodeId> = Vec::new();
        for i in 0..size {
            let user = self.id(&format!("ring{seq}-u{i}"));
            let infra = self.outfit_user(&user, &shared, true);
            let n_txns = self.rng.gen_range(1..=3);
            for _ in 0..n_txns {
                txns.push(self.transaction(&user, &infra, true));
            }
            users.push(user);
        }

        // One member's payment charges back. That single piece of evidence is the
        // entire input the detector gets: the task is to recover the *rest* of the
        // ring from it.
        let has_hard_evidence = if dark || txns.is_empty() {
            false
        } else {
            let victim = txns[self.rng.gen_range(0..txns.len())].clone();
            self.chargeback(&victim);
            true
        };

        let members: BTreeSet<NodeId> = users
            .iter()
            .cloned()
            .chain(shared.iter().map(|(id, _)| id.clone()))
            .chain(txns.iter().cloned())
            .collect();

        self.rings.push(Ring {
            id: ring_id,
            kind,
            users,
            shared_infra: shared.into_iter().map(|(id, _)| id).collect(),
            members,
            has_hard_evidence,
        });
    }

    fn add_innocent(&mut self, seq: usize, kind: InnocentKind, disputed: bool) {
        let group_id = self.id(&format!("grp{seq}"));
        let size = match kind {
            // Larger than any ring by an order of magnitude, which is exactly why
            // a monotonic fan-in term makes this the top false positive.
            InnocentKind::PublicWifi => self.rng.gen_range(25..=60),
            // Overlaps ring sizes on purpose.
            InnocentKind::Family => self.rng.gen_range(3..=5),
            InnocentKind::SharedOffice => self.rng.gen_range(8..=15),
        };

        let mut shared: Vec<(NodeId, EntityType)> = Vec::new();
        match kind {
            InnocentKind::PublicWifi => {
                shared.push(self.mint_shared(&format!("grp{seq}-ip"), EntityType::Ip, false))
            }
            InnocentKind::Family => {
                shared.push(self.mint_shared(&format!("grp{seq}-dev"), EntityType::Device, false));
                shared.push(self.mint_shared(&format!("grp{seq}-card"), EntityType::Card, false));
            }
            InnocentKind::SharedOffice => {
                shared.push(self.mint_shared(&format!("grp{seq}-ip"), EntityType::Ip, false));
                shared.push(self.mint_shared(&format!("grp{seq}-dev"), EntityType::Device, false));
            }
        }

        let mut users = Vec::with_capacity(size);
        let mut txns: Vec<NodeId> = Vec::new();
        for i in 0..size {
            let user = self.id(&format!("grp{seq}-u{i}"));
            let infra = self.outfit_user(&user, &shared, false);
            let n_txns = self.rng.gen_range(1..=3);
            for _ in 0..n_txns {
                txns.push(self.transaction(&user, &infra, false));
            }
            users.push(user);
        }

        // A real dispute inside a legitimate group. This is the case that decides
        // whether precision means anything: hard evidence in range, genuine
        // shared infrastructure, and still not a ring.
        let has_hard_evidence = if disputed && !txns.is_empty() {
            let t = txns[self.rng.gen_range(0..txns.len())].clone();
            self.chargeback(&t);
            true
        } else {
            false
        };

        let members: BTreeSet<NodeId> = users
            .iter()
            .cloned()
            .chain(shared.iter().map(|(id, _)| id.clone()))
            .chain(txns.iter().cloned())
            .collect();

        self.innocents.push(InnocentGroup {
            id: group_id,
            kind,
            users,
            shared_infra: shared.into_iter().map(|(id, _)| id).collect(),
            members,
            has_hard_evidence,
        });
    }

    /// Unaffiliated traffic. Some of it disputes a charge, which must flag
    /// nobody: a chargeback with no shared infrastructure around it is a fact
    /// about one payment, not a ring.
    fn add_background(&mut self, n: usize, chargeback_rate: f64) {
        for i in 0..n {
            let user = self.id(&format!("bg-u{i}"));
            let infra = self.outfit_user(&user, &[], false);
            let n_txns = self.rng.gen_range(1..=3);
            let mut txns = Vec::new();
            for _ in 0..n_txns {
                txns.push(self.transaction(&user, &infra, false));
            }
            if self.rng.gen_bool(chargeback_rate) && !txns.is_empty() {
                let t = txns[self.rng.gen_range(0..txns.len())].clone();
                self.chargeback(&t);
            }
        }
    }
}

/// Strip the cohort prefix so per-user private infrastructure gets a short,
/// unique id.
fn user_suffix(user: &str) -> &str {
    user.split_once('-').map(|(_, rest)| rest).unwrap_or(user)
}
