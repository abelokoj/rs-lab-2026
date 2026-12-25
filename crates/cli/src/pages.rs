//! `MuPDF`-compatible page range parser (`1-5,odd,even,N-1,r1,all`).

use crate::error::{CliError, CliResult};

/// Parses one or more `MuPDF`-style page-range specifications into 0-based page indices.
///
/// Supported syntax (comma-separated terms, 1-based page numbers):
/// - Single page: `1`, `N` (last page), `r1` (last page), `r2` (second-to-last)
/// - Inclusive range: `2-5`, `5-2` (reversed), `1-N`, `N-1`, `3-` (3 to end), `-5` (1 to 5)
/// - Keywords: `all`, `odd` (1, 3, 5, ...), `even` (2, 4, 6, ...)
/// - Parity-filtered range: `odd:1-10`, `even:1-10`
///
/// When `specs` is empty, returns `0..page_count`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if a range token is malformed or selects an out-of-range page.
pub(crate) fn parse_page_ranges(specs: &[String], page_count: usize) -> CliResult<Vec<usize>> {
    if specs.is_empty() {
        return Ok((0..page_count).collect());
    }
    let mut result = Vec::new();
    for spec in specs {
        parse_single_spec(spec, page_count, &mut result)?;
    }
    Ok(result)
}

/// Parses a single comma-separated page-range string into 0-based page indices.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for invalid syntax or out-of-bounds page numbers.
pub(crate) fn parse_page_range(spec: &str, page_count: usize) -> CliResult<Vec<usize>> {
    let mut out = Vec::new();
    parse_single_spec(spec, page_count, &mut out)?;
    Ok(out)
}

fn parse_single_spec(spec: &str, page_count: usize, out: &mut Vec<usize>) -> CliResult<()> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    for raw_token in trimmed.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower == "all" || lower == "*" {
            out.extend(0..page_count);
            continue;
        }
        if lower == "odd" {
            out.extend((0..page_count).filter(|&i| i % 2 == 0));
            continue;
        }
        if lower == "even" {
            out.extend((0..page_count).filter(|&i| i % 2 == 1));
            continue;
        }

        // Optional `odd:` / `even:` prefix over a sub-range.
        let (parity, body) = if let Some(rest) = lower.strip_prefix("odd:") {
            (Some(0_usize), rest)
        } else if let Some(rest) = lower.strip_prefix("even:") {
            (Some(1_usize), rest)
        } else {
            (None, token)
        };

        let mut expanded = Vec::new();
        if let Some((start_s, end_s)) = body.split_once('-') {
            if page_count == 0 {
                return Err(CliError::usage(format!(
                    "page range {token:?} invalid for empty document"
                )));
            }
            let start = if start_s.trim().is_empty() {
                0
            } else {
                parse_page_endpoint(start_s.trim(), page_count)?
            };
            let end = if end_s.trim().is_empty() {
                page_count - 1
            } else {
                parse_page_endpoint(end_s.trim(), page_count)?
            };
            if start <= end {
                expanded.extend(start..=end);
            } else {
                expanded.extend((end..=start).rev());
            }
        } else {
            let page = parse_page_endpoint(body.trim(), page_count)?;
            expanded.push(page);
        }

        match parity {
            Some(rem) => out.extend(expanded.into_iter().filter(|&i| i % 2 == rem)),
            None => out.extend(expanded),
        }
    }
    Ok(())
}

fn parse_page_endpoint(token: &str, page_count: usize) -> CliResult<usize> {
    if page_count == 0 {
        return Err(CliError::usage(format!(
            "page {token:?} out of range: document has 0 pages"
        )));
    }
    if token.eq_ignore_ascii_case("n") || token.eq_ignore_ascii_case("end") {
        return Ok(page_count - 1);
    }
    if let Some(rest) = token
        .strip_prefix('r')
        .or_else(|| token.strip_prefix('R'))
        .filter(|s| !s.is_empty())
    {
        let from_end: usize = rest
            .parse()
            .map_err(|_| CliError::usage(format!("invalid reverse page number {token:?}")))?;
        if from_end == 0 || from_end > page_count {
            return Err(CliError::usage(format!(
                "reverse page {token:?} out of range for {page_count} page(s)"
            )));
        }
        return Ok(page_count - from_end);
    }
    let one_based: usize = token
        .parse()
        .map_err(|_| CliError::usage(format!("invalid page number {token:?}")))?;
    if one_based == 0 || one_based > page_count {
        return Err(CliError::usage(format!(
            "page {one_based} out of range (document has {page_count} page(s))"
        )));
    }
    Ok(one_based - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_mupdf_page_ranges() {
        assert_eq!(parse_page_range("1-3", 5).expect("range"), vec![0, 1, 2]);
        assert_eq!(parse_page_range("N-1", 4).expect("rev"), vec![3, 2, 1, 0]);
        assert_eq!(parse_page_range("odd", 5).expect("odd"), vec![0, 2, 4]);
        assert_eq!(parse_page_range("even", 5).expect("even"), vec![1, 3]);
        assert_eq!(
            parse_page_range("r2-r1,1", 5).expect("reverse"),
            vec![3, 4, 0]
        );
        assert_eq!(parse_page_range("3-", 5).expect("open end"), vec![2, 3, 4]);
        assert_eq!(parse_page_range("-2", 5).expect("open start"), vec![0, 1]);
        assert_eq!(
            parse_page_range("odd:2-5", 5).expect("filtered"),
            vec![2, 4]
        );
    }

    #[test]
    fn rejects_zero_and_out_of_range_pages() {
        assert!(parse_page_range("0", 5).is_err());
        assert!(parse_page_range("6", 5).is_err());
        assert!(parse_page_range("r6", 5).is_err());
        assert!(parse_page_range("abc", 5).is_err());
    }
}
