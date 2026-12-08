//! The f64 methods ling-fxcore's `F64Ext` does not carry (asin, cosh, ln_1p ...), through libm.
pub trait F64More: Sized {
    fn asin(self) -> f64;
    fn acos(self) -> f64;
    fn sinh(self) -> f64;
    fn cosh(self) -> f64;
    fn exp_m1(self) -> f64;
    fn ln_1p(self) -> f64;
    fn log(self, b: f64) -> f64;
    fn cbrt(self) -> f64;
    fn div_euclid(self, r: f64) -> f64;
    fn mul_add(self, a: f64, b: f64) -> f64;
}
impl F64More for f64 {
    fn asin(self) -> f64 {
        libm::asin(self)
    }
    fn acos(self) -> f64 {
        libm::acos(self)
    }
    fn sinh(self) -> f64 {
        libm::sinh(self)
    }
    fn cosh(self) -> f64 {
        libm::cosh(self)
    }
    fn exp_m1(self) -> f64 {
        libm::expm1(self)
    }
    fn ln_1p(self) -> f64 {
        libm::log1p(self)
    }
    fn log(self, b: f64) -> f64 {
        libm::log(self) / libm::log(b)
    }
    fn cbrt(self) -> f64 {
        libm::cbrt(self)
    }
    fn div_euclid(self, r: f64) -> f64 {
        let q = libm::trunc(self / r);
        if self % r < 0.0 {
            return if r > 0.0 { q - 1.0 } else { q + 1.0 };
        }
        q
    }
    fn mul_add(self, a: f64, b: f64) -> f64 {
        libm::fma(self, a, b)
    }
}
