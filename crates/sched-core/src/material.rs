//! Material readiness and supply dependencies from the assignments of an MRP run.
//!
//! The caller gives one row for each assigned supply, from a database or from
//! memory. [resolve] sets the material status of the snapshot and returns the
//! dependencies on scheduled supplies. [add_edges] adds these with their lags.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{
    EdgeLag, ExtKey, MaterialConstraintMode, MaterialStatus, NodeKey, OpKey, OrderRef,
    PrecedenceEdge, SchedTime, SchedulingSnapshot, TransferRef,
};

/// Selects which parts must be ready when a job starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterialScope {
    /// Each operation waits for its own parts.
    #[default]
    Operation,
    /// The first operation of an unstarted job waits for all parts.
    Order,
}

/// The operation or transfer that needs the goods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Consumer {
    /// One step of an order. Without a step, use the first one.
    Order(
        /// Order that needs the goods.
        OrderRef,
        /// Step that uses the goods.
        Option<ExtKey>,
    ),
    /// The dispatch of a transfer.
    Transfer(
        /// Transfer that takes the goods away.
        TransferRef,
    ),
}

/// The source of the goods.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Supply {
    /// Stock on hand, ready without a date.
    Inventory,
    /// Production. Outside the schedule, only its date counts.
    Order(
        /// Order that makes the goods.
        OrderRef,
    ),
    /// A transfer that awaits dispatch. Outside the schedule, only its date counts.
    Transfer(
        /// Transfer that brings the goods.
        TransferRef,
    ),
    /// A purchase, goods in transit or no supply at all.
    External,
}

/// A lot that expires, with the texts that a message needs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LotUse {
    /// Lot identifier.
    pub id: String,
    /// Item number.
    pub item: String,
    /// Expiration time as text, because the database can hold negative infinity.
    pub expiration_at: String,
}

/// The item of an input or a dispatch.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PartItem {
    /// Item number, which decides the order of the parts.
    pub number: String,
    /// Item identifier.
    pub id: ExtKey,
}

/// When each part of one operation or transfer is there.
///
/// A part without a date has no known arrival or is not fully covered.
pub type PartDates = BTreeMap<Arc<PartItem>, Option<SchedTime>>;

/// One assigned supply of an input or a dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterialRow {
    /// What needs the goods.
    pub consumer: Consumer,
    /// Input line for messages, empty for a transfer.
    pub line: String,
    /// Item for messages with order scope and for an explanation, if the caller needs them.
    pub item: Option<Arc<PartItem>>,
    /// Remaining and planned quantity, if the need has grown since MRP.
    pub growth: Option<(String, String)>,
    /// Lot of the supply, if it expires.
    pub lot: Option<LotUse>,
    /// The step that uses the lot, if it is not the consumer.
    pub lot_operation: Option<ExtKey>,
    /// Whether a part of the need has no supply. None if MRP does not know the need.
    pub has_unassigned: Option<bool>,
    /// Where the goods come from.
    pub supply: Supply,
    /// Whether MRP does not trust the date of the supply.
    pub uncertain: bool,
    /// When the goods are usable, including goods processing.
    ///
    /// Without a date, only stock is ready. A supply in the schedule ignores it.
    pub ready_at: Option<SchedTime>,
}

/// Facts about the run that the rows do not contain.
#[derive(Debug, Clone, Copy)]
pub struct MaterialContext<'a> {
    /// Parts that must be ready when a job starts.
    pub scope: MaterialScope,
    /// Work orders with progress. They keep operation scope.
    pub started: &'a BTreeSet<OrderRef>,
    /// Durable keys of ejected orders and transfers.
    pub ejected: &'a BTreeMap<Supply, String>,
}

/// A need of the schedule that does not match the MRP run.
///
/// The consumer is blocked until MRP runs again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaterialIssue {
    /// More units remain than MRP planned for.
    Growth {
        /// Operation or transfer that needs the goods.
        node: NodeKey,
        /// Durable key of that operation or transfer.
        name: String,
        /// Input line, empty for a transfer.
        line: String,
        /// Units that remain now, as text.
        remaining: String,
        /// Units that MRP planned for, as text.
        required: String,
    },
    /// The MRP run does not contain the need.
    Missing {
        /// Operation or transfer that needs the goods.
        node: NodeKey,
        /// Durable key of that operation or transfer.
        name: String,
        /// Input line, empty for a transfer.
        line: String,
    },
}

impl MaterialIssue {
    fn new(node: &NodeKey, name: &str, line: String, growth: Option<(String, String)>) -> Self {
        let (node, name) = (node.clone(), name.to_owned());
        match growth {
            Some((remaining, required)) => Self::Growth {
                node,
                name,
                line,
                remaining,
                required,
            },
            None => Self::Missing { node, name, line },
        }
    }
}

/// Dependencies and messages that come from the rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaterialLinks {
    /// Supplier and consumer of each dependency, still without a lag.
    pub edges: BTreeSet<(NodeKey, NodeKey)>,
    /// Steps that use the goods of each transfer.
    pub users: BTreeMap<TransferRef, BTreeSet<OpKey>>,
    /// Durable keys of the ejected supplies that block each consumer.
    pub ejected_supplies: BTreeMap<NodeKey, BTreeSet<String>>,
    /// Item numbers that block each step, only with order scope.
    pub unavailable_parts: BTreeMap<NodeKey, BTreeSet<String>>,
    /// Parts that wait for a date after the start of the schedule or have none.
    ///
    /// A supply in the schedule and an ejected supply are not parts.
    pub parts: BTreeMap<NodeKey, PartDates>,
    /// Expiring lots that each step uses, only with material checks.
    pub lots: BTreeMap<OpKey, BTreeSet<LotUse>>,
    /// Needs that differ from the MRP run, in the order of the rows.
    pub issues: Vec<MaterialIssue>,
}

/// What one supply means for the node that waits for it.
struct Limit<'a> {
    unavailable: bool,
    item: Option<&'a Arc<PartItem>>,
    // Whether a message names the part.
    named: bool,
    rejected: Option<&'a String>,
    supplier: Option<&'a NodeKey>,
    ready_at: Option<SchedTime>,
}

impl MaterialLinks {
    fn apply(&mut self, node: &NodeKey, status: &mut MaterialStatus, limit: &Limit<'_>) {
        if limit.unavailable || limit.rejected.is_some() {
            *status = MaterialStatus::UnknownBlocked;
        }
        if limit.unavailable
            && let Some(item) = limit.item
        {
            if limit.named {
                let parts = self.unavailable_parts.entry(node.clone()).or_default();
                parts.insert(item.number.clone());
            }
            let parts = self.parts.entry(node.clone()).or_default();
            parts.insert(item.clone(), None);
        }
        if let Some(name) = limit.rejected {
            let names = self.ejected_supplies.entry(node.clone()).or_default();
            names.insert(name.clone());
        } else if let Some(supplier) = limit.supplier {
            self.edges.insert((supplier.clone(), node.clone()));
        } else if let Some(ready) = limit.ready_at {
            *status = match *status {
                MaterialStatus::NotRequired => MaterialStatus::ReadyAt(ready),
                MaterialStatus::ReadyAt(old) => MaterialStatus::ReadyAt(old.max(ready)),
                MaterialStatus::UnknownBlocked => MaterialStatus::UnknownBlocked,
            };
            if ready.0 > 0
                && !limit.unavailable
                && let Some(item) = limit.item
            {
                let parts = self.parts.entry(node.clone()).or_default();
                let date = parts.entry(item.clone()).or_insert(Some(ready));
                *date = date.map(|old| old.max(ready));
            }
        }
    }
}

/// Sets the material status of every consumer and returns the dependencies.
///
/// This step needs no database, so a caller can pass rows from memory. It skips a
/// row whose consumer is not in the snapshot. The order of the rows affects only
/// the order of the issues. The snapshot does not receive the edges. Give them a
/// lag with [add_edges].
pub fn resolve(
    snapshot: &mut SchedulingSnapshot,
    rows: impl IntoIterator<Item = MaterialRow>,
    context: &MaterialContext<'_>,
) -> MaterialLinks {
    let mut steps = BTreeMap::new();
    let mut last = BTreeMap::new();
    for order in &mut snapshot.orders {
        if let Some(op) = order.operations.last() {
            last.insert(order.order_ref.clone(), op.op_id.clone());
            steps.insert(order.order_ref.clone(), &mut order.operations);
        }
    }
    let mut trips: BTreeMap<_, _> = snapshot
        .transfers
        .iter_mut()
        .map(|t| {
            (
                t.transfer_ref.clone(),
                (&t.durable_key, &mut t.material_status),
            )
        })
        .collect();
    let material = snapshot.config.material_mode == MaterialConstraintMode::On;
    let mut links = MaterialLinks::default();
    let mut warned = BTreeSet::new();
    for row in rows {
        let rejected = context.ejected.get(&row.supply);
        let supplier = match &row.supply {
            Supply::Order(id) => last.get(id).map(|op| {
                NodeKey::from(OpKey {
                    order_ref: id.clone(),
                    op_id: op.clone(),
                })
            }),
            Supply::Transfer(id) => trips.contains_key(id).then(|| id.clone().into()),
            Supply::Inventory | Supply::External => None,
        };
        // A scheduled supplier determines readiness even for an uncertain peg.
        // Only on-hand stock can be ready without a date or a supplying operation.
        let external = rejected.is_none() && supplier.is_none();
        let mut limit = Limit {
            unavailable: row.growth.is_some()
                || row.has_unassigned != Some(false)
                || (external
                    && (row.uncertain
                        || (row.ready_at.is_none() && row.supply != Supply::Inventory))),
            item: row.item.as_ref(),
            named: false,
            rejected,
            supplier: supplier.as_ref(),
            ready_at: row.ready_at.filter(|_| !row.uncertain),
        };
        let (owner, operation) = match row.consumer {
            Consumer::Order(owner, operation) => (owner, operation),
            Consumer::Transfer(id) => {
                let Some((name, status)) = trips.get_mut(&id) else {
                    continue;
                };
                let node = NodeKey::from(id);
                if (row.growth.is_some() || row.has_unassigned.is_none())
                    && warned.insert((node.clone(), row.line.clone()))
                {
                    links
                        .issues
                        .push(MaterialIssue::new(&node, name, row.line, row.growth));
                }
                links.apply(&node, status, &limit);
                continue;
            }
        };
        let Some(ops) = steps.get_mut(&owner) else {
            continue;
        };
        let operation_index = |id: ExtKey| ops.iter().position(|op| op.op_id == id).unwrap_or(0);
        let index = operation.map_or(0, operation_index);
        let op_key = |target: usize| OpKey {
            order_ref: owner.clone(),
            op_id: ops[target].op_id.clone(),
        };
        if material && let Some(lot) = row.lot {
            let consumer = row.lot_operation.map_or(index, operation_index);
            links.lots.entry(op_key(consumer)).or_default().insert(lot);
        }
        let name = &ops[index].durable_key;
        let node = NodeKey::from(op_key(index));
        if (row.growth.is_some() || row.has_unassigned.is_none())
            && warned.insert((node.clone(), row.line.clone()))
        {
            links
                .issues
                .push(MaterialIssue::new(&node, name, row.line, row.growth));
        }
        if let (Supply::Transfer(id), Some(_)) = (&row.supply, &supplier) {
            let users = links.users.entry(id.clone()).or_default();
            users.insert(op_key(index));
        }

        // Only readiness and supply dependencies apply twice. The input,
        // its messages and its lot still belong to the consuming operation.
        let upfront = context.scope == MaterialScope::Order && !context.started.contains(&owner);
        limit.named = upfront;
        let first = (upfront && index != 0).then_some(0);
        for target in std::iter::once(index).chain(first) {
            let op = &mut ops[target];
            let node = NodeKey::from(OpKey {
                order_ref: owner.clone(),
                op_id: op.op_id.clone(),
            });
            links.apply(&node, &mut op.material_status, &limit);
        }
    }
    links
}

/// Adds the dependencies of [resolve] to the snapshot.
///
/// The function `lag` returns the goods processing of a supplier.
pub fn add_edges(
    snapshot: &mut SchedulingSnapshot,
    edges: BTreeSet<(NodeKey, NodeKey)>,
    lag: impl Fn(&NodeKey) -> EdgeLag,
) {
    snapshot
        .precedence_edges
        .extend(
            edges
                .into_iter()
                .map(|(predecessor, successor)| PrecedenceEdge {
                    lag: lag(&predecessor),
                    predecessor,
                    successor,
                }),
        );
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    use super::{
        Consumer, MaterialContext, MaterialIssue, MaterialRow, MaterialScope, PartItem, Supply,
        add_edges, resolve,
    };
    use crate::fixture::{SnapshotBuilder, op_key, operation};
    use crate::{
        Direction, EdgeLag, ExtKey, MaterialConstraintMode, MaterialStatus, NodeKey, OrderRef,
        ResourceSelector, RunDuration, SchedOperation, SchedTime, TransferRef,
    };

    fn step(name: &str, line_number: i32) -> SchedOperation {
        let machine = ResourceSelector::Specific(ExtKey("machine".into()));
        operation(name, line_number, machine, RunDuration::FixedSeconds(60))
    }

    fn row(consumer: Consumer, supply: Supply, ready_at: Option<i64>) -> MaterialRow {
        MaterialRow {
            consumer,
            line: String::new(),
            item: None,
            growth: None,
            lot: None,
            lot_operation: None,
            has_unassigned: Some(false),
            supply,
            uncertain: false,
            ready_at: ready_at.map(SchedTime),
        }
    }

    #[test]
    fn rows_from_memory_link_production_transfers_and_assembly() {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 1000);
        let made = b.order("made", 900, [step("cut", 1), step("weld", 2)]);
        let whole = b.order("whole", 900, [step("prepare", 1), step("join", 2)]);
        let sites = ["west", "hub", "east"].map(|name| ExtKey(name.into()));
        let first = b.transfer("first", [&sites[0], &sites[1]], 0, 1, 900);
        let second = b.transfer("second", [&sites[1], &sites[2]], 0, 1, 900);
        let lost = b.transfer("lost", [&sites[0], &sites[2]], 0, 1, 900);
        let mut snapshot = b.build();

        let rejected = TransferRef::TransferOrderLine(ExtKey("rejected".into()));
        let outside = TransferRef::PlannedOrder(ExtKey("outside".into()));
        let join = || Consumer::Order(whole.clone(), Some(ExtKey("join".into())));
        let dispatch = |id: &TransferRef| Consumer::Transfer(id.clone());
        let mut missing = row(dispatch(&lost), Supply::External, None);
        missing.has_unassigned = None;
        let mut uncertain = row(join(), Supply::Transfer(second.clone()), Some(900));
        uncertain.uncertain = true;
        let rows = [
            row(dispatch(&first), Supply::Order(made.clone()), Some(700)),
            row(dispatch(&first), Supply::External, Some(300)),
            row(
                dispatch(&second),
                Supply::Transfer(first.clone()),
                Some(800),
            ),
            row(dispatch(&second), Supply::Inventory, None),
            uncertain,
            // A transfer outside the schedule counts with its date.
            row(join(), Supply::Transfer(outside.clone()), Some(400)),
            missing,
            row(dispatch(&lost), Supply::Transfer(rejected.clone()), None),
            row(Consumer::Transfer(outside), Supply::Inventory, None),
        ];
        let ejected = BTreeMap::from([(Supply::Transfer(rejected), "transfer:bad".to_owned())]);
        let started = BTreeSet::<OrderRef>::new();
        let context = MaterialContext {
            scope: MaterialScope::Order,
            started: &started,
            ejected: &ejected,
        };
        let links = resolve(&mut snapshot, rows, &context);

        let node = |id: &TransferRef| NodeKey::from(id.clone());
        assert_eq!(
            links.edges,
            BTreeSet::from([
                (op_key(&made, "weld").into(), node(&first)),
                (node(&first), node(&second)),
                (node(&second), op_key(&whole, "prepare").into()),
                (node(&second), op_key(&whole, "join").into()),
            ])
        );
        // Only the consuming step uses the goods.
        assert_eq!(
            links.users,
            BTreeMap::from([(second, BTreeSet::from([op_key(&whole, "join")]))])
        );
        assert_eq!(
            links.ejected_supplies,
            BTreeMap::from([(node(&lost), BTreeSet::from(["transfer:bad".to_owned()]))])
        );
        assert_eq!(
            links.issues,
            [MaterialIssue::Missing {
                node: node(&lost),
                name: "lost".into(),
                line: String::new(),
            }]
        );
        let status: Vec<_> = snapshot
            .transfers
            .iter()
            .map(|t| t.material_status)
            .chain(
                snapshot.orders[1]
                    .operations
                    .iter()
                    .map(|op| op.material_status),
            )
            .collect();
        assert_eq!(
            status,
            [
                MaterialStatus::ReadyAt(SchedTime(300)),
                MaterialStatus::NotRequired,
                MaterialStatus::UnknownBlocked,
                MaterialStatus::ReadyAt(SchedTime(400)),
                MaterialStatus::ReadyAt(SchedTime(400)),
            ]
        );
    }

    #[test]
    fn issues_name_each_input_once_and_keep_the_order_of_the_rows() {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 1000);
        let job = b.order("job", 900, [step("cut", 1), step("weld", 2)]);
        let mut snapshot = b.build();
        let need = |step: &str, line: &str| MaterialRow {
            line: line.into(),
            ..row(
                Consumer::Order(job.clone(), Some(ExtKey(step.into()))),
                Supply::External,
                Some(100),
            )
        };
        let grown = MaterialRow {
            growth: Some(("5".into(), "3".into())),
            ..need("weld", "20")
        };
        let missing = MaterialRow {
            has_unassigned: None,
            ..need("cut", "10")
        };
        let rows = [grown.clone(), grown, missing, need("cut", "11")];
        let context = MaterialContext {
            scope: MaterialScope::Operation,
            started: &BTreeSet::new(),
            ejected: &BTreeMap::new(),
        };
        let links = resolve(&mut snapshot, rows, &context);
        assert_eq!(
            links.issues,
            [
                MaterialIssue::Growth {
                    node: op_key(&job, "weld").into(),
                    name: "weld".into(),
                    line: "20".into(),
                    remaining: "5".into(),
                    required: "3".into(),
                },
                MaterialIssue::Missing {
                    node: op_key(&job, "cut").into(),
                    name: "cut".into(),
                    line: "10".into(),
                },
            ]
        );
        for op in &snapshot.orders[0].operations {
            assert_eq!(op.material_status, MaterialStatus::UnknownBlocked);
        }
    }

    #[test]
    fn edges_take_the_lag_of_their_supplier() {
        let mut b = SnapshotBuilder::default();
        let made = b.order("made", 900, [step("cut", 1)]);
        let bought = b.order("bought", 900, [step("check", 1)]);
        let whole = b.order("whole", 900, [step("join", 1)]);
        let mut snapshot = b.build();
        let node = |order: &OrderRef, name: &str| NodeKey::from(op_key(order, name));
        let edges = BTreeSet::from([
            (node(&made, "cut"), node(&whole, "join")),
            (node(&bought, "check"), node(&whole, "join")),
        ]);
        add_edges(&mut snapshot, edges, |supplier| {
            EdgeLag::WallSeconds(if *supplier == node(&made, "cut") {
                60
            } else {
                5
            })
        });
        let lags: Vec<_> = snapshot
            .precedence_edges
            .iter()
            .map(|edge| (edge.predecessor.clone(), edge.lag.clone()))
            .collect();
        assert_eq!(
            lags,
            [
                (node(&bought, "check"), EdgeLag::WallSeconds(5)),
                (node(&made, "cut"), EdgeLag::WallSeconds(60)),
            ]
        );
    }

    #[test]
    fn parts_keep_the_latest_date_or_none() {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 1000);
        let job = b.order("job", 900, [step("cut", 1), step("weld", 2)]);
        let made = b.order("made", 900, [step("cut", 1)]);
        let snapshot = b.build();
        let need = |item: &str, supply: Supply, ready_at: Option<i64>| MaterialRow {
            item: Some(Arc::new(PartItem {
                number: item.into(),
                id: ExtKey(format!("id-{item}")),
            })),
            ..row(
                Consumer::Order(job.clone(), Some(ExtKey("weld".into()))),
                supply,
                ready_at,
            )
        };
        let short = MaterialRow {
            has_unassigned: Some(true),
            ..need("short", Supply::Order(made.clone()), Some(100))
        };
        let bad = Supply::Order(OrderRef::WorkOrder(ExtKey("bad".into())));
        let rows = [
            need("bolt", Supply::External, Some(200)),
            need("bolt", Supply::External, Some(300)),
            need("bolt", Supply::Inventory, Some(100)),
            // One delivery without a date blocks the part, whatever comes later.
            need("axle", Supply::External, None),
            need("axle", Supply::External, Some(100)),
            short,
            // Stock that is there, production and an ejected order are not parts.
            need("stock", Supply::Inventory, Some(0)),
            need("shelf", Supply::Inventory, None),
            need("made", Supply::Order(made), Some(400)),
            need("bad", bad.clone(), Some(400)),
        ];
        let ejected = BTreeMap::from([(bad, "work:bad".to_owned())]);
        let started = BTreeSet::new();
        let dates = |scope| {
            let context = MaterialContext {
                scope,
                started: &started,
                ejected: &ejected,
            };
            let links = resolve(&mut snapshot.clone(), rows.clone(), &context);
            let parts = links.parts.into_iter().map(|(node, dates)| {
                let dates = dates
                    .into_iter()
                    .map(|(item, date)| (item.number.clone(), date.map(|at| at.0)));
                (node, dates.collect::<Vec<_>>())
            });
            parts.collect::<Vec<_>>()
        };
        let expected = vec![
            ("axle".to_owned(), None),
            ("bolt".to_owned(), Some(300)),
            ("short".to_owned(), None),
        ];
        let weld = NodeKey::from(op_key(&job, "weld"));
        assert_eq!(
            dates(MaterialScope::Operation),
            [(weld.clone(), expected.clone())]
        );
        // With order scope, the first step waits for the same parts.
        assert_eq!(
            dates(MaterialScope::Order),
            [
                (op_key(&job, "cut").into(), expected.clone()),
                (weld, expected)
            ]
        );
    }

    #[test]
    fn scope_reads_the_words_of_the_settings() -> serde_json::Result<()> {
        for (scope, word) in [
            (MaterialScope::Operation, "\"operation\""),
            (MaterialScope::Order, "\"order\""),
        ] {
            assert_eq!(serde_json::to_string(&scope)?, word);
            assert_eq!(serde_json::from_str::<MaterialScope>(word)?, scope);
        }
        Ok(())
    }
}
