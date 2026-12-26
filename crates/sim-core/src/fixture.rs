//! Small factories for tests of the simulation.
//!
//! Day zero is Monday, January 5, 2026, as in the fixtures of MRP. Every day
//! has 24 hours. Items, sites and stations are named by plain text.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{Days, NaiveDate};
use mrp_core::{DemandRef, ExtKey, OrderType, PlannedOrderId, PoolNodeKey, ReqId};
use rust_decimal::Decimal;
use sched_core::{BookingPhase, LocalDay, SchedTime, TimeInterval};

use crate::assign::{LotLine, NeedRow, PegRow, PlannedLot};
use crate::calendar::{ClockDay, SimClock};
use crate::ids::{NeedKey, PegSupply};
use crate::settings::{Condition, EventVariants, Policy, RunSettings, STORED_DATA};
use crate::world::{OpenPurchase, OpenSale, OperationRun, WorkSegment};

pub mod changes;
pub mod follow;
pub mod plant;

/// Seconds of one day of the fixture clock.
pub const DAY_S: i64 = 86_400;

/// Returns the date of a day of the run.
///
/// # Panics
///
/// Panics if the date is not supported.
#[expect(clippy::expect_used, reason = "a fixture stops the test")]
pub fn date(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 1, 5)
        .and_then(|start| start.checked_add_days(Days::new(day.into())))
        .expect("the fixture date must exist")
}

/// Returns the midnight of a day of the run.
pub fn midnight(day: u32) -> SchedTime {
    SchedTime(i64::from(day) * DAY_S)
}

/// Returns a node of the common pool.
pub fn node(item: &str, site: &str) -> PoolNodeKey {
    PoolNodeKey {
        item_id: ExtKey(item.to_owned()),
        site_location_id: ExtKey(site.to_owned()),
        demand_pool_id: ExtKey("common".to_owned()),
    }
}

/// Builds a clock whose sites receive goods until this many seconds after midnight.
///
/// # Panics
///
/// Panics without any day.
#[expect(clippy::expect_used, reason = "a fixture stops the test")]
pub fn clock(days: u32, sites: &[(&str, i64)]) -> SimClock {
    let table = (0..days)
        .map(|day| ClockDay {
            first_midnight_at: midnight(day),
            local: LocalDay {
                start_at: midnight(day),
                end_at: midnight(day + 1),
                clock_change_at: None,
            },
        })
        .collect();
    let cutoffs: BTreeMap<_, Vec<_>> = sites
        .iter()
        .map(|&(site, cutoff)| {
            let cutoffs = (0..days).map(|day| SchedTime(midnight(day).0 + cutoff));
            (ExtKey(site.to_owned()), cutoffs.collect())
        })
        .collect();
    SimClock::new(date(0), table, cutoffs).expect("the fixture clock must be valid")
}

/// Builds settings with one default policy for each name, one
/// condition without a change, no events and no extra days.
pub fn settings(days: u32, policies: &[&str]) -> RunSettings {
    RunSettings {
        start_date: date(0),
        warm_up_days: 0,
        days,
        max_extra_days: 0,
        trials: 1,
        seed: 0,
        threads: None,
        stock_items: Vec::new(),
        policies: policies.iter().map(|&name| Policy::new(name)).collect(),
        conditions: vec![Condition::new(STORED_DATA)],
        event_variants: EventVariants::default(),
    }
}

/// Builds an open purchase that arrives on a day of the run.
pub fn purchase(
    key: &str,
    node: &PoolNodeKey,
    quantity: impl Into<Decimal>,
    day: u32,
) -> OpenPurchase {
    OpenPurchase {
        durable_key: format!("order:{key}"),
        node: node.clone(),
        quantity: quantity.into(),
        received_qty: Decimal::ZERO,
        issue_date: None,
        promised_date: date(day),
        wanted_date: None,
        vendor_id: Some(ExtKey("vendor".to_owned())),
    }
}

/// Builds a sales line for a day of the run.
pub fn sale(key: &str, node: &PoolNodeKey, quantity: impl Into<Decimal>, day: u32) -> OpenSale {
    OpenSale {
        durable_key: format!("sale:{key}"),
        demand: DemandRef::SalesOrderLine(ExtKey(key.to_owned())),
        line: ExtKey(key.to_owned()),
        node: node.clone(),
        need_date: date(day),
        quantity: quantity.into(),
        fulfilled_qty: Decimal::ZERO,
        priority: 0,
    }
}

/// Builds a planned order for day zero without operations and parts.
///
/// Work orders have the revision `revision` and are due on day zero.
pub fn lot(
    id: u64,
    order_type: OrderType,
    node: &PoolNodeKey,
    quantity: impl Into<Decimal>,
) -> PlannedLot {
    let quantity = quantity.into();
    let work = order_type == OrderType::Work;
    PlannedLot {
        id: PlannedOrderId(id),
        node: Arc::new(node.clone()),
        item_source_id: ExtKey(format!("source {}", node.item_id.0)),
        order_type,
        vendor_id: (order_type == OrderType::Purchase).then(|| ExtKey("vendor".to_owned())),
        bom_revision_id: work.then(|| ExtKey("revision".to_owned())),
        start_qty: quantity,
        quantity,
        release_date: date(0),
        receipt_date: date(0),
        available_date: date(0),
        projected_date: Some(date(0)),
        group: None,
        split_index: 1,
        memory: None,
        booked: None,
        due_at: work.then(|| midnight(0)),
        operations: 0,
        lines: Vec::new(),
    }
}

/// Adds a part to a planned lot and returns its need.
///
/// The parts of one lot need rising requirement numbers.
pub fn part(
    lot: &mut PlannedLot,
    requirement: u64,
    operation: usize,
    node: &PoolNodeKey,
    quantity: impl Into<Decimal>,
) -> NeedRow {
    let quantity = quantity.into();
    let row = need(
        NeedKey::PlannedLine(lot.id, ReqId(requirement)),
        requirement,
        node,
        quantity,
    );
    lot.operations = lot.operations.max(operation + 1);
    lot.lines.push(LotLine {
        requirement: ReqId(requirement),
        node: row.node.clone(),
        operation,
        path: vec![node.item_id.0.as_str().into()],
        need_date: lot.release_date,
        quantity,
    });
    row
}

/// Builds a need of day zero with its place in the plan.
pub fn need(
    key: NeedKey,
    requirement: u64,
    node: &PoolNodeKey,
    quantity: impl Into<Decimal>,
) -> NeedRow {
    NeedRow {
        key,
        node: Arc::new(node.clone()),
        rank: ReqId(requirement),
        need_date: date(0),
        quantity: quantity.into(),
    }
}

/// Gives units of a supply to a need. MRP expects them on day zero.
pub fn peg(need: NeedKey, supply: PegSupply, quantity: impl Into<Decimal>) -> PegRow {
    PegRow {
        need,
        supply,
        quantity: quantity.into(),
        ready: Some(date(0)),
    }
}

/// Builds the work of an operation that only runs, without a break.
pub fn run(station: Option<&str>, start_at: SchedTime, end_at: SchedTime) -> OperationRun {
    let segments = (start_at < end_at).then_some(WorkSegment {
        phase: BookingPhase::Run,
        interval: TimeInterval { start_at, end_at },
    });
    OperationRun {
        station: station.map(|name| sched_core::ExtKey(name.to_owned())),
        start_at,
        end_at,
        setup_s: 0,
        run_s: end_at.0.abs_diff(start_at.0),
        segments: segments.into_iter().collect(),
    }
}
