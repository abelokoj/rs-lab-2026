//! Reads and writes the tab-separated tables in `parity/`.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

/// Reads a table whose first line names exactly these `columns`.
pub(crate) fn read<const N: usize>(
    path: &Path,
    columns: [&str; N],
) -> Result<Vec<[String; N]>, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    parse(&text, columns).map_err(|message| format!("{}: {message}", path.display()))
}

fn parse<const N: usize>(text: &str, columns: [&str; N]) -> Result<Vec<[String; N]>, String> {
    let mut lines = text.lines();
    if lines.next() != Some(columns.join("\t").as_str()) {
        return Err(format!("the first line must be: {}", columns.join(", ")));
    }
    let mut rows = Vec::new();
    for (index, line) in lines.enumerate().filter(|(_, line)| !line.is_empty()) {
        let fields: Vec<String> = line.split('\t').map(str::to_owned).collect();
        let row = <[String; N]>::try_from(fields).map_err(|fields| {
            format!("line {}: {} columns, expected {N}", index + 2, fields.len())
        })?;
        rows.push(row);
    }
    Ok(rows)
}

/// Writes a table, replacing the file only once the new text is complete.
pub(crate) fn write<const N: usize>(
    path: &Path,
    columns: [&str; N],
    rows: impl IntoIterator<Item = [String; N]>,
) -> Result<(), String> {
    let mut text = columns.join("\t");
    text.push('\n');
    for row in rows {
        // Writing to a String cannot fail.
        let _ = writeln!(text, "{}", row.join("\t"));
    }
    let draft = path.with_extension("tsv.new");
    fs::write(&draft, text)
        .and_then(|()| fs::rename(&draft, path))
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_empty_fields_and_rejects_short_rows() {
        let rows = parse("a\tb\n1\t\n", ["a", "b"]).unwrap();
        assert_eq!(rows, [["1".to_owned(), String::new()]]);
        assert!(parse("a\tb\n1\n", ["a", "b"]).is_err());
        assert!(parse("a\n", ["a", "b"]).is_err());
    }
}
