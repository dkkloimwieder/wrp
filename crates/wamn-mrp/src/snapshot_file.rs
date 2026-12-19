//! Optional versioned JSON snapshots for replay with [mrp_core::plan].

use std::io::{Read, Write};

use mrp_core::{PlanningResult, PlanningSnapshot};
use serde::{Deserialize, Serialize};

use crate::{Error, Extracted, error};

const FORMAT_VERSION: u64 = 1;

#[derive(Deserialize)]
struct Header {
    format_version: u64,
}

#[derive(Serialize, Deserialize)]
struct Document<T> {
    format_version: u64,
    base_acceptance_seq: i64,
    snapshot: T,
}

/// Writes the planning snapshot and acceptance counter as compact JSON.
///
/// Preserves extraction order and omits extraction warnings.
///
/// # Errors
///
/// Returns an error if serialization, writing or flushing fails.
pub fn write(mut writer: impl Write, extracted: &Extracted) -> Result<(), Error> {
    let document = Document {
        format_version: FORMAT_VERSION,
        base_acceptance_seq: extracted.base_acceptance_seq,
        snapshot: &extracted.snapshot,
    };
    serde_json::to_writer(&mut writer, &document).map_err(error::snapshot_json)?;
    writer.flush().map_err(error::snapshot_io)
}

/// Reads one snapshot document for replay, with an empty warnings list.
///
/// Buffers the document through EOF to check the version before decoding the
/// snapshot. Decimal quantities must be JSON strings to preserve precision.
///
/// # Errors
///
/// Returns an error for unsupported versions, malformed documents or I/O failures.
pub fn read(mut reader: impl Read) -> Result<Extracted, Error> {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map_err(error::snapshot_io)?;
    // Check the version independently of field order and payload schema.
    // A future version may have no fields in common with v1 beyond this one.
    let header: Header = serde_json::from_slice(&bytes).map_err(error::snapshot_json)?;
    if header.format_version != FORMAT_VERSION {
        return Err(error::unsupported_snapshot_version(header.format_version));
    }
    let document: Document<PlanningSnapshot> =
        serde_json::from_slice(&bytes).map_err(error::snapshot_json)?;
    Ok(Extracted {
        base_acceptance_seq: document.base_acceptance_seq,
        snapshot: document.snapshot,
        warnings: Vec::new(),
    })
}

/// Reads a snapshot document and returns its inputs and computed plan.
///
/// # Errors
///
/// Propagates [read] failures and reports [mrp_core::plan] failures through
/// [Error::is_planning_error] with the original [mrp_core::PlanError] as the source.
pub fn replay(reader: impl Read) -> Result<(Extracted, PlanningResult), Error> {
    let extracted = read(reader)?;
    let result = mrp_core::plan(&extracted.snapshot)?;
    Ok((extracted, result))
}
