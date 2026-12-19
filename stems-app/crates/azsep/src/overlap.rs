//! Segmenti di una traccia: taglio, normalizzazione e ricomposizione con sovrapposizione, come in
//! stemd, ma in RAM e tenendo solo il tratto ancora aperto (un segmento): ogni campione definitivo
//! esce subito. L'`Accumulator` di stemd tiene tutta la traccia ×4 e la riscrive sulla GPU a ogni
//! segmento: centinaia di MB e traffico in memoria che rallenta sia la GPU sia il Neural Engine.

use anyhow::{Result, anyhow, bail};
use mlx_rs::Array;
use stemd_core::{Audio, Normalisation};
use stemd_mlx::apply::{DEFAULT_OVERLAP, Grid, pad_window};

use crate::proto::SOURCES;

/// Ordine delle sorgenti nell'uscita di htdemucs.
const ORDER: [&str; 4] = ["drums", "bass", "other", "vocals"];

/// Tratto finito delle 4 sorgenti, nell'ordine [`SOURCES`], stereo interleaved.
pub type Block = [Vec<f32>; 4];
/// Riceve i tratti finiti, in ordine e senza buchi.
pub type Emit<'a> = dyn FnMut(&Block) -> Result<()> + 'a;

pub struct Overlap {
    pub grid: Grid,
    norm: Normalisation,
    /// Somma pesata dall'inizio del prossimo segmento in poi: 4 sorgenti × 2 canali.
    planes: Vec<Vec<f32>>,
    weight: Vec<f32>,
    next: usize,
}

impl Overlap {
    pub fn new(mix: &Audio, segment: i32) -> Result<Self> {
        let n = segment as usize;
        Ok(Self {
            grid: Grid::new(i32::try_from(mix.frames())?, segment, DEFAULT_OVERLAP)?,
            norm: Normalisation::of(mix),
            planes: vec![vec![0.0; n]; 2 * ORDER.len()],
            weight: vec![0.0; n],
            next: 0,
        })
    }

    /// Ingresso del modello per il segmento `k`: `[1, 2, segmento]`, normalizzato.
    pub fn window(&self, mix: &Audio, k: usize) -> Result<Array> {
        let w = self.grid.window(k);
        let mut flat = Vec::with_capacity(2 * (w.to - w.from) as usize);
        for c in &mix.data {
            flat.extend(c[w.from as usize..w.to as usize].iter().map(|&v| self.norm.apply(v)));
        }
        pad_window(&Array::from_slice(&flat, &[1, 2, w.to - w.from]), &w)
    }

    /// Aggiunge l'uscita del segmento `k`, `[1, 4, 2, segmento]`, con il peso triangolare di demucs,
    /// e consegna i campioni che nessun altro segmento toccherà. I segmenti vanno dati in ordine.
    pub fn add(&mut self, k: usize, out: &Array, emit: &mut Emit) -> Result<()> {
        if k != self.next {
            bail!("segment {k} instead of {}", self.next);
        }
        self.next += 1;
        let out = to_vec(out)?;
        let p = self.grid.placement(k);
        let (seg, take, trim) = (self.grid.segment() as usize, p.take as usize, (p.offset - p.start) as usize);
        let half = seg / 2;
        let w: Vec<f32> = (0..take).map(|i| if i < half { i + 1 } else { seg - i } as f32 / half as f32).collect();
        for (plane, seg_out) in self.planes.iter_mut().zip(out.chunks_exact(seg)) {
            for ((o, v), w) in plane.iter_mut().zip(&seg_out[trim..]).zip(&w) {
                *o += v * w;
            }
        }
        for (o, w) in self.weight.iter_mut().zip(&w) {
            *o += w;
        }
        let ready = if self.next < self.grid.len() { self.grid.stride() as usize } else { take };
        let block = SOURCES.map(|name| {
            let s = ORDER.iter().position(|o| *o == name).expect("source");
            let mut b = Vec::with_capacity(2 * ready);
            for i in 0..ready {
                b.extend([0, 1].map(|c| self.norm.restore(self.planes[2 * s + c][i] / self.weight[i])));
            }
            b
        });
        for v in self.planes.iter_mut().chain([&mut self.weight]) {
            v.copy_within(ready.., 0);
            v[seg - ready..].fill(0.0);
        }
        emit(&block)
    }
}

pub fn to_vec(a: &Array) -> Result<Vec<f32>> {
    // reshape a una dimensione: garantisce dati contigui
    let a = a.reshape(&[-1])?;
    mlx_rs::transforms::eval([&a])?;
    Ok(a.try_as_slice::<f32>().map_err(|e| anyhow!("{e:?}"))?.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rimettendo insieme i segmenti senza separarli si deve riavere il mix, ultimo segmento corto compreso.
    #[test]
    fn segments_give_back_the_mix() {
        const SEG: i32 = 10_000;
        let n = SEG as usize * 2 + 1_235;
        let wave = |f: f32| (0..n).map(|i| (i as f32 * f).sin() * 0.3 + 0.01).collect::<Vec<_>>();
        let mix = Audio::new(vec![wave(0.05), wave(0.11)], crate::decode::SR);
        let mut o = Overlap::new(&mix, SEG).unwrap();
        let mut got: Block = Default::default();
        for k in 0..o.grid.len() {
            let w = o.window(&mix, k).unwrap();
            let out = mlx_rs::ops::stack_axis(&[&w, &w, &w, &w], 1).unwrap();
            o.add(k, &out, &mut |b| {
                got.iter_mut().zip(b).for_each(|(g, b)| g.extend(b));
                Ok(())
            })
            .unwrap();
        }
        for a in &got {
            assert_eq!(a.len(), 2 * n);
            assert!(a.chunks(2).enumerate().all(|(i, v)| (0..2).all(|c| (v[c] - mix.data[c][i]).abs() < 1e-5)));
        }
    }
}
