//! Typed local ledger events.

use std::io;

use serde::{Deserialize, Serialize};

pub mod history;
pub mod ledger;
pub mod pricing;
pub mod usage;

pub use history::{HistoryRecord, HistoryStep};
pub use ledger::JsonlLedger;
pub use pricing::{format_cost, quote_micro_usd};
pub use usage::{ProviderUsageSummary, UsageRecord, UsageSummary};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryEvent {
    Usage(UsageRecord),
    History(HistoryRecord),
}

pub trait TelemetrySink: Send + Sync {
    fn record(&self, event: TelemetryEvent) -> io::Result<()>;
}
