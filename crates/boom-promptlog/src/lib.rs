pub mod aging;
pub mod config;
pub mod entry;
pub mod index;
mod jsonl_export;
pub mod query;
pub mod segment;
pub mod spill;
pub mod store;
pub mod stream;
pub mod writer;
#[cfg(feature = "otlp")]
pub mod otlp;

pub use aging::AgingReport;
pub use config::{JsonlExportConfig, OtlpConfig, PromptLogConfig, RetentionConfig};
pub use entry::{error_code, LogPhase, PromptLogEntry};
pub use index::BloomFilter;
pub use query::{
    DisabledPromptLogQuery, PromptLogConfigSnapshot, PromptLogQueryApi, SegmentPromptLogQuery,
};
pub use spill::SpillStore;
pub use store::{EntryPair, SealedMeta, SegmentStore, StoreStats};
pub use stream::{ChunkDelta, PromptLogStream};
pub use writer::{PromptLogSender, PromptLogWriter};

// Dashboard-facing status types for both OTLP channels — canonical home
// is boom-core so the traces channel shares them without a dependency.
pub use boom_core::trace::{ExporterStatusSnapshot, ProbeResult};
