//! Catalog records that clients can edit one at a time. Shared with the document builder.

/// The request that can add a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Insert {
    /// Only an import adds records.
    Never,
    /// POST adds a record with a new UUID.
    Post,
    /// PUT adds the record of the given key if it is missing.
    Put,
}

/// One editable table and its path. Records that no request adds cannot be deleted.
#[derive(Debug)]
pub(crate) struct Record {
    pub(crate) table: &'static str,
    /// Key columns in path order.
    pub(crate) key: &'static [&'static str],
    /// Columns to set on POST that later edits cannot change.
    pub(crate) fixed: &'static [&'static str],
    pub(crate) fields: &'static [&'static str],
    pub(crate) insert: Insert,
}

impl Record {
    /// Path of the table, without the key.
    pub(crate) fn path(&self) -> String {
        format!("/api/catalog/{}", self.table.replace('_', "-"))
    }

    /// Path of one record.
    pub(crate) fn key_path(&self) -> String {
        self.key
            .iter()
            .fold(self.path(), |path, key| format!("{path}/{{{key}}}"))
    }
}

/// Fields that change only costs. Such an edit needs no planning check.
pub(crate) const COST_FIELDS: &[&str] = &["unit_cost", "labor_rate", "overhead_rate"];

/// Table with the field `whole_units`. A change of it checks the stored quantities.
pub(crate) const UNIT_TYPE: &str = "unit_of_measure_type";

/// Table with the reliability of the vendors. No plan reads it.
pub(crate) const VENDOR_PERFORMANCE: &str = "vendor_performance";

pub(crate) const RECORDS: &[Record] = &[
    Record {
        table: UNIT_TYPE,
        key: &["id"],
        fixed: &[],
        fields: &["whole_units"],
        insert: Insert::Never,
    },
    Record {
        table: "item",
        key: &["id"],
        fixed: &[],
        fields: &["unit_cost"],
        insert: Insert::Never,
    },
    Record {
        table: "work_center",
        key: &["id"],
        fixed: &[],
        fields: &[
            "plan_capacity",
            "capacity_limit_pct",
            "labor_rate",
            "overhead_rate",
        ],
        insert: Insert::Never,
    },
    Record {
        table: "work_center_shift_calendar",
        key: &["work_center_id", "shift_calendar_id"],
        fixed: &[],
        fields: &[],
        insert: Insert::Put,
    },
    Record {
        table: "bom_operation",
        key: &["id"],
        fixed: &[],
        fields: &[
            "setup_time",
            "run_rate",
            "work_center_id",
            "optional",
            "operation_yield_pct",
        ],
        insert: Insert::Never,
    },
    Record {
        table: "bom_operation_line",
        key: &["id"],
        fixed: &[],
        fields: &[
            "quantity_per_unit",
            "component_yield_pct",
            "variable_consumption",
        ],
        insert: Insert::Never,
    },
    Record {
        table: "sched_resource",
        key: &["id"],
        fixed: &[],
        fields: &["efficiency_factor", "active", "shift_calendar_id"],
        insert: Insert::Never,
    },
    Record {
        table: "shift_calendar",
        key: &["id"],
        fixed: &["code"],
        fields: &["name", "active"],
        insert: Insert::Post,
    },
    Record {
        table: "shift_calendar_window",
        key: &["id"],
        fixed: &["shift_calendar_id"],
        fields: &["weekday", "start_time", "end_time", "duration_s"],
        insert: Insert::Post,
    },
    Record {
        table: "shift_calendar_exception",
        key: &["id"],
        fixed: &["shift_calendar_id"],
        fields: &["start_at", "end_at", "available", "reason"],
        insert: Insert::Post,
    },
    Record {
        table: "calendar",
        key: &["id"],
        fixed: &["code"],
        fields: &["name", "workday_mask", "active"],
        insert: Insert::Post,
    },
    Record {
        table: "calendar_exception",
        key: &["calendar_id", "exception_date"],
        fixed: &[],
        fields: &["working_day", "reason"],
        insert: Insert::Put,
    },
    Record {
        table: "location_calendar",
        key: &["site_location_id"],
        fixed: &[],
        fields: &["calendar_id"],
        insert: Insert::Put,
    },
    Record {
        table: "vendor_calendar",
        key: &["vendor_id"],
        fixed: &[],
        fields: &["calendar_id"],
        insert: Insert::Put,
    },
    Record {
        table: VENDOR_PERFORMANCE,
        key: &["vendor_id"],
        fixed: &[],
        fields: &[
            "on_time_pct",
            "days_late_low",
            "days_late_likely",
            "days_late_high",
        ],
        insert: Insert::Put,
    },
];
