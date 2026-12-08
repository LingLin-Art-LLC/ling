//! Tensors borrowed from the model file.
use crate::kern::{Mat, Panels};
use crate::Error;
use alloc::format;
use ling_llm::gguf::{Gguf, TensorInfo};

pub struct File<'a> {
    data: &'a [u8],
    pub g: Gguf,
}

impl<'a> File<'a> {
    pub fn open(data: &'a [u8]) -> Result<File<'a>, Error> {
        if data.as_ptr() as usize % 4 != 0 {
            return Err("the model bytes must start at a 4-byte boundary".into());
        }
        let g = Gguf::parse(&data).map_err(|e| format!("the voice model cannot be read: {e:?}"))?;
        if g.get_str("general.architecture") != Some("ling-tts") {
            return Err("not a voice model made by ling-tts/tools/convert.py".into());
        }
        Ok(File { data, g })
    }

    fn raw(&self, name: &str, types: &[u32], bytes: impl Fn(&TensorInfo) -> usize) -> Result<(&TensorInfo, &'a [u8]), Error> {
        let t = self.g.tensor(name).ok_or_else(|| format!("the voice model has no tensor {name}"))?;
        if !types.contains(&t.type_id) {
            return Err(format!("{name} has tensor type {}", t.type_id));
        }
        let at = usize::try_from(self.g.data_start.saturating_add(t.offset)).unwrap_or(usize::MAX);
        let s = at.checked_add(bytes(t)).and_then(|end| self.data.get(at..end)).filter(|s| s.as_ptr() as usize % 4 == 0);
        Ok((t, s.ok_or_else(|| format!("the voice model is cut short or damaged at {name}"))?))
    }

    pub fn vec(&self, name: &str, n: usize) -> Result<&'a [f32], Error> {
        let (t, s) = self.raw(name, &[0], |_| n * 4)?;
        if t.dims.iter().try_fold(1u64, |a, d| a.checked_mul(*d)) != Some(n as u64) {
            return Err(format!("{name} has an unexpected size"));
        }
        // SAFETY: in bounds and aligned (checked by `raw`), any bits are an f32
        Ok(unsafe { core::slice::from_raw_parts(s.as_ptr() as *const f32, n) })
    }

    pub fn mat(&self, name: &str, rows: usize, cols: usize) -> Result<Mat<'a>, Error> {
        let rb = |t: &TensorInfo| cols / 32 * if t.type_id == 2 { 18 } else { 34 };
        let (t, data) = self.raw(name, &[2, 8], |t| rb(t) * rows)?;
        if t.dims != [cols as u64, rows as u64] || cols % 32 != 0 {
            return Err(format!("{name} has an unexpected shape"));
        }
        Ok(Mat { rows, cols, q4: t.type_id == 2, row_bytes: rb(t), data })
    }

    pub fn panels(&self, name: &str, co: usize, taps: usize, ci: usize) -> Result<Panels<'a>, Error> {
        let panels = co.div_ceil(16);
        let n = panels * taps * ci * 16;
        let (t, s) = self.raw(name, &[1], |_| n * 2)?;
        if t.dims != [16, ci as u64, taps as u64, panels as u64] {
            return Err(format!("{name} has an unexpected shape"));
        }
        // SAFETY: as in `vec`
        Ok(Panels { w: unsafe { core::slice::from_raw_parts(s.as_ptr() as *const u16, n) }, panels, taps, ci })
    }
}
