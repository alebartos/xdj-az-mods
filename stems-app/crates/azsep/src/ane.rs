//! htdemucs sul Neural Engine: il nucleo della rete gira in Core ML (f16), il resto (spettro,
//! normalizzazione, segmenti e sovrapposizione) è lo stesso codice MLX di stemd.
//!
//! Il modello compilato si crea con stems-app/tools/ane_model.py. Core ML lavora in un suo thread:
//! mentre il chip separa un segmento, qui si prepara il prossimo e si ricompone il precedente.

use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};

use anyhow::{Context, Result, anyhow, bail};
use mlx_rs::ops::{self, indexing::IndexOp};
use mlx_rs::{Array, complex64};
use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_ml::{
    MLComputeUnits, MLDictionaryFeatureProvider, MLFeatureProvider, MLFeatureValue, MLModel,
    MLModelConfiguration, MLMultiArray, MLMultiArrayDataType,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL};
use stemd_core::{Audio, Normalisation};
use stemd_mlx::apply::{DEFAULT_OVERLAP, Grid, pad_window};
use stemd_mlx::spectral::Spectral;

/// Campioni per segmento (7,8 s), fissati nel modello convertito.
const SEG: i32 = 343_980;
const SOURCES: i32 = 4;
const BINS: i32 = 2048;
const FRAMES: i32 = 336;
/// Ordine delle sorgenti nell'uscita di htdemucs.
const ORDER: [&str; 4] = ["drums", "bass", "other", "vocals"];

type Pair = (Vec<f32>, Vec<f32>);

pub struct Ane {
    spectral: Spectral,
    to_chip: Sender<Pair>,
    from_chip: Receiver<Result<Pair>>,
}

/// Traccia separata: i blocchi si estraggono con [`Separated::block`].
pub struct Separated {
    /// Somma pesata dei segmenti: 4 sorgenti × 2 canali, un piano di `frames` campioni ciascuno.
    /// In RAM e non con l'`Accumulator` di stemd: quello riscrive tutta la traccia sulla GPU a ogni
    /// segmento, e il traffico in memoria rallenta il chip.
    planes: Vec<Vec<f32>>,
    weight: Vec<f32>,
    norm: Normalisation,
}

/// Quello che serve a ricomporre un segmento dopo la rete.
struct Stats {
    x: (Array, Array),
    xt: (Array, Array),
}

impl Ane {
    pub fn load(models: &Path, model: &str) -> Result<Self> {
        let path = models.join(format!("{model}.mlmodelc"));
        if !path.is_dir() {
            bail!(azm::trf!("manca il modello {}", "missing model {}", path.display()));
        }
        let (to_chip, requests) = channel::<Pair>();
        let (replies, from_chip) = channel();
        std::thread::spawn(move || {
            let core = match Core::load(&path) {
                Ok(c) => c,
                Err(e) => {
                    let _ = replies.send(Err(e));
                    return;
                }
            };
            // un giro a vuoto: i buffer del chip si creano qui, non durante la prima traccia
            let mut next = Some((vec![0.0; (4 * BINS * FRAMES) as usize], vec![0.0; (2 * SEG) as usize]));
            while let Some((x, xt)) = next.take().or_else(|| requests.recv().ok()) {
                if replies.send(autoreleasepool(|_| core.predict(&x, &xt))).is_err() {
                    return;
                }
            }
        });
        let ane = Self { spectral: Spectral::new(), to_chip, from_chip };
        ane.receive()?;
        Ok(ane)
    }

    fn receive(&self) -> Result<Pair> {
        self.from_chip.recv().map_err(|_| anyhow!(azm::tr!("Core ML si è fermato", "Core ML stopped")))?
    }

    pub fn separate(&self, mix: &Audio) -> Result<Separated> {
        let norm = Normalisation::of(mix);
        let grid = Grid::new(i32::try_from(mix.frames())?, SEG, DEFAULT_OVERLAP)?;
        let n = mix.frames();
        let mut sum = Separated { planes: vec![vec![0.0; n]; 2 * SOURCES as usize], weight: vec![0.0; n], norm };
        let mut pending = None;
        let mut finish = |k: usize, stats: Stats, (y, yt): Pair| -> Result<()> {
            sum.add(&grid, k, &to_vec(&self.compose(&stats, &y, &yt)?)?);
            stemd_core::memory::release();
            Ok(())
        };
        let mut ready = Some(self.prepare(mix, &grid, 0, &norm)?);
        for k in 0..grid.len() {
            let (input, stats) = ready.take().context("segment")?;
            self.to_chip.send(input).map_err(|_| anyhow!("Core ML"))?;
            let prep = (|| -> Result<()> {
                if let Some((j, s, out)) = pending.take() {
                    finish(j, s, out)?;
                }
                if k + 1 < grid.len() {
                    ready = Some(self.prepare(mix, &grid, k + 1, &norm)?);
                }
                Ok(())
            })();
            // la risposta va ritirata sempre, altrimenti resterebbe in coda per la traccia dopo
            let out = self.receive();
            prep?;
            pending = Some((k, stats, out?));
        }
        if let Some((j, s, out)) = pending {
            finish(j, s, out)?;
        }
        Ok(sum)
    }

    /// Segmento `k` della traccia -> ingressi della rete (come `HtDemucs::forward` di stemd).
    fn prepare(&self, mix: &Audio, grid: &Grid, k: usize, norm: &Normalisation) -> Result<(Pair, Stats)> {
        let w = grid.window(k);
        let mut flat = Vec::with_capacity(2 * (w.to - w.from) as usize);
        for c in &mix.data {
            flat.extend(c[w.from as usize..w.to as usize].iter().map(|&v| norm.apply(v)));
        }
        let mix = pad_window(&Array::from_slice(&flat, &[1, 2, w.to - w.from]), &w)?;
        let z = self.spectral.forward(&mix)?;
        // complesso -> canali: re, im di sinistra, poi di destra
        let mag = ops::stack_axis(&[ops::real(&z)?, ops::imag(&z)?], 2)?.reshape(&[1, 4, BINS, FRAMES])?;
        let (x, mean, std) = standardise(&mag, &[1, 2, 3])?;
        let (xt, mean_t, std_t) = standardise(&mix, &[1, 2])?;
        Ok(((to_vec(&x)?, to_vec(&xt)?), Stats { x: (mean, std), xt: (mean_t, std_t) }))
    }

    /// Uscite della rete -> `[1, 4, 2, SEG]`.
    fn compose(&self, stats: &Stats, y: &[f32], yt: &[f32]) -> Result<Array> {
        // media e deviazione hanno un solo valore ciascuna
        let back = |a: Array, (mean, std): &(Array, Array)| -> Result<Array> {
            Ok(ops::add(&ops::multiply(&a, &std.reshape(&[1])?)?, &mean.reshape(&[1])?)?)
        };
        let x = back(Array::from_slice(y, &[1, SOURCES, 2, 2, BINS, FRAMES]), &stats.x)?;
        let i = Array::from_complex(complex64::new(0.0, 1.0));
        let (re, im) = (x.index((.., .., .., 0)), x.index((.., .., .., 1)));
        let z = ops::add(&re, &ops::multiply(&im, &i)?)?;
        let xt = back(Array::from_slice(yt, &[1, SOURCES, 2, SEG]), &stats.xt)?;
        Ok(ops::add(&xt, &self.spectral.inverse(&z, SEG)?)?)
    }
}

impl Separated {
    /// Aggiunge il segmento `k` con il peso triangolare di demucs (come l'`Accumulator` di stemd).
    fn add(&mut self, grid: &Grid, k: usize, out: &[f32]) {
        let p = grid.placement(k);
        let (seg, at, take, trim) = (SEG as usize, p.offset as usize, p.take as usize, (p.offset - p.start) as usize);
        let half = seg / 2;
        let w: Vec<f32> = (0..take).map(|i| if i < half { i + 1 } else { seg - i } as f32 / half as f32).collect();
        for (plane, seg_out) in self.planes.iter_mut().zip(out.chunks_exact(seg)) {
            for ((o, v), w) in plane[at..at + take].iter_mut().zip(&seg_out[trim..]).zip(&w) {
                *o += v * w;
            }
        }
        for (o, w) in self.weight[at..at + take].iter_mut().zip(&w) {
            *o += w;
        }
    }

    /// Le sorgenti nell'ordine chiesto, sui campioni `from..to`.
    pub fn block(&self, names: &[&str], from: usize, to: usize) -> Result<Vec<Audio>> {
        names
            .iter()
            .map(|name| {
                let s = ORDER.iter().position(|o| o == name).with_context(|| format!("source {name}"))?;
                let plane = |c: usize| {
                    let p = self.planes[2 * s + c][from..to].iter().zip(&self.weight[from..to]);
                    p.map(|(v, w)| self.norm.restore(v / w)).collect()
                };
                Ok(Audio::new(vec![plane(0), plane(1)], crate::decode::SR))
            })
            .collect()
    }
}

/// Come stemd (`htdemucs.rs`): media e deviazione su tutto il segmento.
fn standardise(x: &Array, axes: &[i32]) -> Result<(Array, Array, Array)> {
    let mean = ops::mean_axes(x, axes, true)?;
    let centred = ops::subtract(x, &mean)?;
    let std = ops::sqrt(&ops::mean_axes(&ops::multiply(&centred, &centred)?, axes, true)?)?;
    let scaled = ops::divide(&centred, &ops::add(&std, Array::from_f32(1e-5))?)?;
    Ok((scaled, mean, std))
}

fn to_vec(a: &Array) -> Result<Vec<f32>> {
    // reshape a una dimensione: garantisce dati contigui
    let a = a.reshape(&[-1])?;
    mlx_rs::transforms::eval([&a])?;
    Ok(a.try_as_slice::<f32>().map_err(|e| anyhow!("{e:?}"))?.to_vec())
}

struct Core(Retained<MLModel>);

impl Core {
    fn load(path: &Path) -> Result<Self> {
        let path = path.to_str().context("path")?;
        let url = NSURL::fileURLWithPath(&NSString::from_str(path));
        // SAFETY: oggetti appena creati, usati solo in questo thread.
        unsafe {
            let config = MLModelConfiguration::new();
            config.setComputeUnits(MLComputeUnits::CPUAndNeuralEngine);
            let m = MLModel::modelWithContentsOfURL_configuration_error(&url, &config).map_err(|e| anyhow!("Core ML: {e}"))?;
            Ok(Self(m))
        }
    }

    fn predict(&self, x: &[f32], xt: &[f32]) -> Result<Pair> {
        let x = value(x, &[1, 4, BINS, FRAMES])?;
        let xt = value(xt, &[1, 2, SEG])?;
        let dict = NSDictionary::from_retained_objects(&[&*NSString::from_str("x"), &*NSString::from_str("xt")], &[x, xt]);
        // SAFETY: il dizionario contiene solo MLFeatureValue, come richiesto dal costruttore.
        unsafe {
            let input = MLDictionaryFeatureProvider::initWithDictionary_error(MLDictionaryFeatureProvider::alloc(), dict.cast_unchecked())
                .map_err(|e| anyhow!("Core ML: {e}"))?;
            let out = self.0.predictionFromFeatures_error(ProtocolObject::from_ref(&*input)).map_err(|e| anyhow!("Core ML: {e}"))?;
            let get = |name: &str, len: i32| -> Result<Vec<f32>> {
                let a = out
                    .featureValueForName(&NSString::from_str(name))
                    .and_then(|v| v.multiArrayValue())
                    .with_context(|| format!("Core ML: {name}"))?;
                let v = read(&a)?;
                if v.len() != len as usize || !v.iter().all(|s| s.is_finite()) {
                    bail!(azm::trf!("Core ML: uscita {name} non valida", "Core ML: invalid output {name}"));
                }
                Ok(v)
            };
            Ok((get("y", SOURCES * 4 * BINS * FRAMES)?, get("yt", SOURCES * 2 * SEG)?))
        }
    }
}

fn value(data: &[f32], shape: &[i32]) -> Result<Retained<MLFeatureValue>> {
    let shape: Vec<_> = shape.iter().map(|&n| NSNumber::new_isize(n as isize)).collect();
    // SAFETY: l'array appena creato ha `count` float contigui; la lunghezza è controllata prima di scrivere.
    unsafe {
        let a = MLMultiArray::initWithShape_dataType_error(MLMultiArray::alloc(), &NSArray::from_retained_slice(&shape), MLMultiArrayDataType::Float32)
            .map_err(|e| anyhow!("Core ML: {e}"))?;
        if a.count() as usize != data.len() {
            bail!("Core ML: {} / {}", a.count(), data.len());
        }
        #[allow(deprecated)]
        std::ptr::copy_nonoverlapping(data.as_ptr(), a.dataPointer().as_ptr().cast::<f32>(), data.len());
        Ok(MLFeatureValue::featureValueWithMultiArray(&a))
    }
}

/// Copia un'uscita (f16 o f32) in ordine contiguo: Core ML può lasciare spazio tra una riga e l'altra.
fn read(a: &MLMultiArray) -> Result<Vec<f32>> {
    // SAFETY: il tipo è controllato e si leggono solo gli elementi descritti da shape e strides.
    unsafe {
        match a.dataType() {
            MLMultiArrayDataType::Float16 => rows(a, half::f16::to_f32),
            MLMultiArrayDataType::Float32 => rows(a, |v: f32| v),
            t => bail!("Core ML: {t:?}"),
        }
    }
}

/// # Safety
/// `T` deve essere il tipo dei dati di `a`.
unsafe fn rows<T: Copy>(a: &MLMultiArray, f: impl Fn(T) -> f32) -> Result<Vec<f32>> {
    let ints = |v: &NSArray<NSNumber>| v.iter().map(|n| n.as_isize()).collect::<Vec<_>>();
    let (shape, strides) = unsafe { (ints(&a.shape()), ints(&a.strides())) };
    let (Some((&cols, outer)), Some(&step)) = (shape.split_last(), strides.last()) else { bail!("Core ML: shape") };
    #[allow(deprecated)]
    let base = unsafe { a.dataPointer() }.as_ptr().cast::<T>();
    let mut out = Vec::with_capacity(shape.iter().product::<isize>() as usize);
    for row in 0..outer.iter().product::<isize>() {
        let (mut rest, mut at) = (row, 0);
        for (n, s) in outer.iter().zip(&strides).rev() {
            at += rest % n * s;
            rest /= n;
        }
        out.extend((0..cols).map(|c| f(unsafe { *base.offset(at + c * step) })));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Segmenti costanti sommati devono dare la stessa costante ovunque, ultimo segmento corto compreso.
    #[test]
    fn overlap_is_flat() {
        let n = SEG as usize * 2 + 12_345;
        let grid = Grid::new(n as i32, SEG, DEFAULT_OVERLAP).unwrap();
        let mut s = Separated { planes: vec![vec![0.0; n]; 8], weight: vec![0.0; n], norm: Normalisation::new(0.0, 1.0) };
        for k in 0..grid.len() {
            s.add(&grid, k, &vec![0.5; 8 * SEG as usize]);
        }
        let out = s.block(&["vocals"], 0, n).unwrap();
        assert!(out[0].data.iter().flatten().all(|v| (v - 0.5).abs() < 1e-5));
    }

    /// prepare + compose senza rete: con l'ingresso come uscita si deve riavere il mix.
    #[test]
    fn compose_undoes_prepare() {
        let (to_chip, _r) = channel();
        let (_s, from_chip) = channel();
        let ane = Ane { spectral: Spectral::new(), to_chip, from_chip };
        let wave = |f: f32| (0..SEG).map(|i| (i as f32 * f).sin() * 0.3 + 0.01).collect::<Vec<_>>();
        let mix = Audio::new(vec![wave(0.05), wave(0.11)], crate::decode::SR);
        let norm = Normalisation::of(&mix);
        let grid = Grid::new(SEG, SEG, DEFAULT_OVERLAP).unwrap();
        let ((x, xt), stats) = ane.prepare(&mix, &grid, 0, &norm).unwrap();
        let out = to_vec(&ane.compose(&stats, &x.repeat(4), &xt.repeat(4)).unwrap()).unwrap();
        // ramo frequenza + ramo tempo: il doppio del mix normalizzato, per ogni sorgente
        let n = SEG as usize;
        for s in 0..4 {
            for c in 0..2 {
                for i in (5000..n - 5000).step_by(997) {
                    let want = 2.0 * norm.apply(mix.data[c][i]);
                    assert!((out[(2 * s + c) * n + i] - want).abs() < 1e-2, "{s} {c} {i}");
                }
            }
        }
    }
}
