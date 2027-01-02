// Each entry gives the readable name, SQL expression and required joins in dependency order.
pub(super) type Field = (&'static str, &'static str, &'static [&'static str]);

pub(crate) const FIRM_STATUSES: [&str; 4] = ["not_firmed", "firmed", "converted", "cancelled"];
pub(crate) const CLAIM: &str =
    "LEFT JOIN mrp_firm_planned_order f ON f.origin_planned_order_id=t.id";
pub(crate) const FIRM_STATUS: &str = "COALESCE(f.status,'not_firmed')";

// These fields appear on planned-order pages and only on request in CSV.
pub(crate) const FIRM_FIELDS: &[Field] = &[
    ("firm_status", FIRM_STATUS, &[CLAIM]),
    ("firm_planned_order.id", "f.id", &[CLAIM]),
    (
        "converted_purchase_order.id",
        "f.converted_purchase_order_id",
        &[CLAIM],
    ),
    (
        "converted_purchase_order.number",
        "po.number",
        &[
            CLAIM,
            "LEFT JOIN purchase_order po ON po.id=f.converted_purchase_order_id",
        ],
    ),
    (
        "converted_work_order.id",
        "f.converted_work_order_id",
        &[CLAIM],
    ),
    (
        "converted_work_order.number",
        "wo.number",
        &[
            CLAIM,
            "LEFT JOIN work_order wo ON wo.id=f.converted_work_order_id",
        ],
    ),
    (
        "converted_transfer_order.id",
        "f.converted_transfer_order_id",
        &[CLAIM],
    ),
    (
        "converted_transfer_order.number",
        "tr.number",
        &[
            CLAIM,
            "LEFT JOIN transfer_order tr ON tr.id=f.converted_transfer_order_id",
        ],
    ),
];

const ITEM: &str = "LEFT JOIN item i ON i.id=t.item_id";
const ITEM_NUMBER: Field = ("item.number", "i.number", &[ITEM]);
const ITEM_NAME: Field = ("item.name", "i.name", &[ITEM]);
const ITEM_UNIT: Field = (
    "item.base_uom.code",
    "u.code",
    &[
        ITEM,
        "LEFT JOIN unit_of_measure u ON u.uom_type_id=i.uom_type_id AND u.base",
    ],
);
const OP: &str = "LEFT JOIN sched_operation_schedule op ON (op.sched_run_id,op.id)=(t.sched_run_id,t.operation_schedule_id)";
const ORDER: &str =
    "LEFT JOIN sched_order o ON (o.sched_run_id,o.id)=(op.sched_run_id,op.sched_order_id)";
const WORK: &str = "LEFT JOIN work_order w ON w.id=o.work_order_id";
const FIRM: &str = "LEFT JOIN mrp_firm_planned_order f ON f.id=o.firm_planned_order_id";
const PLAN: &str = "LEFT JOIN mrp_planned_order p ON p.id=o.planned_order_id";
const ORDER_ITEM: &str = "LEFT JOIN item i ON i.id=o.item_id";
const DEMAND_LINE: &str =
    "LEFT JOIN work_order_operation_line l ON l.id=t.demand_work_order_operation_line_id";
const REQUIREMENT: &str =
    "LEFT JOIN mrp_requirement r ON (r.mrp_run_id,r.id)=(t.mrp_run_id,t.requirement_id)";
const GROUP: &str = "LEFT JOIN sched_resource_group g ON g.id=t.group_id";
const RESOURCE_JOIN: &str = "LEFT JOIN sched_resource res ON res.id=t.resource_id";
const RESOURCE: Field = ("resource.code", "res.code", &[RESOURCE_JOIN]);
const TRANSFER_KEY: Field = (
    "transfer.durable_key",
    "tr.durable_key",
    &[
        "LEFT JOIN sched_transfer tr ON (tr.sched_run_id,tr.id)=(t.sched_run_id,t.sched_transfer_id)",
    ],
);
const GROUP_CODE: Field = ("group.code", "g.code", &[GROUP]);
// A work center is a group or one station.
const CENTER_SITE: Field = (
    "work_center_site.number",
    "center_site.number",
    &[
        GROUP,
        RESOURCE_JOIN,
        "LEFT JOIN location center_site ON center_site.id=coalesce(g.site_location_id,res.site_location_id)",
    ],
);
const SITE: Field = (
    "site_location.number",
    "site.number",
    &["LEFT JOIN location site ON site.id=t.site_location_id"],
);
const WORK_CENTER: Field = (
    "work_center.number",
    "wc.number",
    &["LEFT JOIN work_center wc ON wc.id=t.work_center_id"],
);
const WORK_OP: &str = "LEFT JOIN work_order_operation wo ON wo.id=t.work_order_operation_id";
const BOM_OP: &str = "LEFT JOIN bom_operation bo ON bo.id=t.bom_operation_id";
const WORK_NUMBER: Field = ("work_order_operation.number", "wo.number", &[WORK_OP]);
const BOM_NUMBER: Field = ("bom_operation.number", "bo.number", &[BOM_OP]);

macro_rules! number {
    ($name:literal) => {
        number!($name, $name)
    };
    ($name:literal, $table:literal) => {
        related!($name, $table, "number")
    };
}

// Reuse exactly the same SQL for each step. Sorting and projection
// can then share joins even if the next step follows a parent row.
macro_rules! direct_join {
    ($name:literal, $table:expr) => {
        concat!(
            "LEFT JOIN ",
            $table,
            " ",
            $name,
            " ON ",
            $name,
            ".id=t.",
            $name,
            "_id"
        )
    };
}

macro_rules! related {
    ($name:literal, $table:expr, $field:literal) => {
        (
            concat!($name, ".", $field),
            concat!($name, ".", $field),
            &[direct_join!($name, $table)],
        )
    };
}

const CUSTOMER_NAME: Field = related!("customer", "customer", "name");

macro_rules! keys {
    ($out:ident, $name:literal, $alias:literal, [$($column:literal),+], $($join:expr),+ $(,)?) => {{
        const PATH: &[&str] = &[$($join),+];
        $($out.push((concat!($name, ".", $column), concat!($alias, ".", $column), PATH));)+
    }};
}

macro_rules! labels {
    ($out:ident, $name:literal, $alias:literal, $($join:expr),+ $(,)?) => {
        keys!($out, $name, $alias, ["number", "name"], $($join),+);
    };
}

fn lookup(out: &mut Vec<Field>, table: &str, column: &str) {
    macro_rules! lookups {
        ($($table:literal),*) => {
            match (table, column) {
                $(
                    ($table, "type_id") => keys!(out, "type", "type", ["code","name"],
                        direct_join!("type", concat!($table, "_type"))),
                    ($table, "status_id") => keys!(out, "status", "status", ["code","name"],
                        direct_join!("status", concat!($table, "_status"))),
                )*
                _ => {}
            }
        };
    }
    lookups!(
        "subsidiary",
        "location",
        "item",
        "work_center",
        "vendor",
        "customer",
        "bom",
        "bom_revision",
        "bom_operation",
        "bom_operation_line",
        "demand_pool",
        "allocation",
        "allocation_line",
        "purchase_order",
        "purchase_order_line",
        "purchase_order_line_release",
        "sales_order",
        "sales_order_line",
        "sales_order_line_release",
        "transfer_order",
        "transfer_order_line",
        "work_order",
        "work_order_operation",
        "work_order_operation_line",
        "receipt",
        "receipt_line",
        "lot",
        "inventory"
    );
    if column == "status_id" {
        macro_rules! open {
            ($($table:literal),*) => {
                match table {
                    $($table => out.push(related!("status", concat!($table, "_status"), "open")),)*
                    _ => {}
                }
            };
        }
        open!(
            "purchase_order",
            "purchase_order_line",
            "purchase_order_line_release",
            "sales_order",
            "sales_order_line",
            "sales_order_line_release",
            "transfer_order",
            "transfer_order_line",
            "work_order",
            "work_order_operation",
            "work_order_operation_line"
        );
    }
}

// Only the fixed readable list reaches this check. Dates, flags and line
// numbers keep their native order and cannot participate in text search.
pub(crate) fn is_text(name: &str) -> bool {
    !name.ends_with("_at")
        && !name.ends_with(".line_number")
        && name != "firm_planned_order.id"
        && !matches!(name, "status.open" | "requirement.need_date")
}

fn parent_keys(out: &mut Vec<Field>, table: &str, column: &str) {
    // Sales and purchasing have the same header, line and release paths.
    macro_rules! commercial {
        ($order:literal, $line:literal, $party:literal) => {{
            const PARTY: &str = concat!(
                "LEFT JOIN ",
                $party,
                " ON ",
                $party,
                ".id=",
                $order,
                ".",
                $party,
                "_id"
            );
            const SITE_JOIN: &str = concat!(
                "LEFT JOIN location site ON site.id=",
                $order,
                ".site_location_id"
            );
            if column == concat!($order, "_id") {
                const HEADER: &str = direct_join!($order, $order);
                keys!(out, $order, $order, ["issued_at", "closed_at"], HEADER);
                labels!(out, $party, $party, HEADER, PARTY);
                labels!(out, "site_location", "site", HEADER, SITE_JOIN);
            } else {
                const LINE: &str = direct_join!($line, $line);
                const HEADER: &str = concat!(
                    "LEFT JOIN ",
                    $order,
                    " ON ",
                    $order,
                    ".id=",
                    $line,
                    ".",
                    $order,
                    "_id"
                );
                const LINE_ITEM: &str = concat!("LEFT JOIN item i ON i.id=", $line, ".item_id");
                if $line == "sales_order_line" {
                    keys!(out, $line, $line, ["firmed_at"], LINE);
                }
                keys!(
                    out,
                    $line,
                    $line,
                    ["line_number", "promised_at", "requested_at", "closed_at"],
                    LINE
                );
                keys!(
                    out,
                    $order,
                    $order,
                    ["number", "issued_at", "closed_at"],
                    LINE,
                    HEADER
                );
                labels!(out, $party, $party, LINE, HEADER, PARTY);
                labels!(out, "site_location", "site", LINE, HEADER, SITE_JOIN);
                labels!(out, "item", "i", LINE, LINE_ITEM);
            }
        }};
    }
    match (table, column) {
        ("sales_order_line", "sales_order_id")
        | ("sales_order_line_release", "sales_order_line_id") => {
            commercial!("sales_order", "sales_order_line", "customer")
        }
        ("purchase_order_line", "purchase_order_id")
        | ("purchase_order_line_release", "purchase_order_line_id") => {
            commercial!("purchase_order", "purchase_order_line", "vendor")
        }
        ("production_execution_operation", "production_execution_id") => {
            const HEADER: &str = direct_join!("production_execution", "production_execution");
            keys!(
                out,
                "production_execution",
                "production_execution",
                ["started_at", "ended_at"],
                HEADER
            );
            labels!(
                out,
                "site_location",
                "site",
                HEADER,
                "LEFT JOIN location site ON site.id=production_execution.site_location_id"
            );
        }
        ("work_order_operation", "work_order_id") => {
            const HEADER: &str = direct_join!("work_order", "work_order");
            keys!(
                out,
                "work_order",
                "work_order",
                [
                    "issued_at",
                    "planned_start_at",
                    "planned_end_at",
                    "required_completion_at"
                ],
                HEADER
            );
            labels!(
                out,
                "site_location",
                "site",
                HEADER,
                "LEFT JOIN location site ON site.id=work_order.site_location_id"
            );
            labels!(
                out,
                "item",
                "i",
                HEADER,
                "LEFT JOIN item i ON i.id=work_order.item_id"
            );
            labels!(
                out,
                "bom",
                "bom",
                HEADER,
                "LEFT JOIN bom ON bom.id=work_order.bom_id"
            );
        }
        (
            "work_order_operation_line"
            | "production_execution_operation"
            | "inventory"
            | "sched_work_order_operation_policy"
            | "sched_work_order_operation_resource_req",
            "work_order_operation_id",
        ) => {
            const HEADER: &str = "LEFT JOIN work_order ON work_order.id=wo.work_order_id";
            keys!(
                out,
                "work_order_operation",
                "wo",
                ["line_number", "planned_start_at", "planned_end_at"],
                WORK_OP
            );
            keys!(
                out,
                "work_order",
                "work_order",
                [
                    "number",
                    "issued_at",
                    "planned_start_at",
                    "planned_end_at",
                    "required_completion_at"
                ],
                WORK_OP,
                HEADER
            );
            if table != "production_execution_operation" {
                labels!(
                    out,
                    "work_center",
                    "wc",
                    WORK_OP,
                    "LEFT JOIN work_center wc ON wc.id=wo.work_center_id"
                );
            }
            if !matches!(table, "inventory" | "production_execution_operation") {
                labels!(
                    out,
                    "site_location",
                    "site",
                    WORK_OP,
                    HEADER,
                    "LEFT JOIN location site ON site.id=work_order.site_location_id"
                );
            }
            if !matches!(table, "inventory" | "work_order_operation_line") {
                labels!(
                    out,
                    "item",
                    "i",
                    WORK_OP,
                    HEADER,
                    "LEFT JOIN item i ON i.id=work_order.item_id"
                );
            }
        }
        ("bom_operation_line", "bom_operation_id") => {
            const REV: &str = "LEFT JOIN bom_revision br ON br.id=bo.bom_revision_id";
            keys!(out, "bom_operation", "bo", ["line_number"], BOM_OP);
            keys!(
                out,
                "bom_revision",
                "br",
                ["number", "revision"],
                BOM_OP,
                REV
            );
            labels!(
                out,
                "bom",
                "bom",
                BOM_OP,
                REV,
                "LEFT JOIN bom ON bom.id=br.bom_id"
            );
            labels!(
                out,
                "site_location",
                "site",
                BOM_OP,
                REV,
                "LEFT JOIN location site ON site.id=br.site_location_id"
            );
            labels!(
                out,
                "work_center",
                "wc",
                BOM_OP,
                "LEFT JOIN work_center wc ON wc.id=bo.work_center_id"
            );
            labels!(
                out,
                "location",
                "location",
                BOM_OP,
                "LEFT JOIN location ON location.id=bo.location_id"
            );
        }
        ("bom_operation", "bom_revision_id") => {
            const REV: &str = direct_join!("bom_revision", "bom_revision");
            labels!(
                out,
                "bom",
                "bom",
                REV,
                "LEFT JOIN bom ON bom.id=bom_revision.bom_id"
            );
            labels!(
                out,
                "site_location",
                "site",
                REV,
                "LEFT JOIN location site ON site.id=bom_revision.site_location_id"
            );
        }
        ("inventory", "bom_revision_id") => {
            const REV: &str = direct_join!("bom_revision", "bom_revision");
            labels!(
                out,
                "bom",
                "bom",
                REV,
                "LEFT JOIN bom ON bom.id=bom_revision.bom_id"
            );
        }
        ("inventory", "location_id") => {
            labels!(
                out,
                "site_location",
                "site",
                direct_join!("location", "location"),
                "LEFT JOIN location site ON site.id=location.site_location_id"
            );
        }
        ("transfer_order_line", "transfer_order_id") => {
            const HEADER: &str = direct_join!("transfer_order", "transfer_order");
            keys!(
                out,
                "transfer_order",
                "transfer_order",
                ["issued_at", "delivery_at", "dispatch_at"],
                HEADER
            );
            labels!(
                out,
                "src_site_location",
                "src_site_location",
                HEADER,
                "LEFT JOIN location src_site_location ON src_site_location.id=transfer_order.src_site_location_id"
            );
            labels!(
                out,
                "dst_site_location",
                "dst_site_location",
                HEADER,
                "LEFT JOIN location dst_site_location ON dst_site_location.id=transfer_order.dst_site_location_id"
            );
        }
        ("allocation_line", "allocation_id") => {
            const HEADER: &str = direct_join!("allocation", "allocation");
            keys!(
                out,
                "allocation",
                "allocation",
                ["expires_at", "created_at"],
                HEADER
            );
            labels!(
                out,
                "site_location",
                "site",
                HEADER,
                "LEFT JOIN location site ON site.id=allocation.site_location_id"
            );
        }
        ("receipt_line", "receipt_id") => {
            const HEADER: &str = direct_join!("receipt", "receipt");
            keys!(out, "receipt", "receipt", ["receipt_at"], HEADER);
            labels!(
                out,
                "site_location",
                "site",
                HEADER,
                "LEFT JOIN location site ON site.id=receipt.site_location_id"
            );
            keys!(
                out,
                "purchase_order",
                "po",
                ["number"],
                HEADER,
                "LEFT JOIN purchase_order po ON po.id=receipt.purchase_order_id"
            );
            keys!(
                out,
                "transfer_order",
                "tr",
                ["number"],
                HEADER,
                "LEFT JOIN transfer_order tr ON tr.id=receipt.transfer_order_id"
            );
        }
        _ => {}
    }
}

// Only join through IDs that survive grouping. The same ID names have the
// same targets across catalog and operations, except for status and type.
pub(crate) fn sort_fields<'a>(
    table: &str,
    columns: impl Iterator<Item = &'a str> + Clone,
) -> Vec<Field> {
    let inputs =
        super::tables::CATALOG.contains(&table) || super::tables::OPERATIONS.contains(&table);
    let mut result = Vec::<Field>::new();
    for column in columns.clone() {
        parent_keys(&mut result, table, column);
        let field: Field = match column {
            "item_id" => {
                result.extend([ITEM_NUMBER, ITEM_UNIT, ("item.name", "i.name", &[ITEM])]);
                continue;
            }
            "status_id" | "type_id" => {
                lookup(&mut result, table, column);
                continue;
            }
            "lot_id" => {
                const LOT: &str = "LEFT JOIN lot ON lot.id=t.lot_id";
                keys!(result, "lot", "lot", ["id", "expiration_at"], LOT);
                continue;
            }
            "subsidiary_id" => number!("subsidiary"),
            "location_id" => number!("location"),
            "vendor_id" => number!("vendor"),
            "customer_id" => number!("customer"),
            "demand_pool_id" => number!("demand_pool"),
            "bom_id" => number!("bom"),
            "bom_revision_id" => number!("bom_revision"),
            "bom_operation_line_id" => number!("bom_operation_line"),
            "purchase_order_id" => number!("purchase_order"),
            "purchase_order_line_id" => number!("purchase_order_line"),
            "purchase_order_line_release_id" => number!("purchase_order_line_release"),
            "sales_order_id" => number!("sales_order"),
            "sales_order_line_id" => number!("sales_order_line"),
            "transfer_order_id" => number!("transfer_order"),
            "transfer_order_line_id" => number!("transfer_order_line"),
            "receipt_id" => number!("receipt"),
            "work_order_id" => number!("work_order"),
            "allocation_id" => number!("allocation"),
            "production_execution_id" => number!("production_execution"),
            "uom_id" => related!("uom", "unit_of_measure", "code"),
            "stock_uom_id" => related!("stock_uom", "unit_of_measure", "code"),
            "weight_uom_id" => related!("weight_uom", "unit_of_measure", "code"),
            "purchase_uom_id" => related!("purchase_uom", "unit_of_measure", "code"),
            "sales_uom_id" => related!("sales_uom", "unit_of_measure", "code"),
            "consumption_uom_id" => related!("consumption_uom", "unit_of_measure", "code"),
            "site_location_id" => SITE,
            "work_center_id" => WORK_CENTER,
            "work_order_operation_id" => WORK_NUMBER,
            "bom_operation_id" => BOM_NUMBER,
            "parent_location_id" => number!("parent_location", "location"),
            "src_site_location_id" => number!("src_site_location", "location"),
            "dst_site_location_id" => number!("dst_site_location", "location"),
            "parent_subsidiary_id" => number!("parent_subsidiary", "subsidiary"),
            "origin_receipt_line_id" => number!("origin_receipt_line", "receipt_line"),
            "supply_purchase_order_line_id" => {
                number!("supply_purchase_order_line", "purchase_order_line")
            }
            "supply_purchase_order_line_release_id" => number!(
                "supply_purchase_order_line_release",
                "purchase_order_line_release"
            ),
            "supply_work_order_id" => number!("supply_work_order", "work_order"),
            "supply_transfer_order_line_id" => {
                number!("supply_transfer_order_line", "transfer_order_line")
            }
            "demand_sales_order_line_id" => number!("demand_sales_order_line", "sales_order_line"),
            "demand_sales_order_line_release_id" => number!(
                "demand_sales_order_line_release",
                "sales_order_line_release"
            ),
            "demand_work_order_operation_line_id" => number!(
                "demand_work_order_operation_line",
                "work_order_operation_line"
            ),
            "demand_transfer_order_line_id" => {
                number!("demand_transfer_order_line", "transfer_order_line")
            }
            "uom_type_id" => related!("uom_type", "unit_of_measure_type", "code"),
            "requirement_id" if inputs => related!("requirement", "operation_requirement", "code"),
            "inventory_type_id" => related!("inventory_type", "inventory_type", "code"),
            "calendar_id" => related!("calendar", "calendar", "code"),
            // A source has no number of its own.
            "item_source_id" if table == "item_standard_cost" => {
                related!("item_source", "item_source", "source_type")
            }
            "shift_calendar_id" if inputs => related!("shift_calendar", "shift_calendar", "code"),
            _ => continue,
        };
        result.push(field);
        let label = match column {
            "site_location_id" => ("site_location.name", "site.name"),
            "work_center_id" => ("work_center.name", "wc.name"),
            "src_site_location_id" => ("src_site_location.name", "src_site_location.name"),
            "dst_site_location_id" => ("dst_site_location.name", "dst_site_location.name"),
            "parent_location_id" => ("parent_location.name", "parent_location.name"),
            "location_id" => ("location.name", "location.name"),
            "vendor_id" => ("vendor.name", "vendor.name"),
            "customer_id" => ("customer.name", "customer.name"),
            "bom_id" => ("bom.name", "bom.name"),
            "inventory_type_id" => ("inventory_type.name", "inventory_type.name"),
            "uom_type_id" => ("uom_type.name", "uom_type.name"),
            "calendar_id" => ("calendar.name", "calendar.name"),
            "shift_calendar_id" => ("shift_calendar.name", "shift_calendar.name"),
            "demand_pool_id" => ("demand_pool.name", "demand_pool.name"),
            "subsidiary_id" => ("subsidiary.name", "subsidiary.name"),
            _ => continue,
        };
        result.push((label.0, label.1, field.2));
    }
    if table == "mrp_planned_order" && columns.clone().any(|c| c == "id") {
        result.extend(
            FIRM_FIELDS.iter().copied().filter(|(name, _, _)| {
                !name.starts_with("converted_") || name.ends_with(".number")
            }),
        );
    }
    if !inputs {
        for field in fields_for(table, |id| columns.clone().any(|name| name == id)) {
            if result.iter().any(|f| f.0 == field.0) {
                continue;
            }
            result.push(field);
            // The scheduled order owns the item on schedules and bookings.
            match field.0 {
                "item.number" => result.push(("item.name", "i.name", field.2)),
                "work_center.number" => result.push(("work_center.name", "wc.name", field.2)),
                "order.number_or_type" => result.push(("work_order.number", "w.number", field.2)),
                "requirement.item.number" => {
                    result.push(("requirement.item.name", "i.name", field.2))
                }
                _ => {}
            }
        }
    }
    result
}

pub(crate) fn fields(table: &str) -> Vec<Field> {
    fields_for(table, |_| true)
}

// Keep the CSV column order. A grouped sort can use a path only when the
// group retains every column the join reads from the base row, including run IDs.
fn fields_for(table: &str, has: impl Fn(&str) -> bool) -> Vec<Field> {
    let mut result = Vec::new();
    let mut add = |ids: &[&str], fields: &[Field]| {
        if ids.iter().all(|id| has(id)) {
            result.extend_from_slice(fields);
        }
    };
    macro_rules! add_number {
        ($name:literal $(, $target:literal)?) => {
            add(&[concat!($name, "_id")], &[number!($name $(, $target)?)])
        };
    }
    if matches!(
        table,
        "mrp_requirement"
            | "mrp_supply"
            | "mrp_action_message"
            | "mrp_planned_order"
            | "mrp_firm_planned_order"
            | "mrp_firm_planned_order_line"
            | "sched_order"
            | "sched_transfer"
    ) {
        add(&["item_id"], &[ITEM_NUMBER, ITEM_UNIT]);
        // A transfer names its two sites below.
        if table != "sched_transfer" {
            add(&["site_location_id"], &[SITE]);
        }
        if !matches!(table, "sched_order" | "sched_transfer") {
            add_number!("demand_pool");
        }
    }
    match table {
        "mrp_run" => add_number!("subsidiary"),
        "mrp_planned_order" | "mrp_firm_planned_order" => {
            add_number!("vendor");
            add_number!("src_site_location", "location");
            add_number!("bom");
            add_number!("bom_revision");
            if table == "mrp_firm_planned_order" {
                add_number!("converted_purchase_order", "purchase_order");
                add_number!("converted_work_order", "work_order");
                add_number!("converted_transfer_order", "transfer_order");
            }
        }
        "mrp_requirement" => {
            add_number!("demand_sales_order_line", "sales_order_line");
            add_number!(
                "demand_sales_order_line_release",
                "sales_order_line_release"
            );
            add_number!("demand_transfer_order_line", "transfer_order_line");
            add(
                &["demand_work_order_operation_line_id"],
                &[
                    (
                        "demand_work_order_operation_line.number",
                        "l.number",
                        &[DEMAND_LINE],
                    ),
                    (
                        "demand_work_order.number",
                        "w.number",
                        &[
                            DEMAND_LINE,
                            "LEFT JOIN work_order_operation wo ON wo.id=l.work_order_operation_id",
                            "LEFT JOIN work_order w ON w.id=wo.work_order_id",
                        ],
                    ),
                ],
            );
        }
        "mrp_supply" => {
            add_number!("purchase_order_line");
            add_number!("purchase_order_line_release");
            add_number!("work_order");
            add_number!("transfer_order_line");
        }
        "mrp_pegging" => {
            add_number!("allocation_line");
            add(
                &["mrp_run_id", "requirement_id"],
                &[
                    (
                        "requirement.item.number",
                        "i.number",
                        &[REQUIREMENT, "LEFT JOIN item i ON i.id=r.item_id"],
                    ),
                    ("requirement.need_date", "r.need_date", &[REQUIREMENT]),
                ],
            );
            add(
                &["mrp_run_id", "supply_id"],
                &[(
                    "supply.supply_type",
                    "s.supply_type",
                    &["LEFT JOIN mrp_supply s ON (s.mrp_run_id,s.id)=(t.mrp_run_id,t.supply_id)"],
                )],
            );
        }
        "equipment" | "sched_resource_group" | "sched_resource" => {
            add(&["site_location_id"], &[SITE]);
            add(&["work_center_id"], &[WORK_CENTER]);
            if table == "sched_resource" {
                add_number!("equipment");
                add_number!("employee");
                add(
                    &["shift_calendar_id"],
                    &[(
                        "shift_calendar.code",
                        "cal.code",
                        &["LEFT JOIN shift_calendar cal ON cal.id=t.shift_calendar_id"],
                    )],
                );
            }
        }
        "sched_site_policy" => add(&["site_location_id"], &[SITE]),
        "sched_resource_group_member" => {
            add(&["group_id"], &[GROUP_CODE]);
            add(&["resource_id"], &[RESOURCE]);
            add(&["site_location_id"], &[SITE]);
        }
        "sched_resource_capability"
        | "sched_bom_operation_req_capability"
        | "sched_work_order_operation_req_capability"
        | "sched_capacity_load_capability" => {
            if table == "sched_resource_capability" {
                add(&["resource_id"], &[RESOURCE]);
            }
            add(
                &["capability_id"],
                &[(
                    "capability.code",
                    "cap.code",
                    &["LEFT JOIN sched_capability cap ON cap.id=t.capability_id"],
                )],
            );
        }
        "sched_setup_matrix" => {
            add(&["resource_id"], &[RESOURCE]);
            add(&["group_id"], &[GROUP_CODE]);
            add(
                &["from_setup_family_id"],
                &[(
                    "from_setup_family.code",
                    "a.code",
                    &["LEFT JOIN sched_setup_family a ON a.id=t.from_setup_family_id"],
                )],
            );
            add(
                &["to_setup_family_id"],
                &[(
                    "to_setup_family.code",
                    "b.code",
                    &["LEFT JOIN sched_setup_family b ON b.id=t.to_setup_family_id"],
                )],
            );
        }
        "sched_bom_operation_policy"
        | "sched_work_order_operation_policy"
        | "sched_bom_operation_resource_req"
        | "sched_work_order_operation_resource_req" => {
            if table.starts_with("sched_bom") {
                add(&["bom_operation_id"], &[BOM_NUMBER]);
            } else {
                add(&["work_order_operation_id"], &[WORK_NUMBER]);
            }
            if table.ends_with("_policy") {
                add(
                    &["setup_family_id"],
                    &[(
                        "setup_family.code",
                        "sf.code",
                        &["LEFT JOIN sched_setup_family sf ON sf.id=t.setup_family_id"],
                    )],
                );
            } else {
                add(&["resource_id"], &[RESOURCE]);
                add(&["group_id"], &[GROUP_CODE]);
            }
        }
        "sched_order" => add_number!("work_order"),
        "sched_transfer" => {
            add_number!("src_site_location", "location");
            add_number!("dst_site_location", "location");
            add_number!("transfer_order_line");
            add(
                &["transfer_order_line_id"],
                &[(
                    "transfer_order.number",
                    "transfer_order.number",
                    &[
                        direct_join!("transfer_order_line", "transfer_order_line"),
                        "LEFT JOIN transfer_order ON transfer_order.id=transfer_order_line.transfer_order_id",
                    ],
                )],
            );
        }
        "sched_operation_schedule" => {
            const OWNER: &str = "LEFT JOIN sched_order o ON (o.sched_run_id,o.id)=(t.sched_run_id,t.sched_order_id)";
            const CENTER: &str =
                "LEFT JOIN work_center wc ON wc.id=coalesce(wo.work_center_id,bo.work_center_id)";
            add(&["work_order_operation_id"], &[WORK_NUMBER]);
            add(&["bom_operation_id"], &[BOM_NUMBER]);
            add(
                &["sched_run_id", "sched_order_id"],
                &[
                    (
                        "order.number_or_type",
                        "coalesce(w.number,f.order_type,p.order_type)",
                        &[OWNER, WORK, FIRM, PLAN],
                    ),
                    ("item.number", "i.number", &[OWNER, ORDER_ITEM]),
                ],
            );
            add(
                &["work_order_operation_id", "bom_operation_id"],
                &[(
                    "work_center.number",
                    "wc.number",
                    &[WORK_OP, BOM_OP, CENTER],
                )],
            );
        }
        "sched_resource_booking" => {
            add(&["resource_id"], &[RESOURCE]);
            add(&["group_id"], &[GROUP_CODE]);
            add(
                &["sched_run_id", "operation_schedule_id"],
                &[
                    (
                        "order.number_or_type",
                        "coalesce(w.number,f.order_type,p.order_type)",
                        &[OP, ORDER, WORK, FIRM, PLAN],
                    ),
                    ("item.number", "i.number", &[OP, ORDER, ORDER_ITEM]),
                    ("operation_schedule.line_number", "op.line_number", &[OP]),
                ],
            );
        }
        "sched_capacity_load" | "sched_exception_message" | "sched_center_day" => {
            add(&["resource_id"], &[RESOURCE]);
            add(&["group_id"], &[GROUP_CODE]);
            if table == "sched_center_day" {
                add(&["group_id", "resource_id"], &[CENTER_SITE]);
            }
        }
        "sched_start_reason" => {
            add(
                &["sched_run_id", "operation_schedule_id"],
                &[
                    (
                        "order.number_or_type",
                        "coalesce(w.number,f.order_type,p.order_type)",
                        &[OP, ORDER, WORK, FIRM, PLAN],
                    ),
                    ("item.number", "i.number", &[OP, ORDER, ORDER_ITEM]),
                    ("item.name", "i.name", &[OP, ORDER, ORDER_ITEM]),
                    ("operation_schedule.line_number", "op.line_number", &[OP]),
                ],
            );
            add(&["sched_run_id", "sched_transfer_id"], &[TRANSFER_KEY]);
            add_number!("holder_item", "item");
            add(
                &["holder_item_id"],
                &[related!("holder_item", "item", "name")],
            );
        }
        "sched_gap" => {
            add(&["resource_id"], &[RESOURCE]);
            add_number!("next_item", "item");
            add(&["next_item_id"], &[related!("next_item", "item", "name")]);
            add(
                &["resource_id"],
                &[(
                    CENTER_SITE.0,
                    CENTER_SITE.1,
                    &[
                        RESOURCE_JOIN,
                        "LEFT JOIN location center_site ON center_site.id=res.site_location_id",
                    ],
                )],
            );
        }
        "sched_sale" => {
            add(&["item_id"], &[ITEM_NUMBER, ITEM_NAME, ITEM_UNIT]);
            add(&["site_location_id"], &[SITE]);
            add_number!("customer");
            add(&["customer_id"], &[CUSTOMER_NAME]);
            add_number!("sales_order");
            add_number!("sales_order_line");
        }
        "sched_holder" => {
            // An operation names its order too.
            const HOLDER_ORDER: &str = "LEFT JOIN sched_order o ON (o.sched_run_id,o.id)=(t.sched_run_id,coalesce(t.sched_order_id,op.sched_order_id))";
            add(&["item_id"], &[ITEM_NUMBER, ITEM_NAME, ITEM_UNIT]);
            add(&["site_location_id"], &[SITE]);
            add(
                &["sched_run_id", "sched_order_id", "operation_schedule_id"],
                &[("order.durable_key", "o.durable_key", &[OP, HOLDER_ORDER])],
            );
            add(
                &["sched_run_id", "operation_schedule_id"],
                &[("operation_schedule.line_number", "op.line_number", &[OP])],
            );
            add(&["sched_run_id", "sched_transfer_id"], &[TRANSFER_KEY]);
            add(&["group_id"], &[GROUP_CODE]);
            add(&["resource_id"], &[RESOURCE]);
            add(&["group_id", "resource_id"], &[CENTER_SITE]);
        }
        "sched_holder_sale" => {
            const SALE: &str =
                "LEFT JOIN sched_sale s ON (s.sched_run_id,s.id)=(t.sched_run_id,t.sched_sale_id)";
            const SALE_ITEM: &str = "LEFT JOIN item i ON i.id=s.item_id";
            add_number!("customer");
            add(&["customer_id"], &[CUSTOMER_NAME]);
            add(
                &["sched_run_id", "sched_sale_id"],
                &[
                    (
                        "sales_order_line.number",
                        "l.number",
                        &[
                            SALE,
                            "LEFT JOIN sales_order_line l ON l.id=s.sales_order_line_id",
                        ],
                    ),
                    ("item.number", "i.number", &[SALE, SALE_ITEM]),
                    ("item.name", "i.name", &[SALE, SALE_ITEM]),
                ],
            );
        }
        _ => {}
    }
    result
}
