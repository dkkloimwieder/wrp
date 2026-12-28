//! Small single-site snapshots for tests and benchmarks.
//!
//! Use distinct names for business identities. Adjust public fields on an
//! [operation] before adding it to an order, or on the finished snapshot
//! for uncommon policies and deliberately invalid cases.

use rust_decimal::Decimal;

use crate::{
    AssignmentPolicy, CapacityMode, Direction, EdgeLag, ExtKey, LoadBucketDef, LocalDay,
    MaterialConstraintMode, MaterialStatus, NodeKey, OpKey, OrderRef, PreExpandedCalendar,
    PrecedenceEdge, PriorityPolicy, RequirementPhase, Resource, ResourceGroup, ResourceRequirement,
    ResourceSelector, ResourceType, RunDuration, SchedError, SchedOperation, SchedOrder, SchedTime,
    SchedTransfer, ScheduleConfig, SchedulingSnapshot, SiteDayTable, SiteWorkingDay, TimeInterval,
    TransferRef, error,
};

fn key(name: &str) -> ExtKey {
    ExtKey(name.to_owned())
}

/// Creates a one-unit operation with a single primary for both phases.
///
/// Setup is zero and contiguous, production is interruptible, and all
/// passive delays are zero. Set fields directly to override the defaults.
pub fn operation(
    name: &str,
    line_number: i32,
    selector: ResourceSelector,
    run_duration: RunDuration,
) -> SchedOperation {
    SchedOperation {
        op_id: key(name),
        durable_key: name.to_owned(),
        line_number,
        remaining_qty: Decimal::ONE,
        run_duration,
        base_setup_s: 0,
        setup_family_id: None,
        queue_s: 0,
        move_s: 0,
        wait_s: 0,
        setup_interruptible: false,
        run_interruptible: true,
        prior_planned_start_at: None,
        material_status: MaterialStatus::NotRequired,
        requirements: vec![ResourceRequirement {
            line_number: 1,
            selector,
            quantity: 1,
            phase: RequirementPhase::SetupAndRun,
            assignment_policy: AssignmentPolicy::SameResource,
            is_primary: true,
        }],
    }
}

/// Identifies a named operation for use in an edge or assertion.
pub fn op_key(order: &OrderRef, name: &str) -> OpKey {
    OpKey {
        order_ref: order.clone(),
        op_id: key(name),
    }
}

/// Builds an empty infinite-capacity run with a seven-day horizon by default.
#[derive(Debug)]
pub struct SnapshotBuilder {
    snapshot: SchedulingSnapshot,
}

impl Default for SnapshotBuilder {
    fn default() -> Self {
        Self {
            snapshot: SchedulingSnapshot {
                pools: Vec::new(),
                config: ScheduleConfig {
                    capacity_mode: CapacityMode::Infinite,
                    direction: Direction::Forward,
                    material_mode: MaterialConstraintMode::Off,
                    priority_policy: PriorityPolicy::DueDate,
                    horizon_end_at: SchedTime(604_800),
                },
                calendars: vec![],
                site_day_tables: vec![],
                load_buckets: vec![],
                capabilities: vec![],
                resources: vec![],
                resource_groups: vec![],
                capability_windows: vec![],
                setup_matrix: vec![],
                initial_setup_families: Default::default(),
                orders: vec![],
                precedence_edges: vec![],
                transfers: vec![],
                local_days: vec![],
            },
        }
    }
}

impl SnapshotBuilder {
    /// Sets direction, material constraints and the horizon in seconds.
    pub fn config(
        &mut self,
        direction: Direction,
        material_mode: MaterialConstraintMode,
        horizon_end_at: i64,
    ) {
        self.snapshot.config.direction = direction;
        self.snapshot.config.material_mode = material_mode;
        self.snapshot.config.horizon_end_at = SchedTime(horizon_end_at);
    }

    /// Selects finite capacity and its priority policy.
    pub fn finite(&mut self, policy: PriorityPolicy) {
        self.snapshot.config.capacity_mode = CapacityMode::Finite;
        self.snapshot.config.priority_policy = policy;
    }

    /// Adds half-open availability windows in the supplied order.
    pub fn calendar(&mut self, name: &str, windows: &[(i64, i64)]) -> ExtKey {
        self.snapshot.calendars.push(PreExpandedCalendar {
            calendar_id: key(name),
            intervals: windows
                .iter()
                .map(|&(start, end)| TimeInterval {
                    start_at: SchedTime(start),
                    end_at: SchedTime(end),
                })
                .collect(),
            weekly_open_s: 0,
        });
        key(name)
    }

    /// Sets the open seconds of the normal week, which are zero in a new calendar.
    ///
    /// # Panics
    ///
    /// Panics if the calendar does not exist.
    pub fn normal_week(&mut self, calendar: &ExtKey, seconds: u32) {
        let row = self.snapshot.calendars.iter_mut();
        let Some(row) = row.rev().find(|c| c.calendar_id == *calendar) else {
            unreachable!("add the calendar {} before its normal week", calendar.0);
        };
        row.weekly_open_s = seconds;
    }

    /// Repeats shift pairs given in seconds from midnight for fixed-length days.
    ///
    /// Day zero starts at the origin. The caller chooses the day count and
    /// horizon. No windows are clipped or sorted. Offsets can cross midnight.
    ///
    /// # Errors
    ///
    /// Returns an invalid-duration error if any shifted endpoint overflows.
    pub fn daily_shifts(
        &mut self,
        name: &str,
        days: u32,
        shifts: &[(i64, i64)],
    ) -> Result<ExtKey, SchedError> {
        let overflow = || error::invalid_duration("daily shift exceeds the time range");
        let mut windows = Vec::new();
        for day in 0..days {
            let midnight = i64::from(day).checked_mul(86_400).ok_or_else(overflow)?;
            for &(start, end) in shifts {
                windows.push((
                    midnight.checked_add(start).ok_or_else(overflow)?,
                    midnight.checked_add(end).ok_or_else(overflow)?,
                ));
            }
        }
        Ok(self.calendar(name, &windows))
    }

    /// Adds a table of working-day (start, end, cutoff) triples in seconds.
    pub fn site_day_table(&mut self, name: &str, days: &[(i64, i64, i64)]) -> ExtKey {
        self.snapshot.site_day_tables.push(SiteDayTable {
            id: key(name),
            working_days: days
                .iter()
                .map(|&(start, end, cutoff)| SiteWorkingDay {
                    day_start_at: SchedTime(start),
                    day_end_at: SchedTime(end),
                    cutoff_at: SchedTime(cutoff),
                })
                .collect(),
        });
        key(name)
    }

    /// Adds a work center with nominal efficiency.
    pub fn resource(&mut self, name: &str, calendar: &ExtKey) -> ExtKey {
        self.snapshot.resources.push(Resource {
            id: key(name),
            durable_key: name.to_owned(),
            resource_type: ResourceType::WorkCenter,
            site_location_id: key("site"),
            calendar_id: calendar.clone(),
            efficiency_factor: Decimal::ONE,
        });
        key(name)
    }

    /// Adds a resource group and returns its unfiltered primary selector.
    pub fn group(&mut self, name: &str, members: &[ExtKey]) -> ResourceSelector {
        self.snapshot.resource_groups.push(ResourceGroup {
            id: key(name),
            durable_key: name.to_owned(),
            site_location_id: key("site"),
            member_resource_ids: members.to_vec(),
        });
        ResourceSelector::Group {
            group_id: key(name),
            required_capabilities: vec![],
        }
    }

    /// Adds one half-open reporting interval in seconds.
    pub fn bucket(&mut self, name: &str, start: i64, end: i64) -> ExtKey {
        self.snapshot.load_buckets.push(LoadBucketDef {
            bucket_id: key(name),
            start_at: SchedTime(start),
            end_at: SchedTime(end),
        });
        key(name)
    }

    /// Adds a one-unit work order with the supplied routing and due time.
    pub fn order(
        &mut self,
        name: &str,
        due_at: i64,
        operations: impl IntoIterator<Item = SchedOperation>,
    ) -> OrderRef {
        let order_ref = OrderRef::WorkOrder(key(name));
        self.snapshot.orders.push(SchedOrder {
            order_ref: order_ref.clone(),
            durable_key: name.to_owned(),
            site_location_id: key("site"),
            item_id: key("item"),
            quantity: Decimal::ONE,
            priority: 0,
            earliest_start_at: None,
            due_at: SchedTime(due_at),
            without_due_time: false,
            operations: operations.into_iter().collect(),
        });
        order_ref
    }

    /// Adds local days of 24 hours, the first of which starts at the origin.
    pub fn local_days(&mut self, count: u32) {
        self.snapshot
            .local_days
            .extend((0..i64::from(count)).map(|day| LocalDay {
                start_at: SchedTime(day * 86_400),
                end_at: SchedTime((day + 1) * 86_400),
                clock_change_at: None,
            }));
    }

    /// Adds a planned transfer of one unit without external parts.
    pub fn transfer(
        &mut self,
        name: &str,
        sites: [&ExtKey; 2],
        planned_dispatch_at: i64,
        transit_days: u32,
        due_at: i64,
    ) -> TransferRef {
        let transfer_ref = TransferRef::PlannedOrder(key(name));
        let [src, dst] = sites;
        self.snapshot.transfers.push(SchedTransfer {
            transfer_ref: transfer_ref.clone(),
            durable_key: name.to_owned(),
            item_id: key("item"),
            quantity: Decimal::ONE,
            src_site_location_id: src.clone(),
            dst_site_location_id: dst.clone(),
            planned_dispatch_at: Some(SchedTime(planned_dispatch_at)),
            transit_days,
            due_at: SchedTime(due_at),
            material_status: MaterialStatus::NotRequired,
        });
        transfer_ref
    }

    /// Adds a dependency between two operations or transfers.
    ///
    /// The edge adds to the routing chain and keeps its own lag.
    pub fn edge(
        &mut self,
        predecessor: impl Into<NodeKey>,
        successor: impl Into<NodeKey>,
        lag: EdgeLag,
    ) {
        self.snapshot.precedence_edges.push(PrecedenceEdge {
            predecessor: predecessor.into(),
            successor: successor.into(),
            lag,
        });
    }

    /// Returns the assembled snapshot without validation or normalization.
    pub fn build(self) -> SchedulingSnapshot {
        self.snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::{SnapshotBuilder, op_key, operation};
    use crate::{
        Direction, EdgeLag, MaterialConstraintMode, MaterialStatus, ResourceSelector, RunDuration,
        SchedTime, SchedulingSnapshot,
    };
    use rust_decimal::Decimal;

    #[test]
    fn daily_shifts_keep_breaks_and_repeat_at_midnight() -> Result<(), crate::SchedError> {
        let mut builder = SnapshotBuilder::default();
        builder.daily_shifts("split", 2, &[(0, 60), (90, 120)])?;
        assert!(matches!(
            builder.daily_shifts("overflow", 2, &[(0, i64::MAX)]),
            Err(err) if err.is_invalid_duration()
        ));
        let snapshot = builder.build();
        assert_eq!(snapshot.calendars.len(), 1);
        let pairs: Vec<_> = snapshot.calendars[0]
            .intervals
            .iter()
            .map(|i| (i.start_at.0, i.end_at.0))
            .collect();
        assert_eq!(
            pairs,
            [(0, 60), (90, 120), (86_400, 86_460), (86_490, 86_520)]
        );
        Ok(())
    }

    #[test]
    fn resource_json_describes_one_machine() -> serde_json::Result<()> {
        let mut builder = SnapshotBuilder::default();
        let cal = builder.calendar("open", &[(0, 4)]);
        builder.resource("saw", &cal);
        let snapshot = builder.build();
        let expected = serde_json::json!({
            "id": "saw",
            "durable_key": "saw",
            "resource_type": "WorkCenter",
            "site_location_id": "site",
            "calendar_id": "open",
            "efficiency_factor": "1"
        });
        assert_eq!(serde_json::to_value(&snapshot.resources[0])?, expected);
        assert_eq!(
            serde_json::from_value::<crate::Resource>(expected)?,
            snapshot.resources[0]
        );
        Ok(())
    }

    #[test]
    fn linked_orders_round_trip_through_json() -> serde_json::Result<()> {
        let mut builder = SnapshotBuilder::default();
        builder.config(Direction::Backward, MaterialConstraintMode::On, 172_800);
        let cal = builder.calendar("open", &[(0, 172_800)]);
        let days =
            builder.site_day_table("receiving", &[(0, 86_400, 60), (86_400, 172_800, 86_460)]);
        let saw = builder.resource("saw", &cal);
        let group = builder.group("shop", std::slice::from_ref(&saw));
        builder.bucket("first", 0, 86_400);
        let mut cut = operation(
            "cut",
            10,
            ResourceSelector::Specific(saw),
            RunDuration::FixedSeconds(120),
        );
        cut.base_setup_s = 30;
        cut.material_status = MaterialStatus::ReadyAt(SchedTime(60));
        let parts = builder.order("parts", 600, [cut]);
        let pack = operation(
            "pack",
            10,
            group,
            RunDuration::RatePerHour(Decimal::from(60)),
        );
        let goods = builder.order("goods", 100_000, [pack]);
        builder.edge(
            op_key(&parts, "cut"),
            op_key(&goods, "pack"),
            EdgeLag::WorkingDays {
                site_day_table_id: days,
                days: 1,
            },
        );
        let snapshot = builder.build();
        let decoded: SchedulingSnapshot = serde_json::from_slice(&serde_json::to_vec(&snapshot)?)?;
        assert_eq!(decoded, snapshot);
        Ok(())
    }
}
