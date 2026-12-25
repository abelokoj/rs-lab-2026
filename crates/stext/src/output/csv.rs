//! Tables as comma-separated values, as in RFC 4180.

use std::io::{self, Write};

use crate::{Table, TextPage};

/// Writes a table without its first `skipped` rows.
pub(super) fn write(
    out: &mut dyn Write,
    page: &TextPage,
    table: &Table,
    skipped: usize,
) -> io::Result<()> {
    for row in page.table_rows(table).iter().skip(skipped) {
        let cells: Vec<String> = page.row_text(row).iter().map(|text| quoted(text)).collect();
        write!(out, "{}\r\n", cells.join(","))?;
    }
    Ok(())
}

fn quoted(text: &str) -> String {
    let needs_quotes = text.contains([',', '"', '\r', '\n'])
        || text.starts_with(char::is_whitespace)
        || text.ends_with(char::is_whitespace);
    if needs_quotes {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_characters_are_quoted() {
        assert_eq!(quoted("1.5"), "1.5");
        assert_eq!(quoted("a, \"b\""), "\"a, \"\"b\"\"\"");
        assert_eq!(quoted(" a"), "\" a\"");
    }
}
