//! The clamd client lives in `payvy-convert` so the converter service
//! and this server share one client (never a copy). Portal uploads use
//! it through this re-export; see `payvy_convert::scan`.

pub use payvy_convert::scan::{Scanner, Verdict};
