//! Reading option values with checks.

use std::ops::RangeInclusive;

use rupdf_core::options::Options;

use crate::OutputError;
use crate::error::invalid;

/// Takes a whole number within a range.
pub(crate) fn take_integer(
    options: &mut Options,
    name: &str,
    range: RangeInclusive<u32>,
    expected: &'static str,
) -> Result<Option<u32>, OutputError> {
    let Some(value) = options.take_string(name) else {
        return Ok(None);
    };
    match value.parse() {
        Ok(number) if range.contains(&number) => Ok(Some(number)),
        _ => Err(invalid(name, value, expected)),
    }
}

/// Takes a word from a list and returns what it stands for.
pub(crate) fn take_choice<T: Clone>(
    options: &mut Options,
    name: &str,
    choices: &[(&str, T)],
    expected: &'static str,
) -> Result<Option<T>, OutputError> {
    let Some(value) = options.take_string(name) else {
        return Ok(None);
    };
    match choices.iter().find(|(word, _)| *word == value) {
        Some((_, choice)) => Ok(Some(choice.clone())),
        None => Err(invalid(name, value, expected)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_out_of_range_are_refused() {
        let mut options = Options::parse("a=5,b=6,c=x,d=on").expect("valid syntax");
        let mut take = |name| take_integer(&mut options, name, 1..=5, "1 to 5");
        assert_eq!(take("a").ok(), Some(Some(5)));
        assert_eq!(take("e").ok(), Some(None));
        assert!(take("b").is_err());
        assert!(take("c").is_err());
        let choice = take_choice(&mut options, "d", &[("on", 1), ("off", 2)], "on or off");
        assert_eq!(choice.ok(), Some(Some(1)));
    }
}
