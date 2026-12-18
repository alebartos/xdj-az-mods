//! Sostituto di `mp3lame-encoder` senza codice C.
//!
//! stemd-core dipende da `mp3lame-encoder` solo per consegnare stem in MP3. L'app XDJ-AZ
//! non produce mai file audio, e il crate vero compila LAME con autotools, che rifiuta i
//! percorsi con spazi (il progetto sta in "/Volumes/T7 Shield/VS CODE/..."). Qui
//! `Builder::new()` restituisce `None`, quindi stemd-core risponde "mp3 encoder unavailable"
//! e nessun altro metodo viene mai chiamato.

#[derive(Debug)]
pub struct Unavailable;

#[derive(Debug, Clone, Copy)]
pub enum Quality { Best, SecondBest, NearBest, VeryNice, Nice, Good, Decent, Ok, SecondWorst, Worst }

#[derive(Debug, Clone, Copy)]
pub enum Bitrate { Kbps8, Kbps16, Kbps24, Kbps32, Kbps40, Kbps48, Kbps64, Kbps80, Kbps96, Kbps112, Kbps128, Kbps160, Kbps192, Kbps224, Kbps256, Kbps320 }

pub struct MonoPcm<'a, T>(pub &'a [T]);
pub struct DualPcm<'a, T> { pub left: &'a [T], pub right: &'a [T] }
pub struct FlushNoGap;

pub struct Builder(());
pub struct Encoder(());

impl Builder {
    pub fn new() -> Option<Self> { None }
    pub fn set_num_channels(&mut self, _: u8) -> Result<&mut Self, Unavailable> { Err(Unavailable) }
    pub fn set_sample_rate(&mut self, _: u32) -> Result<&mut Self, Unavailable> { Err(Unavailable) }
    pub fn set_brate(&mut self, _: Bitrate) -> Result<&mut Self, Unavailable> { Err(Unavailable) }
    pub fn set_quality(&mut self, _: Quality) -> Result<&mut Self, Unavailable> { Err(Unavailable) }
    pub fn build(self) -> Result<Encoder, Unavailable> { Err(Unavailable) }
}

impl Encoder {
    pub fn encode_to_vec<I>(&mut self, _: I, _: &mut Vec<u8>) -> Result<usize, Unavailable> { Err(Unavailable) }
    pub fn flush_to_vec<F>(&mut self, _: &mut Vec<u8>) -> Result<usize, Unavailable> { Err(Unavailable) }
}

pub const fn max_required_buffer_size(frames: usize) -> usize { frames * 5 / 4 + 7200 }
