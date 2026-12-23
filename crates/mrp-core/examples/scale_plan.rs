//! Run with `cargo run --release -p mrp-core --example scale_plan --features test-util -- SNAPSHOT PERCENT`.
//! SNAPSHOT is the `snapshot` member of the file written by `wamn-mrp` with
//! `--snapshot-file`. With `DATABASE_URL` set to the seeded demo database, run
//! ```sh
//! wamn-mrp simulate --snapshot-at 2026-01-05T08:00:00Z --snapshot-file demo.json && jq '.snapshot' demo.json > snapshot.json
//! ```
//! At 100%, quantities pass through without multiplication. Scaling down a
//! partly reserved sales line can fail validation if its unchanged reservation
//! exceeds the reduced quantity.
//!
//! Pass --compact before the output mode to skip conversion to owned rows.
//! Defaults to streaming the complete result through sha256sum. Use --time-only
//! to skip serialization or --json to write just the JSON to stdout.
//!
//! SHA-256 of the ordered JSON for snapshot2.json at f3948a6
//! ```text
//!  5%  7e98988c0a7705004f0f654d0ce689afefee0753647625bb274266acc1d5700a
//! 10%  5f663d742fe430a4ca41fc9a55635815320dd37432f51ea5c851a42eddf72ff6
//! 20%  7366a41cdf108489ca5bc3f9d2f9bb3d903ff72a1aa5ed6d97476b63dffc3cec
//! ```

use std::error::Error;
use std::io::{self, BufWriter, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

use mrp_core::{PlanningSnapshot, fixture::plan_compact_with_stages};
use rust_decimal::Decimal;

fn write_json(result: &impl serde::Serialize, out: impl Write) -> io::Result<()> {
    let mut writer = BufWriter::with_capacity(256 * 1024, out);
    serde_json::to_writer(&mut writer, result)?;
    writer.flush()
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("missing snapshot path")?;
    let percent: u32 = args.next().ok_or("missing percent")?.parse()?;
    let mut args = args.peekable();
    let compact = args.next_if(|a| a == "--compact").is_some();
    let mode = args.next();
    if !matches!(mode.as_deref(), None | Some("--time-only" | "--json")) || args.next().is_some() {
        return Err("expected SNAPSHOT PERCENT [--compact] [--time-only | --json]".into());
    }
    let mut snapshot: PlanningSnapshot = serde_json::from_slice(&std::fs::read(path)?)?;
    if percent != 100 {
        let factor = Decimal::new(percent.into(), 2);
        for qty in snapshot
            .demands
            .iter_mut()
            .map(|d| &mut d.quantity)
            .chain(snapshot.opening_stock.iter_mut().map(|s| &mut s.free_qty))
            .chain(snapshot.supplies.iter_mut().map(|s| &mut s.remaining_qty))
        {
            *qty = qty.checked_mul(factor).ok_or("quantity overflow")?;
        }
    }

    let start = Instant::now();
    let mut last = start;
    let result = plan_compact_with_stages(&snapshot, |stage| {
        let now = Instant::now();
        eprintln!("{stage} {:.6}s", (now - last).as_secs_f64());
        last = now;
    })?;
    let (body, pages) = mrp_core::fixture::requirement_storage(&result);
    eprintln!("requirement body={body} bytes pages={pages} bytes");
    for (name, (body, pages)) in ["order", "peg"]
        .into_iter()
        .zip(mrp_core::fixture::order_and_peg_storage(&result))
    {
        eprintln!("{name} body={body} bytes pages={pages} bytes");
    }
    let counts = format!(
        "orders={} requirements={} pegs={} messages={} order_loads={} capacity_loads={}",
        result.planned_orders().len(),
        result.requirements().len(),
        result.peggings().len(),
        result.actions().len(),
        result.planned_order_loads().len(),
        result.capacity_loads().len(),
    );
    if compact {
        report(&result, &counts, percent, start, mode.as_deref())
    } else {
        report(
            &result.into_owned(),
            &counts,
            percent,
            start,
            mode.as_deref(),
        )
    }
}

fn report(
    result: &impl serde::Serialize,
    counts: &str,
    percent: u32,
    start: Instant,
    mode: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    eprintln!(
        "{percent}% plan {:.6}s {counts}",
        start.elapsed().as_secs_f64()
    );
    if let Some(peak) = std::fs::read_to_string("/proc/self/status")?
        .lines()
        .find(|line| line.starts_with("VmHWM:"))
    {
        eprintln!("{peak}");
    }

    match mode {
        Some("--time-only") => (),
        Some("--json") => write_json(result, io::stdout().lock())?,
        _ => {
            let mut child = Command::new("sha256sum").stdin(Stdio::piped()).spawn()?;
            let written = write_json(result, child.stdin.take().ok_or("missing sha256sum pipe")?);
            let status = child.wait()?;
            written?;
            if !status.success() {
                return Err(format!("sha256sum failed with {status}").into());
            }
        }
    }
    Ok(())
}
