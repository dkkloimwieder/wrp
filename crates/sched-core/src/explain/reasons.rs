//! The last condition of each start.

use super::shop::{Condition, Shop};
use super::{Holder, Reason, StartReason};
use crate::{ExceptionType, SchedTime};

/// Returns the reason of each operation and then of each transfer.
pub(super) fn all(shop: &Shop<'_>) -> Vec<StartReason> {
    let mut conditions = Vec::new();
    (0..shop.windows.len())
        .map(|index| match shop.windows[index] {
            Ok((start_at, _)) => {
                conditions.clear();
                let end = |from| shop.end(from);
                let known = shop.conditions(index, end, |c| conditions.push(c));
                assert!(known.is_some(), "placed work follows unplaced work");
                placed(shop, index, start_at, &conditions)
            }
            Err(reason) => unplaced(shop, index, reason),
        })
        .collect()
}

fn placed(
    shop: &Shop<'_>,
    index: usize,
    start_at: SchedTime,
    conditions: &[Condition],
) -> StartReason {
    // For equal times, the first reason wins and then the smallest business key.
    let Some(last) = conditions
        .iter()
        .min_by_key(|c| (std::cmp::Reverse(c.at), c.reason, c.holder))
    else {
        unreachable!("the start of the schedule is always a condition");
    };
    let ready_at = last.at;
    let mut result = StartReason {
        reason: last.reason,
        holder: last.holder,
        ready_at: Some(ready_at),
        first_start_at: None,
        wait_s: None,
        improved_start_at: None,
        gain_s: None,
        holder_due_later: None,
        late_sale: false,
    };
    let Some(operation) = shop.operations.get(index) else {
        return result;
    };
    result.first_start_at = Some(start_at);
    result.wait_s = Some(0);
    result.holder_due_later = Some(false);
    let Some((station, position)) = operation.place else {
        return result;
    };
    let place = |from| match shop.place(index, from) {
        Some((start_at, _)) => start_at,
        None => unreachable!("work that fits also fits from an earlier time"),
    };
    let first_start_at = place(ready_at);
    result.first_start_at = Some(first_start_at);
    let improved = if first_start_at < start_at {
        let queue = &shop.stations[station].queue[..position];
        let holder = station_holder(shop, index, start_at, queue);
        // The end of the horizon is no due time, so an order without one comes last.
        let due_at = |index: usize| {
            let order = shop.orders[shop.operations[index].order].input;
            (order.without_due_time, order.due_at)
        };
        result.reason = Reason::Station;
        result.holder = Some(Holder::Operation(holder));
        result.wait_s = Some(shop.open_s(station, first_start_at, start_at));
        result.holder_due_later = Some(due_at(holder) > due_at(index));
        first_start_at
    } else {
        // Two dependencies on one holder are one condition.
        let mut other = conditions
            .iter()
            .filter(|c| (c.reason, c.holder) != (last.reason, last.holder))
            .map(|c| c.at)
            .fold(SchedTime(0), SchedTime::max);
        if let Some(before) = position.checked_sub(1) {
            let before = shop.stations[station].queue[before];
            if let Some(end_at) = shop.end(before) {
                other = other.max(end_at);
            }
        }
        place(other)
    };
    result.improved_start_at = Some(improved);
    result.gain_s = Some(shop.open_s(station, improved, start_at));
    result
}

/// Finds the operation whose end moved the start for the last time.
///
/// Later placed work can fill a gap before this operation, but never held it.
fn station_holder(shop: &Shop<'_>, index: usize, start_at: SchedTime, queue: &[usize]) -> usize {
    let mut holder = None;
    for &earlier in queue.iter().rev() {
        if shop.rank[earlier] > shop.rank[index] {
            continue;
        }
        let moved = shop
            .end(earlier)
            .and_then(|end_at| shop.place(index, end_at));
        if moved.map(|(start_at, _)| start_at) != Some(start_at) {
            break;
        }
        holder = Some(earlier);
    }
    match holder {
        Some(holder) => holder,
        None => unreachable!("only earlier placed work can delay a start"),
    }
}

fn unplaced(shop: &Shop<'_>, index: usize, reason: ExceptionType) -> StartReason {
    let holder = match reason {
        ExceptionType::PredecessorUnscheduled => shop
            .edges(index)
            .iter()
            .map(|edge| edge.from)
            .filter(|&from| shop.windows[from].is_err())
            .min()
            .map(|from| shop.holder(from)),
        ExceptionType::MaterialUnavailable => {
            let ejected = shop.ejected_supply.get(&index).copied();
            let part = shop.missing_part.get(&index).copied();
            ejected.map(Holder::Ejected).or(part.map(Holder::Part))
        }
        _ => None,
    };
    StartReason {
        reason: Reason::Unplaced(reason),
        holder,
        ready_at: None,
        first_start_at: None,
        wait_s: None,
        improved_start_at: None,
        gain_s: None,
        holder_due_later: None,
        late_sale: false,
    }
}
