//! Static platform declarations [EXISTS], staged alongside the existing profiles.
//!
//! Selection walks chip/accelerator layers before architecture/generic layers.
//! Sealed chains never select a general provider. Boards carry quirks and measurements;
//! resolution neither probes hardware nor replaces a provider after failure.
//! HAL profiles, decoder selection and engine normalization, network decode and
//! compositor availability consume this model; the remaining migration is staged.

mod board;
mod chain;
mod decl;
mod layer;
mod plan;
mod qualification;
mod resolve;
mod slot;

/// Accelerator, chip, architecture and generic declarations.
pub mod layers {
    pub mod amd64;
    pub mod arm64;
    pub mod generic;
    pub mod intel_qsv;
    pub mod jetson;
    pub mod n100;
    pub mod nvidia_nvmm;
    pub mod rk3588;
    pub mod rockchip_mpp;
}

/// Board-specific quirks and measurements, separate from chip providers.
pub mod boards {
    pub mod opi5plus;
}

pub use board::{board_from_compatible, BoardId, BoardLayer};
pub use chain::{chain_for, Chain};
pub use decl::{Decl, ElementDecl, Provider};
pub use layer::{Layer, Quirk};
pub use plan::PlatformPlan;
pub use qualification::{qualification, Qualification};
pub use resolve::{resolve, Resolution};
pub use slot::Slot;
