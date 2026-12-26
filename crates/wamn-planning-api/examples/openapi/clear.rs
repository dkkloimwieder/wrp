use serde_json::{Value, json};

use super::{
    array,
    calls::{JSON, error_schema, response, write},
    complete, object,
};

/// The names of the counts with their rows.
const COUNTS: [(&str, &str); 21] = [
    ("sales_orders", "Sales orders. Their lines do not count."),
    ("forecasts", "Rows of demand_forecast."),
    ("purchase_orders", "Purchase orders."),
    ("work_orders", "Work orders."),
    ("transfer_orders", "Transfer orders."),
    (
        "firm_orders",
        "Firm planned orders, also cancelled and converted ones.",
    ),
    ("receipts", "Receipts."),
    ("production_records", "Production executions."),
    ("reservations", "Rows of allocation_line."),
    ("stock", "Rows of inventory, without the stock in process."),
    (
        "stock_in_process",
        "Rows of inventory that belong to an operation of a work order.",
    ),
    ("lots", "Lots."),
    (
        "mrp_runs",
        "MRP runs of each status, also those in progress.",
    ),
    (
        "schedules",
        "Scheduling runs of each status, also those in progress.",
    ),
    (
        "simulations",
        "Factory simulations of each status, also those in progress.",
    ),
    ("items", "Items."),
    ("boms", "BOMs."),
    ("sites", "Sites."),
    ("work_centers", "Work centers."),
    ("customers", "Customers."),
    ("vendors", "Vendors."),
];

fn counts(description: &str) -> Value {
    let mut fields = json!({});
    for (name, rows) in COUNTS {
        fields[name] = json!({"type":"integer","minimum":0,"description":rows});
    }
    let mut counts = complete(fields);
    counts["description"] = json!(description);
    counts
}

fn runs(description: &str) -> Value {
    let mut runs = array(complete(json!({
        "type":{"type":"string","enum":["mrp","schedule","simulation"],"description":"simulation is a factory simulation. An MRP run or a schedule that cannot publish has the type mrp or schedule."},
        "run_id":{"type":"string","format":"uuid"},
        "started_at":{"type":"string","format":"date-time"}
    })));
    runs["description"] = json!(description);
    runs
}

fn request() -> Value {
    object(
        json!({
            "clear":{"type":"string","enum":["all_items","everything"],"description":"all_items: all items with their BOMs, sources, policies and costs, all orders, stock, MRP runs, schedules and simulations. Sites, units, calendars, work centers, stations, customers, vendors and settings stay. everything: all data. The planning settings go back to their defaults. Only the time zone stays. More values follow. A value that does not work yet gives 422."},
            "stop_runs":{"type":"boolean","default":false,"description":"True also stops the runs in progress. False refuses the clear while there is one. A stopped MRP run or schedule stores and publishes nothing, but its calculation can still work for a while. A new run of the same type then gives 409 until it ends."},
            "expected":counts("The value of goes from the preview. If the clear would now delete more of one name, the answer is 409 and nothing is deleted. Fewer rows are not a reason to refuse. Send all names."),
            "confirm":{"type":"boolean","default":false,"description":"False returns the preview and changes nothing. True deletes."}
        }),
        &["clear"],
    )
}

pub(super) fn clear() -> Value {
    let goes = counts("Rows that go, or that went.");
    let stays = counts("Rows that stay, with the same names.");
    let answer = complete(json!({
        "done":{"type":"boolean","description":"False for a preview."},
        "goes":goes, "stays":stays,
        "runs":runs("Runs in progress that this clear stops, or that it stopped.")
    }));
    let mut post = write(
        "Delete all items or everything, so that a user can start again.",
        request(),
        answer,
    );
    post["description"] = json!(
        "Without confirm, the answer is a preview with the same form. Every clear also deletes all stored MRP runs and schedules. Nobody can undo a clear. One transaction deletes, and after an error nothing is deleted. A client disconnect does not stop it. After a clear, imports and the demo generators work at once. Generate each document after the clear and not before. The service keeps no copy of the deleted data."
    );
    let mut refused = error_schema(409, "");
    refused["description"] = json!(
        "A run in progress, data that changed after the preview, or a transaction conflict prevents the clear."
    );
    refused["properties"]["runs"] = runs(
        "The runs in progress. Present if a run refuses the clear, and with the new numbers after a change.",
    );
    refused["properties"]["goes"] =
        counts("The new numbers. Present if the data changed after the preview.");
    refused["properties"]["stays"] =
        counts("The new numbers. Present if the data changed after the preview.");
    post["responses"]["409"] = response(
        "Nothing was deleted. With goes: the data changed after the preview, so show the new numbers. With runs only: wait for the runs, or send stop_runs. Without both: an import or a download holds the data, so send the request again.",
        JSON,
        refused,
    );
    post
}
