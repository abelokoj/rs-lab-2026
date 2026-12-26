//! Generic Reed-Solomon encoding and Berlekamp-Massey + Chien + Forney decoding.
//!
//! Supports arbitrary binary extension fields [`Gf2m`] (`fcr = 0` or `fcr = 1`) and prime
//! field [`Gf929`] (`PDF417` / `MicroPDF417`).

use crate::gf::{Gf2m, Gf929};

/// Computes the Reed-Solomon generator polynomial over `GF(2^m)` of degree `ec_len`:
/// `G(x) = prod_{i=0..ec_len} (x + alpha^(fcr + i))`, stored highest-degree first (`G[0] = 1`).
pub(crate) fn gf2m_generator(field: &Gf2m, ec_len: usize) -> Vec<u16> {
    let mut poly = vec![1_u16];
    for i in 0..ec_len {
        let root = field.exp(field.fcr() + i);
        let mut next = vec![0_u16; poly.len() + 1];
        for (idx, &coeff) in poly.iter().enumerate() {
            next[idx] = Gf2m::add(next[idx], coeff);
            next[idx + 1] = Gf2m::add(next[idx + 1], field.mul(coeff, root));
        }
        poly = next;
    }
    poly
}

/// Encodes `data` over `GF(2^m)`, returning the `ec_len` error correction codewords.
pub(crate) fn gf2m_encode(field: &Gf2m, data: &[u16], ec_len: usize) -> Vec<u16> {
    if ec_len == 0 {
        return Vec::new();
    }
    let generator = gf2m_generator(field, ec_len);
    let mut rem = vec![0_u16; ec_len];
    for &symbol in data {
        let factor = Gf2m::add(symbol, rem[0]);
        for i in 0..ec_len - 1 {
            rem[i] = Gf2m::add(rem[i + 1], field.mul(generator[i + 1], factor));
        }
        rem[ec_len - 1] = field.mul(generator[ec_len], factor);
    }
    rem
}

/// Byte-slice convenience wrapper around [`gf2m_encode`] for `GF(256)`.
pub(crate) fn gf256_encode(field: &Gf2m, data: &[u8], ec_len: usize) -> Vec<u8> {
    let wide: Vec<u16> = data.iter().map(|&b| u16::from(b)).collect();
    gf2m_encode(field, &wide, ec_len)
        .into_iter()
        .map(|v| v as u8)
        .collect()
}

/// Decodes and corrects `codewords` (`data || ec`) in place over `GF(2^m)`.
///
/// Returns `Ok(num_corrected)` on success, or `Err(())` if errors exceed correction capacity.
pub(crate) fn gf2m_decode(field: &Gf2m, codewords: &mut [u16], ec_len: usize) -> Result<usize, ()> {
    let n = codewords.len();
    if ec_len == 0 || n <= ec_len || n > field.order() {
        return if ec_len == 0 { Ok(0) } else { Err(()) };
    }
    // 1. Syndromes S_j = R(alpha^(fcr + j)).
    let mut syndromes = vec![0_u16; ec_len];
    let mut has_error = false;
    for (j, syn) in syndromes.iter_mut().enumerate() {
        let x = field.exp(field.fcr() + j);
        let mut acc = 0_u16;
        for &c in codewords.iter() {
            acc = Gf2m::add(field.mul(acc, x), c);
        }
        *syn = acc;
        if acc != 0 {
            has_error = true;
        }
    }
    if !has_error {
        return Ok(0);
    }

    // 2. Berlekamp-Massey for error locator Lambda(x) (low-degree first, Lambda[0] = 1).
    let mut c = vec![1_u16];
    let mut b = vec![1_u16];
    let mut l = 0_usize;
    let mut m = 1_usize;
    let mut bb = 1_u16;
    for step in 0..ec_len {
        let mut d = syndromes[step];
        for i in 1..=l {
            if let Some(&ci) = c.get(i) {
                d = Gf2m::add(d, field.mul(ci, syndromes[step - i]));
            }
        }
        if d == 0 {
            m += 1;
        } else {
            let t = c.clone();
            let coef = field.div(d, bb).ok_or(())?;
            if c.len() < b.len() + m {
                c.resize(b.len() + m, 0);
            }
            for (i, &bi) in b.iter().enumerate() {
                c[i + m] = Gf2m::add(c[i + m], field.mul(coef, bi));
            }
            if 2 * l <= step {
                l = step + 1 - l;
                b = t;
                bb = d;
                m = 1;
            } else {
                m += 1;
            }
        }
    }
    while c.len() > 1 && c.last() == Some(&0) {
        c.pop();
    }
    let num_errors = c.len() - 1;
    if num_errors == 0 || num_errors * 2 > ec_len {
        return Err(());
    }

    // 3. Chien search over codeword degrees p in 0..n (array index = n - 1 - p).
    let order = field.order();
    let mut locations = Vec::with_capacity(num_errors);
    for p in 0..n {
        let x_inv = field.exp((order - (p % order)) % order);
        let mut eval = 0_u16;
        let mut x_pow = 1_u16;
        for &coeff in &c {
            eval = Gf2m::add(eval, field.mul(coeff, x_pow));
            x_pow = field.mul(x_pow, x_inv);
        }
        if eval == 0 {
            locations.push((p, field.exp(p), x_inv));
        }
    }
    if locations.len() != num_errors {
        return Err(());
    }

    // 4. Error evaluator Omega(x) = (S(x) * Lambda(x)) mod x^ec_len.
    let mut omega = vec![0_u16; ec_len];
    for (i, &si) in syndromes.iter().enumerate() {
        for (j, &lj) in c.iter().enumerate() {
            if i + j < ec_len {
                omega[i + j] = Gf2m::add(omega[i + j], field.mul(si, lj));
            }
        }
    }

    // 5. Forney formula in characteristic 2:
    //    e_k = X_k^(1 - fcr) * Omega(X_k^-1) / Lambda'(X_k^-1).
    for &(p, x_k, x_inv) in &locations {
        let mut num = 0_u16;
        let mut x_pow = 1_u16;
        for &oi in &omega {
            num = Gf2m::add(num, field.mul(oi, x_pow));
            x_pow = field.mul(x_pow, x_inv);
        }
        let mut denom = 0_u16;
        let mut x_pow_even = 1_u16;
        let x_inv_sq = field.mul(x_inv, x_inv);
        let mut i = 1_usize;
        while i < c.len() {
            denom = Gf2m::add(denom, field.mul(c[i], x_pow_even));
            x_pow_even = field.mul(x_pow_even, x_inv_sq);
            i += 2;
        }
        if denom == 0 {
            return Err(());
        }
        let scale = match field.fcr() {
            0 => x_k,
            1 => 1,
            fcr => {
                let shift = (order + 1 - (fcr % order)) % order;
                field.pow(x_k, shift)
            }
        };
        let mag = field.mul(scale, field.div(num, denom).ok_or(())?);
        let idx = n - 1 - p;
        codewords[idx] = Gf2m::add(codewords[idx], mag);
    }

    // 6. Re-verify zero syndromes.
    for j in 0..ec_len {
        let x = field.exp(field.fcr() + j);
        let mut acc = 0_u16;
        for &cw in codewords.iter() {
            acc = Gf2m::add(field.mul(acc, x), cw);
        }
        if acc != 0 {
            return Err(());
        }
    }
    Ok(num_errors)
}

/// Byte-slice convenience wrapper around [`gf2m_decode`] for `GF(256)`.
pub(crate) fn gf256_decode(field: &Gf2m, codewords: &mut [u8], ec_len: usize) -> Result<usize, ()> {
    let mut wide: Vec<u16> = codewords.iter().map(|&b| u16::from(b)).collect();
    let fixed = gf2m_decode(field, &mut wide, ec_len)?;
    for (dst, src) in codewords.iter_mut().zip(wide) {
        *dst = src as u8;
    }
    Ok(fixed)
}

/// Computes the `GF(929)` Reed-Solomon generator polynomial with first consecutive root `fcr`:
/// `G(x) = prod_{i=0..ec_len} (x - 3^(fcr + i))` (highest-degree first, `G[0] = 1`).
///
/// ISO/IEC 15438 (`PDF417`) uses `fcr = 1`; ISO/IEC 24728 (`MicroPDF417`) uses `fcr = 465`
/// (`3^465 == -3 mod 929`, i.e., `prod_{i=1..=ec_len} (x + 3^i)`).
pub(crate) fn gf929_generator_fcr(field: &Gf929, ec_len: usize, fcr: usize) -> Vec<u16> {
    let mut poly = vec![1_u16];
    for i in 0..ec_len {
        let root = field.exp(fcr + i);
        let mut next = vec![0_u16; poly.len() + 1];
        for (idx, &coeff) in poly.iter().enumerate() {
            next[idx] = Gf929::add(next[idx], coeff);
            let sub_term = Gf929::mul(coeff, root);
            next[idx + 1] = Gf929::sub(next[idx + 1], sub_term);
        }
        poly = next;
    }
    poly
}

/// Computes the `PDF417` Reed-Solomon generator polynomial over `GF(929)` (`fcr = 1`).
pub(crate) fn gf929_generator(field: &Gf929, ec_len: usize) -> Vec<u16> {
    gf929_generator_fcr(field, ec_len, 1)
}

/// Encodes `data` over `GF(929)` with first consecutive root `fcr`, returning the negated
/// remainder codewords so that `R(3^(fcr + i)) = 0 (mod 929)` for `i = 0..ec_len`.
pub(crate) fn gf929_encode_fcr(field: &Gf929, data: &[u16], ec_len: usize, fcr: usize) -> Vec<u16> {
    if ec_len == 0 {
        return Vec::new();
    }
    let generator = gf929_generator_fcr(field, ec_len, fcr);
    let mut rem = vec![0_u16; ec_len];
    for &symbol in data {
        let factor = Gf929::add(symbol % Gf929::MOD, rem[0]);
        for i in 0..ec_len - 1 {
            let term = Gf929::mul(generator[i + 1], factor);
            rem[i] = Gf929::sub(rem[i + 1], term);
        }
        let last_term = Gf929::mul(generator[ec_len], factor);
        rem[ec_len - 1] = Gf929::neg(last_term);
    }
    rem.into_iter().map(Gf929::neg).collect()
}

/// Encodes `data` over `GF(929)` per ISO/IEC 15438 (`fcr = 1`), returning the negated remainder
/// codewords so that `R(3^i) = 0 (mod 929)` for `i = 1..=ec_len`.
pub(crate) fn gf929_encode(field: &Gf929, data: &[u16], ec_len: usize) -> Vec<u16> {
    gf929_encode_fcr(field, data, ec_len, 1)
}

/// Decodes and corrects `codewords` (`data || ec`) in place over `GF(929)` with arbitrary `fcr`.
pub(crate) fn gf929_decode_fcr(
    field: &Gf929,
    codewords: &mut [u16],
    ec_len: usize,
    fcr: usize,
) -> Result<usize, ()> {
    let n = codewords.len();
    if ec_len == 0 || n <= ec_len || n > Gf929::ORDER {
        return if ec_len == 0 { Ok(0) } else { Err(()) };
    }
    for cw in codewords.iter_mut() {
        *cw %= Gf929::MOD;
    }

    // 1. Syndromes S_j = R(3^(fcr + j)) mod 929.
    let mut syndromes = vec![0_u16; ec_len];
    let mut has_error = false;
    for (j, syn) in syndromes.iter_mut().enumerate() {
        let x = field.exp(fcr + j);
        let mut acc = 0_u16;
        for &c in codewords.iter() {
            acc = Gf929::add(Gf929::mul(acc, x), c);
        }
        *syn = acc;
        if acc != 0 {
            has_error = true;
        }
    }
    if !has_error {
        return Ok(0);
    }

    // 2. Berlekamp-Massey over GF(929).
    let mut c = vec![1_u16];
    let mut b = vec![1_u16];
    let mut l = 0_usize;
    let mut m = 1_usize;
    let mut bb = 1_u16;
    for step in 0..ec_len {
        let mut d = syndromes[step];
        for i in 1..=l {
            if let Some(&ci) = c.get(i) {
                d = Gf929::add(d, Gf929::mul(ci, syndromes[step - i]));
            }
        }
        if d == 0 {
            m += 1;
        } else {
            let t = c.clone();
            let coef = field.div(d, bb).ok_or(())?;
            if c.len() < b.len() + m {
                c.resize(b.len() + m, 0);
            }
            for (i, &bi) in b.iter().enumerate() {
                c[i + m] = Gf929::sub(c[i + m], Gf929::mul(coef, bi));
            }
            if 2 * l <= step {
                l = step + 1 - l;
                b = t;
                bb = d;
                m = 1;
            } else {
                m += 1;
            }
        }
    }
    while c.len() > 1 && c.last() == Some(&0) {
        c.pop();
    }
    let num_errors = c.len() - 1;
    if num_errors == 0 || num_errors * 2 > ec_len {
        return Err(());
    }

    // 3. Chien search over degrees p in 0..n (index = n - 1 - p).
    let mut locations = Vec::with_capacity(num_errors);
    for p in 0..n {
        let x_inv = field.exp((Gf929::ORDER - (p % Gf929::ORDER)) % Gf929::ORDER);
        let mut eval = 0_u16;
        let mut x_pow = 1_u16;
        for &coeff in &c {
            eval = Gf929::add(eval, Gf929::mul(coeff, x_pow));
            x_pow = Gf929::mul(x_pow, x_inv);
        }
        if eval == 0 {
            locations.push((p, x_inv));
        }
    }
    if locations.len() != num_errors {
        return Err(());
    }

    // 4. Error evaluator Omega(x) = (S(x) * Lambda(x)) mod x^ec_len.
    let mut omega = vec![0_u16; ec_len];
    for (i, &si) in syndromes.iter().enumerate() {
        for (j, &lj) in c.iter().enumerate() {
            if i + j < ec_len {
                omega[i + j] = Gf929::add(omega[i + j], Gf929::mul(si, lj));
            }
        }
    }

    // 5. Forney over GF(929) for arbitrary fcr:
    //    e_k = -X_k^(1 - fcr) * Omega(X_k^-1) / Lambda'(X_k^-1).
    let fcr_shift = (Gf929::ORDER + 1 - (fcr % Gf929::ORDER)) % Gf929::ORDER;
    for &(p, x_inv) in &locations {
        let mut num = 0_u16;
        let mut x_pow = 1_u16;
        for &oi in &omega {
            num = Gf929::add(num, Gf929::mul(oi, x_pow));
            x_pow = Gf929::mul(x_pow, x_inv);
        }
        let mut denom = 0_u16;
        let mut x_pow_d = 1_u16;
        for (i, &ci) in c.iter().enumerate().skip(1) {
            let term = Gf929::mul((i % usize::from(Gf929::MOD)) as u16, ci);
            denom = Gf929::add(denom, Gf929::mul(term, x_pow_d));
            x_pow_d = Gf929::mul(x_pow_d, x_inv);
        }
        if denom == 0 {
            return Err(());
        }
        let scale = field.exp((p * fcr_shift) % Gf929::ORDER);
        let ratio = field.div(num, denom).ok_or(())?;
        let mag = Gf929::neg(Gf929::mul(scale, ratio));
        let idx = n - 1 - p;
        codewords[idx] = Gf929::sub(codewords[idx], mag);
    }

    // 6. Re-verify zero syndromes.
    for j in 0..ec_len {
        let x = field.exp(fcr + j);
        let mut acc = 0_u16;
        for &cw in codewords.iter() {
            acc = Gf929::add(Gf929::mul(acc, x), cw);
        }
        if acc != 0 {
            return Err(());
        }
    }
    Ok(num_errors)
}

/// Decodes and corrects `codewords` (`data || ec`) in place over `GF(929)` (`fcr = 1`, `alpha = 3`).
pub(crate) fn gf929_decode(
    field: &Gf929,
    codewords: &mut [u16],
    ec_len: usize,
) -> Result<usize, ()> {
    gf929_decode_fcr(field, codewords, ec_len, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gf2m_round_trip_and_error_recovery() {
        for field in [
            Gf2m::aztec_param(),
            Gf2m::gf64(),
            Gf2m::qr_256(),
            Gf2m::dm_256(),
            Gf2m::aztec_1024(),
            Gf2m::aztec_4096(),
        ] {
            let mask = (field.size() - 1) as u16;
            let data: Vec<u16> = (1..=7).map(|i| (i * 5) & mask).collect();
            let ec_len = 6;
            let ec = gf2m_encode(&field, &data, ec_len);
            let mut msg = data.clone();
            msg.extend_from_slice(&ec);
            let original = msg.clone();

            // Corrupt up to ec_len / 2 = 3 arbitrary positions.
            msg[0] ^= 1;
            msg[4] ^= 3 & mask;
            msg[10] ^= 7 & mask;
            let fixed = gf2m_decode(&field, &mut msg, ec_len).expect("must recover 3 errors");
            assert_eq!(fixed, 3);
            assert_eq!(msg, original);
        }
    }

    #[test]
    fn gf929_round_trip_and_error_recovery() {
        let field = Gf929::new();
        let data = [5_u16, 453, 178, 121, 239, 900, 12, 888];
        let ec_len = 8;
        let ec = gf929_encode(&field, &data, ec_len);
        let mut msg = data.to_vec();
        msg.extend_from_slice(&ec);
        let original = msg.clone();

        // Corrupt 4 positions (ec_len / 2).
        msg[1] = (msg[1] + 77) % Gf929::MOD;
        msg[3] = (msg[3] + 501) % Gf929::MOD;
        msg[9] = (msg[9] + 13) % Gf929::MOD;
        msg[15] = (msg[15] + 920) % Gf929::MOD;
        let fixed = gf929_decode(&field, &mut msg, ec_len).expect("must recover 4 GF(929) errors");
        assert_eq!(fixed, 4);
        assert_eq!(msg, original);
    }
}
