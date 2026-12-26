//! GS1 `DataBar` Omnidirectional/Stacked, `DataBarLimited`, and `DataBarExpanded`/Stacked
//! (ISO/IEC 24724) -- gated behind [`BarcodeError::Unsupported`].

use crate::{BarcodeError, BarcodeFormat, BarcodeSymbol, DecodedBarcode, EncodeOptions};

/// Gated encoder for GS1 `DataBar` Omnidirectional and Stacked.
pub(crate) fn encode_databar(
    _text: &str,
    _options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    Err(BarcodeError::unsupported(BarcodeFormat::DataBar))
}

/// Gated encoder for GS1 `DataBar` Limited.
pub(crate) fn encode_databar_limited(
    _text: &str,
    _options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    Err(BarcodeError::unsupported(BarcodeFormat::DataBarLimited))
}

/// Gated encoder for GS1 `DataBar` Expanded and Expanded Stacked.
pub(crate) fn encode_databar_expanded(
    _text: &str,
    _options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    Err(BarcodeError::unsupported(BarcodeFormat::DataBarExpanded))
}

/// Gated decoder entry point for all three GS1 `DataBar` formats.
pub(crate) fn decode_gated(format: BarcodeFormat) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    Err(BarcodeError::unsupported(format))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodeOptions, decode_pixmap, encode};

    /// Counts compositions of `sum` into `elems` positive parts each `<= max_w`, optionally
    /// requiring at least one element equal to `1` (`need_narrow`).
    fn count_compositions(sum: usize, elems: usize, max_w: usize, need_narrow: bool) -> u32 {
        if elems == 0 {
            return u32::from(sum == 0 && !need_narrow);
        }
        if sum < elems || sum > elems * max_w {
            return 0;
        }
        let mut dp = [[[0_u32; 2]; 32]; 8];
        dp[0][0][0] = 1;
        for k in 1..=elems {
            for s in k..=sum.min(k * max_w) {
                let mut c0 = 0_u32;
                let mut c1 = 0_u32;
                for w in 1..=max_w.min(s) {
                    if w == 1 {
                        c1 += dp[k - 1][s - 1][0] + dp[k - 1][s - 1][1];
                    } else {
                        c0 += dp[k - 1][s - w][0];
                        c1 += dp[k - 1][s - w][1];
                    }
                }
                dp[k][s][0] = c0;
                dp[k][s][1] = c1;
            }
        }
        if need_narrow {
            dp[elems][sum][1]
        } else {
            dp[elems][sum][0] + dp[elems][sum][1]
        }
    }

    /// Unranks `val` into `N` positive widths summing to `total`, each `<= max_w`, matching
    /// ISO/IEC 24724 Annex B lexicographical order (`w = 1, 2, ...`).
    fn rss_widths<const N: usize>(
        mut val: u32,
        total: usize,
        max_w: usize,
        no_narrow: bool,
    ) -> [u8; N] {
        let mut out = [1_u8; N];
        let mut rem_sum = total;
        let mut need_narrow = no_narrow;
        for (i, slot) in out[..N - 1].iter_mut().enumerate() {
            let rem_elems = N - 1 - i;
            let mut chosen = 1_usize;
            for w in 1..=max_w {
                if rem_sum < w + rem_elems {
                    break;
                }
                let next_need = need_narrow && w != 1;
                let sub = count_compositions(rem_sum - w, rem_elems, max_w, next_need);
                if val < sub {
                    chosen = w;
                    need_narrow = next_need;
                    break;
                }
                val -= sub;
            }
            *slot = chosen as u8;
            rem_sum -= chosen;
        }
        out[N - 1] = rem_sum as u8;
        out
    }

    /// Inverse of [`rss_widths`]: computes the combinatorial rank of `widths`.
    fn rss_value<const N: usize>(widths: &[u8; N], max_w: usize, no_narrow: bool) -> Option<u32> {
        let total: usize = widths.iter().map(|&w| usize::from(w)).sum();
        let has_narrow = widths.contains(&1);
        if no_narrow && !has_narrow {
            return None;
        }
        for &w in widths {
            if w == 0 || usize::from(w) > max_w {
                return None;
            }
        }
        let mut val = 0_u32;
        let mut rem_sum = total;
        let mut need_narrow = no_narrow;
        for (i, &width) in widths[..N - 1].iter().enumerate() {
            let rem_elems = N - 1 - i;
            let target = usize::from(width);
            for w in 1..target {
                if rem_sum >= w + rem_elems {
                    let next_need = need_narrow && w != 1;
                    val += count_compositions(rem_sum - w, rem_elems, max_w, next_need);
                }
            }
            rem_sum -= target;
            if target == 1 {
                need_narrow = false;
            }
        }
        Some(val)
    }

    #[test]
    fn rss_ranking_is_exact_bijection() {
        for v in [0_u32, 1, 17, 80, 160] {
            let w = rss_widths::<4>(v, 12, 8, false);
            assert_eq!(rss_value(&w, 8, false), Some(v));
        }
        for v in [0_u32, 1, 50, 125] {
            let w = rss_widths::<4>(v, 12, 8, true);
            assert_eq!(rss_value(&w, 8, true), Some(v));
        }
        for v in [0_u32, 1, 42, 88] {
            let w = rss_widths::<7>(v, 11, 5, false);
            assert_eq!(rss_value(&w, 5, false), Some(v));
        }
    }

    #[test]
    fn databar_formats_are_gated_behind_unsupported() {
        let enc = EncodeOptions::default();
        let qr_pm = encode(BarcodeFormat::QrCode, "PROBE", &enc)
            .expect("qr encode")
            .to_pixmap(4)
            .expect("pixmap");
        for fmt in [
            BarcodeFormat::DataBar,
            BarcodeFormat::DataBarLimited,
            BarcodeFormat::DataBarExpanded,
        ] {
            assert!(matches!(
                encode(fmt, "01234567890128", &enc),
                Err(BarcodeError::Unsupported(got)) if got == fmt
            ));
            let dec = DecodeOptions {
                formats: vec![fmt],
                ..DecodeOptions::default()
            };
            assert!(matches!(
                decode_pixmap(&qr_pm, &dec),
                Err(BarcodeError::Unsupported(got)) if got == fmt
            ));
        }
    }
}
