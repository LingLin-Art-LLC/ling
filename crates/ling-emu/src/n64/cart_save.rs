//! Cartridge save memory in PI domain 2 (0x0800_0000): 32 KB battery SRAM
//! (Ocarina of Time) or 128 KB FlashRAM (Majora's Mask). The type is
//! discovered from how the game talks to it: only FlashRAM gets commands.

pub const SRAM: usize = 32 * 1024;
pub const FLASH: usize = 128 * 1024;
const FLASH_ID: u64 = 0x1111_8001_00C2_001D;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Read,
    Status,
    Erase,
    Write,
}

pub struct CartSave {
    pub data: Vec<u8>,
    pub dirty: bool,
    flash: bool,
    mode: Mode,
    status: u64,
    offset: usize,
    page: [u8; 128],
}

impl Default for CartSave {
    fn default() -> Self {
        CartSave {
            data: vec![0; SRAM],
            dirty: false,
            flash: false,
            mode: Mode::Read,
            status: FLASH_ID,
            offset: 0,
            page: [0xFF; 128],
        }
    }
}

impl CartSave {
    /// Restore a save; its size says which chip wrote it.
    pub fn load(&mut self, d: &[u8]) {
        if d.len() == SRAM || d.len() == FLASH {
            self.data = d.to_vec();
            self.flash = d.len() == FLASH;
        }
    }

    pub fn read32(&self) -> u32 {
        if self.flash {
            (self.status >> 32) as u32
        } else {
            0
        }
    }

    /// FlashRAM command register (0x0801_0000).
    pub fn command(&mut self, v: u32) {
        if !self.flash {
            self.flash = true;
            self.data = vec![0xFF; FLASH];
        }
        let block = (v & 0x3FF) as usize * 128;
        match v >> 24 {
            0x3C => {
                // whole-chip erase
                self.offset = usize::MAX;
            },
            0x4B => self.offset = block,
            0x78 => {
                self.mode = Mode::Erase;
                self.status = 0x1111_8008_00C2_001D;
            },
            0xA5 => {
                self.offset = block;
                self.status = 0x1111_8004_00C2_001D;
            },
            0xB4 => self.mode = Mode::Write,
            0xD2 => {
                match self.mode {
                    Mode::Erase if self.offset == usize::MAX => self.data.fill(0xFF),
                    // erase works on 16 KB sectors
                    Mode::Erase => {
                        let at = self.offset & !0x3FFF;
                        self.data[at..at + 0x4000].fill(0xFF);
                    },
                    Mode::Write if self.offset < FLASH => {
                        self.data[self.offset..self.offset + 128].copy_from_slice(&self.page);
                    },
                    _ => return,
                }
                self.dirty = true;
            },
            0xE1 => {
                self.mode = Mode::Status;
                self.status = FLASH_ID;
            },
            0xF0 => {
                self.mode = Mode::Read;
                self.status = 0x1111_8004_F000_0000;
            },
            _ => {},
        }
    }

    /// One byte of a cartridge → RDRAM DMA.
    pub fn dma_read(&self, cart: usize) -> u8 {
        if self.flash && self.mode != Mode::Read {
            return self.status.to_be_bytes()[cart & 7];
        }
        self.data.get(cart & 0x1_FFFF).copied().unwrap_or(0)
    }

    /// One byte of an RDRAM → cartridge DMA.
    pub fn dma_write(&mut self, cart: usize, v: u8) {
        if self.flash {
            if self.mode == Mode::Write {
                self.page[cart & 127] = v;
            }
        } else if let Some(b) = self.data.get_mut(cart & 0x1_FFFF) {
            if *b != v {
                *b = v;
                self.dirty = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sram_roundtrip() {
        let mut c = CartSave::default();
        for i in 0..64 {
            c.dma_write(0x20 + i, i as u8 + 1);
        }
        assert!(c.dirty);
        let mut d = CartSave::default();
        d.load(&c.data);
        assert_eq!(d.dma_read(0x21), 2);
    }

    #[test]
    fn flash_erase_write_roundtrip() {
        let mut c = CartSave::default();
        c.command(0xE100_0000);
        assert_eq!(c.dma_read(7), 0x1D);
        c.command(0x4B00_0080); // sector 1
        c.command(0x7800_0000);
        c.command(0xD200_0000);
        assert_eq!(c.read32() & 0xFF, 0x08);
        c.command(0xB400_0000);
        for i in 0..128 {
            c.dma_write(i, i as u8);
        }
        c.command(0xA500_0081);
        c.command(0xD200_0000);
        assert_eq!(c.read32() & 0xFF, 0x04);
        let mut d = CartSave::default();
        d.load(&c.data);
        d.command(0xF000_0000);
        assert_eq!(d.dma_read(0x81 * 128 + 5), 5);
        assert_eq!(d.dma_read(0x80 * 128), 0xFF);
    }
}
