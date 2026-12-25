//! Ordering of file names the way people expect.

use std::cmp::Ordering;

/// Compares two names so that `page 2` comes before `page 10`.
///
/// Runs of ASCII digits compare by value, however long, and letters compare without regard to case.
/// Names that differ only in case or leading zeros fall back to plain order, so this returns
/// [`Ordering::Equal`] only for identical names.
#[must_use]
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut rest_a, mut rest_b) = (a, b);
    loop {
        let (number_a, after_a) = split_number(rest_a);
        let (number_b, after_b) = split_number(rest_b);
        if !number_a.is_empty() && !number_b.is_empty() {
            let digits_a = number_a.trim_start_matches('0');
            let digits_b = number_b.trim_start_matches('0');
            let order = digits_a
                .len()
                .cmp(&digits_b.len())
                .then_with(|| digits_a.cmp(digits_b));
            if order.is_ne() {
                return order;
            }
            (rest_a, rest_b) = (after_a, after_b);
            continue;
        }
        let (mut chars_a, mut chars_b) = (rest_a.chars(), rest_b.chars());
        match (chars_a.next(), chars_b.next()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(char_a), Some(char_b)) => {
                let order = char_a.to_lowercase().cmp(char_b.to_lowercase());
                if order.is_ne() {
                    return order;
                }
            }
        }
        (rest_a, rest_b) = (chars_a.as_str(), chars_b.as_str());
    }
}

fn split_number(text: &str) -> (&str, &str) {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text.split_at(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_naturally() {
        let mut names = [
            "Page 10.png",
            "page 2.png",
            "page 1b.png",
            "page 1.png",
            "cover.jpg",
            "page 99999999999999999999999.png",
            "page 002.png",
            "",
        ];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            [
                "",
                "cover.jpg",
                "page 1.png",
                "page 1b.png",
                "page 002.png",
                "page 2.png",
                "Page 10.png",
                "page 99999999999999999999999.png",
            ]
        );
    }

    #[test]
    fn the_order_is_consistent() {
        let names = [
            "a", "A", "a0", "a00", "a1", "a-1", "a10", "é", "É2", "0", "00a", "z",
        ];
        for a in names {
            for b in names {
                assert_eq!(natural_cmp(a, b), natural_cmp(b, a).reverse(), "{a} {b}");
                assert_eq!(natural_cmp(a, b).is_eq(), a == b, "{a} {b}");
                for c in names {
                    if natural_cmp(a, b).is_lt() && natural_cmp(b, c).is_lt() {
                        assert!(natural_cmp(a, c).is_lt(), "{a} {b} {c}");
                    }
                }
            }
        }
    }
}
