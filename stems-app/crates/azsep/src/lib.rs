//! Separazione per gli stem a maschere XDJ-AZ: decodifica come il deck, htdemucs (profilo
//! fast di stemd) in un processo figlio, PCM in memoria via pipe. Nessun file intermedio.

pub mod ane;
pub mod child;
pub mod decode;
pub mod overlap;
pub mod proto;
pub mod worker;

pub use child::run_if_child;
pub use decode::deck_decode;
pub use worker::{Cancelled, Separated, Worker};
