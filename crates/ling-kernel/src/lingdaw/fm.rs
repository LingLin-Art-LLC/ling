//! Float maths for the music modules ported from ling-daw (theory, compose, articulate, growlskin, harmonize): the `std` methods
//! they call, by the same names, over libm. A module brings them in with `use super::fm::Fm;` and the desktop code reads unchanged.

#[allow(dead_code)]
pub trait Fm: Sized {
    fn sqrt(self) -> Self;
    fn powi(self, n: i32) -> Self;
    fn powf(self, e: Self) -> Self;
    fn floor(self) -> Self;
    fn ceil(self) -> Self;
    fn round(self) -> Self;
    fn trunc(self) -> Self;
    fn fract(self) -> Self;
    fn sin(self) -> Self;
    fn cos(self) -> Self;
    fn tan(self) -> Self;
    fn tanh(self) -> Self;
    fn exp(self) -> Self;
    fn ln(self) -> Self;
    fn log2(self) -> Self;
    fn log10(self) -> Self;
    fn rem_euclid(self, m: Self) -> Self;
}

impl Fm for f64 {
    fn sqrt(self) -> f64 {
        libm::sqrt(self)
    }
    fn powi(self, n: i32) -> f64 {
        // std's powi is repeated multiplication (llvm.powi); the same here so the results match bit for bit
        let mut b = self;
        let mut e = n.unsigned_abs();
        let mut r = 1.0;
        while e > 0 {
            if e & 1 == 1 {
                r *= b;
            }
            b *= b;
            e >>= 1;
        }
        if n < 0 {
            1.0 / r
        } else {
            r
        }
    }
    fn powf(self, e: f64) -> f64 {
        libm::pow(self, e)
    }
    fn floor(self) -> f64 {
        libm::floor(self)
    }
    fn ceil(self) -> f64 {
        libm::ceil(self)
    }
    fn round(self) -> f64 {
        libm::round(self)
    }
    fn trunc(self) -> f64 {
        libm::trunc(self)
    }
    fn fract(self) -> f64 {
        self - libm::trunc(self)
    }
    fn sin(self) -> f64 {
        libm::sin(self)
    }
    fn cos(self) -> f64 {
        libm::cos(self)
    }
    fn tan(self) -> f64 {
        libm::tan(self)
    }
    fn tanh(self) -> f64 {
        libm::tanh(self)
    }
    fn exp(self) -> f64 {
        libm::exp(self)
    }
    fn ln(self) -> f64 {
        libm::log(self)
    }
    fn log2(self) -> f64 {
        libm::log2(self)
    }
    fn log10(self) -> f64 {
        libm::log10(self)
    }
    fn rem_euclid(self, m: f64) -> f64 {
        let r = self % m;
        if r < 0.0 {
            r + if m < 0.0 { -m } else { m }
        } else {
            r
        }
    }
}

impl Fm for f32 {
    fn sqrt(self) -> f32 {
        libm::sqrtf(self)
    }
    fn powi(self, n: i32) -> f32 {
        let mut b = self;
        let mut e = n.unsigned_abs();
        let mut r = 1.0;
        while e > 0 {
            if e & 1 == 1 {
                r *= b;
            }
            b *= b;
            e >>= 1;
        }
        if n < 0 {
            1.0 / r
        } else {
            r
        }
    }
    fn powf(self, e: f32) -> f32 {
        libm::powf(self, e)
    }
    fn floor(self) -> f32 {
        libm::floorf(self)
    }
    fn ceil(self) -> f32 {
        libm::ceilf(self)
    }
    fn round(self) -> f32 {
        libm::roundf(self)
    }
    fn trunc(self) -> f32 {
        libm::truncf(self)
    }
    fn fract(self) -> f32 {
        self - libm::truncf(self)
    }
    fn sin(self) -> f32 {
        libm::sinf(self)
    }
    fn cos(self) -> f32 {
        libm::cosf(self)
    }
    fn tan(self) -> f32 {
        libm::tanf(self)
    }
    fn tanh(self) -> f32 {
        libm::tanhf(self)
    }
    fn exp(self) -> f32 {
        libm::expf(self)
    }
    fn ln(self) -> f32 {
        libm::logf(self)
    }
    fn log2(self) -> f32 {
        libm::log2f(self)
    }
    fn log10(self) -> f32 {
        libm::log10f(self)
    }
    fn rem_euclid(self, m: f32) -> f32 {
        let r = self % m;
        if r < 0.0 {
            r + if m < 0.0 { -m } else { m }
        } else {
            r
        }
    }
}
