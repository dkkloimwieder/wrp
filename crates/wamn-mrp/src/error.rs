//! Failures reported by the database layer.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

/// A database operation failure with a capture-site backtrace.
#[derive(Debug)]
pub struct Error {
    kind: Kind,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum Kind {
    #[error("unknown or unrelated {0} {1}")]
    Unknown(&'static str, String),
    #[error("{0} is not open")]
    Closed(&'static str),
    #[error("unit does not belong to the item's quantity family")]
    WrongUom,
    #[error("location is outside the site or unsuitable for stock")]
    Location,
    #[error("insufficient available stock on inventory {0}")]
    Stock(String),
    #[error("inventory item does not match the work order input")]
    Item,
    #[error("inventory and input belong to different demand pools")]
    Pool,
    #[error("quantity must be positive and representable in the posting units")]
    Quantity,
    #[error("database operation failed: {0}")]
    Database(sqlx::Error),
}

fn capture(kind: Kind) -> Error {
    Error {
        kind,
        backtrace: Backtrace::capture(),
    }
}

pub(crate) fn unknown(entity: &'static str, id: impl fmt::Display) -> Error {
    capture(Kind::Unknown(entity, id.to_string()))
}

pub(crate) fn closed(entity: &'static str) -> Error {
    capture(Kind::Closed(entity))
}

pub(crate) fn wrong_uom() -> Error {
    capture(Kind::WrongUom)
}

pub(crate) fn location() -> Error {
    capture(Kind::Location)
}

pub(crate) fn stock(id: &str) -> Error {
    capture(Kind::Stock(id.into()))
}

pub(crate) fn item() -> Error {
    capture(Kind::Item)
}

pub(crate) fn pool() -> Error {
    capture(Kind::Pool)
}

pub(crate) fn quantity() -> Error {
    capture(Kind::Quantity)
}

impl Error {
    /// Returns whether a referenced row was missing or belonged to another document.
    pub fn is_unknown_id(&self) -> bool {
        matches!(self.kind, Kind::Unknown(..))
    }
    /// Returns whether a document or line was not open for posting.
    pub fn is_closed(&self) -> bool {
        matches!(self.kind, Kind::Closed(_))
    }
    /// Returns whether a quantity used an incompatible unit.
    pub fn is_wrong_uom(&self) -> bool {
        matches!(self.kind, Kind::WrongUom)
    }
    /// Returns whether a stock location was ineligible at the posting site.
    pub fn is_invalid_location(&self) -> bool {
        matches!(self.kind, Kind::Location)
    }
    /// Returns whether available stock was insufficient for consumption.
    pub fn is_insufficient_stock(&self) -> bool {
        matches!(self.kind, Kind::Stock(_))
    }
    /// Returns whether an input and inventory item differed.
    pub fn is_wrong_item(&self) -> bool {
        matches!(self.kind, Kind::Item)
    }
    /// Returns whether an input and inventory demand pool differed.
    pub fn is_wrong_pool(&self) -> bool {
        matches!(self.kind, Kind::Pool)
    }
    /// Returns whether a quantity was invalid or outside the supported precision.
    pub fn is_invalid_quantity(&self) -> bool {
        matches!(self.kind, Kind::Quantity)
    }
    /// Returns whether the database driver reported a failure.
    pub fn is_database(&self) -> bool {
        matches!(self.kind, Kind::Database(_))
    }
}

impl From<sqlx::Error> for Error {
    fn from(source: sqlx::Error) -> Self {
        capture(Kind::Database(source))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            Kind::Database(source) => Some(source),
            _ => None,
        }
    }
}
