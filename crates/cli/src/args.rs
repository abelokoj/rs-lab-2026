//! Deterministic `MuPDF`-compatible getopt flag parser with long-flag and `--json` support.
//!
//! Supports:
//! - Clustered short boolean flags and counted repeats (`-gggg`, `-KK`, `-zfa`).
//! - Attached and separated short option values (`-r150`, `-r 150`, `-s5`, `-stm5`).
//! - GNU-style long flags (`--json`, `--help`, `--diff-dir=out`, `--diff-dir out`).
//! - `--` end-of-options delimiter and bare `-` positional stdin/stdout marker.

use std::collections::BTreeMap;

use crate::error::{CliError, CliResult};

/// Specification for a single long option (`--name`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LongFlag {
    /// Option name without leading `--`.
    pub(crate) name: &'static str,
    /// Whether this option consumes a value argument.
    pub(crate) takes_value: bool,
}

impl LongFlag {
    /// Declares a boolean long flag (`--name`).
    #[must_use]
    pub(crate) const fn switch(name: &'static str) -> Self {
        Self {
            name,
            takes_value: false,
        }
    }

    /// Declares a value-taking long flag (`--name VALUE` or `--name=VALUE`).
    #[must_use]
    pub(crate) const fn value(name: &'static str) -> Self {
        Self {
            name,
            takes_value: true,
        }
    }
}

/// Option grammar for one CLI subcommand.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FlagSpec<'a> {
    /// POSIX getopt short-option string: a letter followed by `:` takes a value.
    pub(crate) short: &'a str,
    /// Additional long options recognized alongside built-in `--json` and `--help`.
    pub(crate) long: &'a [LongFlag],
    /// When `true`, stop parsing options at the first positional argument (needed by `run` so
    /// flags after the script path belong to `scriptArgs`).
    pub(crate) stop_at_first_positional: bool,
}

/// Parsed command-line flags and positional arguments for one command invocation.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedArgs {
    /// Count of occurrences for each boolean short flag.
    short_counts: BTreeMap<char, usize>,
    /// Values collected for each value-taking short flag, in order.
    short_values: BTreeMap<char, Vec<String>>,
    /// Count of occurrences for each boolean long flag.
    long_counts: BTreeMap<String, usize>,
    /// Values collected for each value-taking long flag, in order.
    long_values: BTreeMap<String, Vec<String>>,
    /// Positional arguments in original order.
    positionals: Vec<String>,
    /// Whether `--json` was requested.
    pub(crate) json: bool,
    /// Whether `--help` was requested.
    pub(crate) help: bool,
}

impl ParsedArgs {
    /// Parses `args` according to `spec`.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] for unknown flags or missing option values.
    pub(crate) fn parse(args: &[String], spec: &FlagSpec<'_>) -> CliResult<Self> {
        let short_table = parse_short_spec(spec.short);
        let mut out = Self::default();
        let mut idx = 0;
        let mut end_of_flags = false;

        while idx < args.len() {
            let arg = &args[idx];
            idx += 1;

            if end_of_flags || arg == "-" || !arg.starts_with('-') {
                out.positionals.push(arg.clone());
                if spec.stop_at_first_positional {
                    end_of_flags = true;
                }
                continue;
            }

            if arg == "--" {
                end_of_flags = true;
                continue;
            }

            if let Some(long_body) = arg.strip_prefix("--") {
                out.parse_long(long_body, args, &mut idx, spec.long)?;
                continue;
            }

            // Short flag cluster: `-abc` or `-ofile` or `-r 150`.
            let cluster = &arg[1..];
            // Treat a negative number like `-90` as a positional if the first character is not a
            // registered short flag.
            if let Some(first) = cluster.chars().next()
                && (first.is_ascii_digit() || first == '.')
                && !short_table.contains_key(&first)
            {
                out.positionals.push(arg.clone());
                if spec.stop_at_first_positional {
                    end_of_flags = true;
                }
                continue;
            }

            let chars = cluster.char_indices();
            for (byte_pos, flag) in chars {
                if flag == 'h' && !short_table.contains_key(&'h') {
                    out.help = true;
                    continue;
                }
                let Some(&takes_value) = short_table.get(&flag) else {
                    return Err(CliError::usage(format!("unknown option '-{flag}'")));
                };
                if takes_value {
                    let rest_start = byte_pos + flag.len_utf8();
                    let value = if rest_start < cluster.len() {
                        cluster[rest_start..].to_owned()
                    } else if let Some(next) = args.get(idx) {
                        idx += 1;
                        next.clone()
                    } else {
                        return Err(CliError::usage(format!(
                            "option '-{flag}' requires an argument"
                        )));
                    };
                    out.short_values.entry(flag).or_default().push(value);
                    break;
                }
                *out.short_counts.entry(flag).or_insert(0) += 1;
            }
        }

        Ok(out)
    }

    fn parse_long(
        &mut self,
        body: &str,
        args: &[String],
        idx: &mut usize,
        long_specs: &[LongFlag],
    ) -> CliResult<()> {
        let (name, attached) = match body.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (body, None),
        };

        if name == "json" {
            if attached.is_some() {
                return Err(CliError::usage("option '--json' does not take a value"));
            }
            self.json = true;
            return Ok(());
        }
        if name == "help" {
            if attached.is_some() {
                return Err(CliError::usage("option '--help' does not take a value"));
            }
            self.help = true;
            return Ok(());
        }

        let Some(flag) = long_specs.iter().find(|spec| spec.name == name) else {
            return Err(CliError::usage(format!("unknown option '--{name}'")));
        };

        if flag.takes_value {
            let value = match attached {
                Some(v) => v.to_owned(),
                None => {
                    let Some(next) = args.get(*idx) else {
                        return Err(CliError::usage(format!(
                            "option '--{name}' requires an argument"
                        )));
                    };
                    *idx += 1;
                    next.clone()
                }
            };
            self.long_values
                .entry(name.to_owned())
                .or_default()
                .push(value);
        } else {
            if attached.is_some() {
                return Err(CliError::usage(format!(
                    "option '--{name}' does not take a value"
                )));
            }
            *self.long_counts.entry(name.to_owned()).or_insert(0) += 1;
        }
        Ok(())
    }

    /// Returns `true` if boolean short flag `flag` appeared at least once.
    #[must_use]
    pub(crate) fn has(&self, flag: char) -> bool {
        self.count(flag) > 0
    }

    /// Returns how many times boolean short flag `flag` was passed (e.g. `-gggg` -> 4).
    #[must_use]
    pub(crate) fn count(&self, flag: char) -> usize {
        self.short_counts.get(&flag).copied().unwrap_or(0)
    }

    /// Returns the last value passed to short option `flag`.
    #[must_use]
    pub(crate) fn value(&self, flag: char) -> Option<&str> {
        self.short_values
            .get(&flag)
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    /// Returns all values passed to short option `flag`, in command-line order.
    #[must_use]
    pub(crate) fn values(&self, flag: char) -> &[String] {
        self.short_values.get(&flag).map_or(&[], Vec::as_slice)
    }

    /// Returns `true` if boolean long flag `--name` was passed.
    #[must_use]
    pub(crate) fn has_long(&self, name: &str) -> bool {
        self.long_counts.get(name).copied().unwrap_or(0) > 0
    }

    /// Returns the last value passed to long option `--name`.
    #[must_use]
    pub(crate) fn long_value(&self, name: &str) -> Option<&str> {
        self.long_values
            .get(name)
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    /// Returns all values passed to long option `--name`, in command-line order.
    #[must_use]
    pub(crate) fn long_values(&self, name: &str) -> &[String] {
        self.long_values.get(name).map_or(&[], Vec::as_slice)
    }

    /// Returns all positional arguments in order.
    #[must_use]
    pub(crate) fn positionals(&self) -> &[String] {
        &self.positionals
    }

    /// Parses a numeric short flag value if present.
    pub(crate) fn parse_f32(&self, flag: char) -> CliResult<Option<f32>> {
        let Some(raw) = self.value(flag) else {
            return Ok(None);
        };
        let value: f32 = raw
            .parse()
            .map_err(|_| CliError::usage(format!("invalid numeric value {raw:?} for '-{flag}'")))?;
        if !value.is_finite() {
            return Err(CliError::usage(format!(
                "non-finite numeric value {raw:?} for '-{flag}'"
            )));
        }
        Ok(Some(value))
    }

    /// Parses a `u32` short flag value if present.
    pub(crate) fn parse_u32(&self, flag: char) -> CliResult<Option<u32>> {
        let Some(raw) = self.value(flag) else {
            return Ok(None);
        };
        let value: u32 = raw
            .parse()
            .map_err(|_| CliError::usage(format!("invalid integer value {raw:?} for '-{flag}'")))?;
        Ok(Some(value))
    }
}

fn parse_short_spec(spec: &str) -> BTreeMap<char, bool> {
    let mut table = BTreeMap::new();
    let chars: Vec<char> = spec.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == ':' {
            i += 1;
            continue;
        }
        let takes_value = chars.get(i + 1) == Some(&':');
        table.insert(ch, takes_value);
        i += if takes_value { 2 } else { 1 };
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_clustered_repeats_and_attached_values() {
        let spec = FlagSpec {
            short: "gp:o:s:K",
            long: &[LongFlag::value("out"), LongFlag::switch("strict")],
            stop_at_first_positional: false,
        };
        let args: Vec<String> = [
            "-gggg",
            "-KK",
            "-s5",
            "-p",
            "pw",
            "-oout.pdf",
            "--json",
            "--strict",
            "--out=alt.pdf",
            "in.pdf",
            "1-3",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = ParsedArgs::parse(&args, &spec).expect("parses");
        assert_eq!(parsed.count('g'), 4);
        assert_eq!(parsed.count('K'), 2);
        assert_eq!(parsed.value('s'), Some("5"));
        assert_eq!(parsed.value('p'), Some("pw"));
        assert_eq!(parsed.value('o'), Some("out.pdf"));
        assert!(parsed.json);
        assert!(parsed.has_long("strict"));
        assert_eq!(parsed.long_value("out"), Some("alt.pdf"));
        assert_eq!(parsed.positionals(), &["in.pdf", "1-3"]);
    }

    #[test]
    fn stops_at_first_positional_for_run_script_args() {
        let spec = FlagSpec {
            short: "s",
            long: &[LongFlag::switch("sandbox")],
            stop_at_first_positional: true,
        };
        let args: Vec<String> = ["--sandbox", "script.js", "--unknown", "-x", "val"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed = ParsedArgs::parse(&args, &spec).expect("parses");
        assert!(parsed.has_long("sandbox"));
        assert_eq!(
            parsed.positionals(),
            &["script.js", "--unknown", "-x", "val"]
        );
    }

    #[test]
    fn rejects_unknown_flags_and_missing_values() {
        let spec = FlagSpec {
            short: "o:",
            long: &[],
            stop_at_first_positional: false,
        };
        let bad = vec!["-Z".to_owned()];
        assert_eq!(ParsedArgs::parse(&bad, &spec).unwrap_err().exit_code(), 2);
        let missing = vec!["-o".to_owned()];
        assert_eq!(
            ParsedArgs::parse(&missing, &spec).unwrap_err().exit_code(),
            2
        );
    }
}
