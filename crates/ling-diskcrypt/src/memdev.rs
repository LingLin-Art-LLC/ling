//! An in-memory disk with a write-back cache that a "power cut" can leave in
//! any state real hardware could: every sector written since the last flush
//! ends up holding its durable value or any one of the versions written to
//! it since (in any order), and the write in flight lands sector by sector.

use crate::{BlockDev, IoErr, SECTOR};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

pub struct MemDev {
    pub durable: Vec<u8>,
    /// sector -> versions written since the last flush (oldest first)
    pending: BTreeMap<u64, Vec<[u8; SECTOR]>>,
    /// Sector writes allowed before the power cut (None = never).
    pub cut_after: Option<u64>,
    pub writes: u64,
    pub flushes: u64,
    pub dead: bool,
    rng: u64,
}

impl MemDev {
    pub fn new(sectors: u64, seed: u64) -> Self {
        Self::from_image(alloc::vec![0u8; sectors as usize * SECTOR], seed)
    }

    pub fn from_image(img: Vec<u8>, seed: u64) -> Self {
        MemDev { durable: img, pending: BTreeMap::new(), cut_after: None, writes: 0, flushes: 0, dead: false, rng: seed | 1 }
    }

    fn rand(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    /// The disk image after the power cut.
    pub fn crash_image(&mut self) -> Vec<u8> {
        let mut img = self.durable.clone();
        let pend: Vec<(u64, Vec<[u8; SECTOR]>)> = self.pending.iter().map(|(k, v)| (*k, v.clone())).collect();
        for (lba, versions) in pend {
            let pick = (self.rand() % (versions.len() as u64 + 1)) as usize;
            if pick > 0 {
                let o = lba as usize * SECTOR;
                img[o..o + SECTOR].copy_from_slice(&versions[pick - 1]);
            }
        }
        img
    }

    /// The image as the guest last saw it (everything applied, in order).
    pub fn live_image(&self) -> Vec<u8> {
        let mut img = self.durable.clone();
        for (lba, v) in &self.pending {
            let o = *lba as usize * SECTOR;
            img[o..o + SECTOR].copy_from_slice(v.last().unwrap());
        }
        img
    }
}

impl BlockDev for MemDev {
    fn sectors(&self) -> u64 {
        (self.durable.len() / SECTOR) as u64
    }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), IoErr> {
        if self.dead {
            return Err(IoErr::PowerCut);
        }
        let n = buf.len() / SECTOR;
        if lba as usize + n > self.durable.len() / SECTOR {
            return Err(IoErr::Range);
        }
        for k in 0..n {
            let s = lba + k as u64;
            let dst = &mut buf[k * SECTOR..(k + 1) * SECTOR];
            match self.pending.get(&s) {
                Some(v) => dst.copy_from_slice(v.last().unwrap()),
                None => dst.copy_from_slice(&self.durable[s as usize * SECTOR..(s as usize + 1) * SECTOR]),
            }
        }
        Ok(())
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), IoErr> {
        if self.dead {
            return Err(IoErr::PowerCut);
        }
        let n = buf.len() / SECTOR;
        if lba as usize + n > self.durable.len() / SECTOR {
            return Err(IoErr::Range);
        }
        for k in 0..n {
            if let Some(c) = self.cut_after {
                if self.writes >= c {
                    self.dead = true;
                    return Err(IoErr::PowerCut);
                }
            }
            self.writes += 1;
            let mut s = [0u8; SECTOR];
            s.copy_from_slice(&buf[k * SECTOR..(k + 1) * SECTOR]);
            self.pending.entry(lba + k as u64).or_default().push(s);
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), IoErr> {
        if self.dead {
            return Err(IoErr::PowerCut);
        }
        let pend = core::mem::take(&mut self.pending);
        for (lba, v) in pend {
            let o = lba as usize * SECTOR;
            self.durable[o..o + SECTOR].copy_from_slice(v.last().unwrap());
        }
        self.flushes += 1;
        Ok(())
    }
}
