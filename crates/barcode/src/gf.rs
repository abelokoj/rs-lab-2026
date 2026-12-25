//! Finite field arithmetic for `GF(2^m)` and `GF(929)`.
//!
//! Provides precomputed log/exp tables for binary extension fields (`GF(16)`, `GF(64)`,
//! `GF(256)` with primitive polynomials `0x11D` and `0x12D`, `GF(1024)`, and `GF(4096)`) and
//! prime-field arithmetic modulo 929 for `PDF417` and `MicroPDF417`.

/// Binary extension Galois field `GF(2^m)` defined by a primitive polynomial.
#[derive(Debug, Clone)]
pub(crate) struct Gf2m {
    size: usize,
    exp: Vec<u16>,
    log: Vec<u16>,
    fcr: usize,
}

impl Gf2m {
    /// Builds `GF(2^bits)` with primitive polynomial `primitive` and first consecutive root `fcr`.
    ///
    /// `bits` must be in `2..=12`.
    pub(crate) fn new(bits: u8, primitive: u32, fcr: usize) -> Self {
        let size = 1_usize << bits;
        let order = size - 1;
        let mut exp = vec![0_u16; order * 2 + 2];
        let mut log = vec![0_u16; size];
        let mut x = 1_u32;
        for power in 0..order {
            exp[power] = x as u16;
            exp[power + order] = x as u16;
            log[x as usize] = power as u16;
            x <<= 1;
            if x >= size as u32 {
                x ^= primitive;
            }
        }
        exp[order * 2] = exp[0];
        exp[order * 2 + 1] = exp[1];
        Self {
            size,
            exp,
            log,
            fcr,
        }
    }

    /// `GF(16)` with `x^4 + x + 1` (`0x13`), `fcr = 1` (Aztec mode message).
    pub(crate) fn aztec_param() -> Self {
        Self::new(4, 0x13, 1)
    }

    /// `GF(64)` with `x^6 + x + 1` (`0x43`), `fcr = 1` (Aztec layers 1–2 and `MaxiCode`).
    pub(crate) fn gf64() -> Self {
        Self::new(6, 0x43, 1)
    }

    /// `GF(256)` with `x^8 + x^4 + x^3 + x^2 + 1` (`0x11D`), `fcr = 0` (QR, Micro QR, `rMQR`).
    pub(crate) fn qr_256() -> Self {
        Self::new(8, 0x11D, 0)
    }

    /// `GF(256)` with `x^8 + x^5 + x^3 + x^2 + 1` (`0x12D`), `fcr = 1` (Data Matrix, Aztec L3–8).
    pub(crate) fn dm_256() -> Self {
        Self::new(8, 0x12D, 1)
    }

    /// `GF(1024)` with `x^10 + x^3 + 1` (`0x409`), `fcr = 1` (Aztec layers 9–22).
    pub(crate) fn aztec_1024() -> Self {
        Self::new(10, 0x409, 1)
    }

    /// `GF(4096)` with `x^12 + x^6 + x^5 + x^3 + 1` (`0x1069`), `fcr = 1` (Aztec layers 23–32).
    pub(crate) fn aztec_4096() -> Self {
        Self::new(12, 0x1069, 1)
    }

    /// Field cardinality `2^m`.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn size(&self) -> usize {
        self.size
    }

    /// Multiplicative group order `2^m - 1`.
    #[inline]
    pub(crate) const fn order(&self) -> usize {
        self.size - 1
    }

    /// First consecutive root exponent (`0` or `1`).
    #[inline]
    pub(crate) const fn fcr(&self) -> usize {
        self.fcr
    }

    /// Addition (and subtraction) in characteristic 2.
    #[inline]
    pub(crate) const fn add(a: u16, b: u16) -> u16 {
        a ^ b
    }

    /// Returns `alpha^power`.
    #[inline]
    pub(crate) fn exp(&self, power: usize) -> u16 {
        let order = self.order();
        self.exp[power % order]
    }

    /// Returns `log_alpha(a)` for `a != 0`.
    #[inline]
    pub(crate) fn log(&self, a: u16) -> Option<usize> {
        if a == 0 || usize::from(a) >= self.size {
            return None;
        }
        Some(usize::from(self.log[usize::from(a)]))
    }

    /// Field multiplication.
    #[inline]
    pub(crate) fn mul(&self, a: u16, b: u16) -> u16 {
        if a == 0 || b == 0 {
            return 0;
        }
        let (Some(la), Some(lb)) = (self.log(a), self.log(b)) else {
            return 0;
        };
        self.exp[la + lb]
    }

    /// Multiplicative inverse of a non-zero element.
    #[inline]
    pub(crate) fn inv(&self, a: u16) -> Option<u16> {
        let la = self.log(a)?;
        Some(self.exp[self.order() - la])
    }

    /// Field division `a / b`, returning `None` if `b == 0`.
    #[inline]
    pub(crate) fn div(&self, a: u16, b: u16) -> Option<u16> {
        let inv_b = self.inv(b)?;
        Some(self.mul(a, inv_b))
    }

    /// Raises `a` to `exponent`.
    pub(crate) fn pow(&self, a: u16, exponent: usize) -> u16 {
        if exponent == 0 {
            return 1;
        }
        let Some(la) = self.log(a) else {
            return 0;
        };
        let order = self.order();
        self.exp[(la * (exponent % order)) % order]
    }
}

/// Prime Galois field `GF(929)` with primitive root `3` (order 928) for `PDF417` and `MicroPDF417`.
#[derive(Debug, Clone)]
pub(crate) struct Gf929 {
    exp: [u16; 929],
    log: [u16; 929],
}

impl Gf929 {
    /// Prime modulus of `PDF417`.
    pub(crate) const MOD: u16 = 929;
    /// Multiplicative group order `929 - 1`.
    pub(crate) const ORDER: usize = 928;

    /// Builds `GF(929)` lookup tables for generator `3`.
    pub(crate) fn new() -> Self {
        let mut exp = [0_u16; 929];
        let mut log = [0_u16; 929];
        let mut x = 1_u32;
        for (power, slot) in exp[..Self::ORDER].iter_mut().enumerate() {
            *slot = x as u16;
            log[x as usize] = power as u16;
            x = (x * 3) % u32::from(Self::MOD);
        }
        exp[Self::ORDER] = 1;
        Self { exp, log }
    }

    /// `(a + b) mod 929`.
    #[inline]
    pub(crate) const fn add(a: u16, b: u16) -> u16 {
        let s = a + b;
        if s >= Self::MOD { s - Self::MOD } else { s }
    }

    /// `(a - b) mod 929`.
    #[inline]
    pub(crate) const fn sub(a: u16, b: u16) -> u16 {
        if a >= b { a - b } else { a + Self::MOD - b }
    }

    /// `(-a) mod 929`.
    #[inline]
    pub(crate) const fn neg(a: u16) -> u16 {
        if a == 0 { 0 } else { Self::MOD - a }
    }

    /// `(a * b) mod 929`.
    #[inline]
    pub(crate) const fn mul(a: u16, b: u16) -> u16 {
        (((a as u32) * (b as u32)) % (Self::MOD as u32)) as u16
    }

    /// Returns `3^power mod 929`.
    #[inline]
    pub(crate) fn exp(&self, power: usize) -> u16 {
        self.exp[power % Self::ORDER]
    }

    /// Multiplicative inverse of `a` mod 929.
    #[inline]
    pub(crate) fn inv(&self, a: u16) -> Option<u16> {
        let a = a % Self::MOD;
        if a == 0 {
            return None;
        }
        let la = usize::from(self.log[usize::from(a)]);
        Some(self.exp[(Self::ORDER - la) % Self::ORDER])
    }

    /// `(a / b) mod 929`.
    #[inline]
    pub(crate) fn div(&self, a: u16, b: u16) -> Option<u16> {
        let inv_b = self.inv(b)?;
        Some(Self::mul(a % Self::MOD, inv_b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gf2m_inverses_and_identities() {
        for field in [
            Gf2m::aztec_param(),
            Gf2m::gf64(),
            Gf2m::qr_256(),
            Gf2m::dm_256(),
            Gf2m::aztec_1024(),
            Gf2m::aztec_4096(),
        ] {
            let max_sample = (field.size() as u16).min(64);
            for a in 1..max_sample {
                let inv = field.inv(a).expect("non-zero element must have inverse");
                assert_eq!(field.mul(a, inv), 1, "a={a}, size={}", field.size());
                assert_eq!(field.div(a, a), Some(1));
            }
            assert_eq!(field.exp(0), 1);
            assert_eq!(field.exp(field.order()), 1);
        }
    }

    #[test]
    fn gf929_primitive_root_and_inverses() {
        let field = Gf929::new();
        assert_eq!(field.exp(0), 1);
        assert_eq!(field.exp(1), 3);
        assert_eq!(field.exp(Gf929::ORDER), 1);
        for a in 1..Gf929::MOD {
            let inv = field.inv(a).expect("non-zero mod 929 has inverse");
            assert_eq!(Gf929::mul(a, inv), 1, "a={a}");
            assert_eq!(Gf929::add(a, Gf929::neg(a)), 0);
        }
    }
}
