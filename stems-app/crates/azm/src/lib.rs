//! AZM v1 format (docs/FORMAT-AZM-v1.md): the writer.

pub mod consts;
pub mod container;
pub mod dsp;
pub mod encoder;
pub mod i18n;
pub mod sections;

pub use encoder::{ROLES, encode, fingerprint};
