//! Explicit per-writer durability selection; the compatibility default is NORMAL.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurabilityPolicy {
    WalNormal,
    WalFull,
}

impl DurabilityPolicy {
    pub const fn synchronous(self) -> i64 {
        match self {
            Self::WalNormal => 1,
            Self::WalFull => 2,
        }
    }
}
