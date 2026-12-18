//! Formato AZM v1 (docs/FORMAT-AZM-v1.md): encoder equivalente al riferimento Python app/azm.

pub mod consts;
pub mod container;
pub mod dsp;
pub mod encoder;
pub mod sections;

pub use encoder::{ROLES, encode, fingerprint};
