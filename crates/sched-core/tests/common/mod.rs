//! Public API checks shared by the integration suites.

pub mod keys;

use proptest::prelude::RngExt;
use proptest::test_runner::{RngAlgorithm, TestRng};
use sched_core::{SchedError, SchedulingResult, SchedulingSnapshot, schedule, verify_schedule};

/// Checks every successful projection against its own input before returning it.
pub fn checked(snapshot: &SchedulingSnapshot) -> Result<SchedulingResult, SchedError> {
    let result = schedule(snapshot)?;
    verify_schedule(snapshot, &result)?;
    Ok(result)
}

/// Permutes every unordered collection while preserving chronological input contracts.
pub fn shuffle(snapshot: &mut SchedulingSnapshot, seed: [u8; 32]) {
    // Sattolo's shuffle moves every row of a non-singleton collection.
    fn permute<T>(rows: &mut [T], rng: &mut TestRng) {
        for i in (1..rows.len()).rev() {
            rows.swap(i, rng.random_range(0..i));
        }
    }
    let mut rng = TestRng::from_seed(RngAlgorithm::ChaCha, &seed);
    permute(&mut snapshot.calendars, &mut rng);
    permute(&mut snapshot.site_day_tables, &mut rng);
    permute(&mut snapshot.load_buckets, &mut rng);
    permute(&mut snapshot.capabilities, &mut rng);
    permute(&mut snapshot.resources, &mut rng);
    permute(&mut snapshot.resource_groups, &mut rng);
    for group in &mut snapshot.resource_groups {
        permute(&mut group.member_resource_ids, &mut rng);
    }
    permute(&mut snapshot.capability_windows, &mut rng);
    permute(&mut snapshot.setup_matrix, &mut rng);
    permute(&mut snapshot.orders, &mut rng);
    for order in &mut snapshot.orders {
        permute(&mut order.operations, &mut rng);
        for op in &mut order.operations {
            if let Some(sched_core::LockedState::FrozenSchedule { bookings, .. }) = &mut op.lock {
                permute(bookings, &mut rng);
            }
            permute(&mut op.requirements, &mut rng);
            for req in &mut op.requirements {
                if let sched_core::ResourceSelector::Group {
                    required_capabilities,
                    ..
                } = &mut req.selector
                {
                    permute(required_capabilities, &mut rng);
                }
            }
        }
    }
    permute(&mut snapshot.precedence_edges, &mut rng);
}
