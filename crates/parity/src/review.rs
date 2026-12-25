//! Shows the differences that have no verdict, side by side, on one HTML page.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cases::Case;
use crate::compare::Rule;
use crate::pnm::{Image, Pages};
use crate::program::{self, Ending, Oracle, PageRequest, Program};
use crate::run::{self, Finding, RunOptions, Status};

const DRAW_LIMIT: Duration = Duration::from_secs(120);
/// Lines of text shown before and after the first difference.
const CONTEXT_LINES: usize = 4;
/// Longest line shown, in characters.
const LINE_LENGTH: usize = 400;

const HEAD: &str = r#"<!DOCTYPE html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width">
<title>RuPDF: differences without a verdict</title>
<style>
:root { color-scheme: light dark; }
body { font: 1rem/1.5 system-ui, sans-serif; margin: 2rem; }
section { border-top: 1px solid; padding-block: 1rem; }
h2 { font-size: 1.2rem; margin: 0; }
.views { display: flex; gap: 1rem; overflow-x: auto; align-items: start; }
figure { margin: 0; flex: 0 0 auto; }
img { display: block; max-width: 40rem; border: 1px solid; background: white; }
pre { white-space: pre-wrap; overflow-wrap: anywhere; max-width: 40rem; border: 1px solid; padding: 0.5rem; }
code { overflow-wrap: anywhere; }
</style>
<h1>Differences without a verdict</h1>
<p>Decide each one by the standard, then by known truth, then by what most programs do. Copy its row
into <code>parity/verdicts.tsv</code> with <code>better</code>, <code>equal</code>, or
<code>worse</code>, and your evidence. A new result from RuPDF needs a new verdict.</p>
"#;

/// Lists the open differences among the cases due by `phase` and writes the page.
pub(crate) fn review(root: PathBuf, phase: u8, options: RunOptions) -> Result<(), String> {
    let results = run::evaluate(root.clone(), phase, options)?;
    let others = Oracle::find(&root).map_or_else(|_| Vec::new(), |oracle| oracle.others(&root));
    let folder = program::work_folder(&root, "review")?;
    let mut page = HEAD.to_owned();
    let mut open = 0_usize;
    for (case, status) in &results {
        match status {
            Status::Open {
                finding,
                ours_sha256,
            } => {
                open += 1;
                println!("{}: {}", case.id, finding.what);
                let views = views(&root, &folder, case, finding, &others)?;
                section(&mut page, case, finding, ours_sha256, &views);
            }
            Status::Broken(error) => println!("{}: {error}", case.id),
            Status::Same | Status::Judged(_) => {}
        }
    }
    if open == 0 {
        page.push_str("<p>There are none.</p>\n");
    }
    let path = folder.join("index.html");
    fs::write(&path, page).map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    println!("{open} differences without a verdict: {}", path.display());
    Ok(())
}

fn section(page: &mut String, case: &Case, finding: &Finding, ours_sha256: &str, views: &str) {
    // Writing to a String cannot fail.
    let _ = writeln!(
        page,
        "<section>\n<h2>{id}</h2>\n<p>{what}</p>\n<p><code>{command}</code></p>\n\
         <div class=\"views\">\n{views}</div>\n\
         <p>Row: <code>{id}&#9;VERDICT&#9;EVIDENCE&#9;{ours_sha256}</code></p>\n</section>",
        id = escape(&case.id),
        what = escape(&finding.what),
        command = escape(&case.command),
    );
}

/// Shows what each program made of the case.
fn views(
    root: &Path,
    folder: &Path,
    case: &Case,
    finding: &Finding,
    others: &[Box<dyn Program>],
) -> Result<String, String> {
    let mut html = String::new();
    let sides = [("RuPDF", &finding.ours), ("MuPDF", &finding.reference)];
    if finding.rule != Rule::Raster {
        for (name, path) in sides {
            text_view(&mut html, name, &excerpt(&read(path)?, finding));
        }
        return Ok(html);
    }
    let page = finding.difference.page.max(1);
    let index = usize::try_from(page - 1).unwrap_or(usize::MAX);
    for (name, path) in sides {
        let image = Pages::new(&read(path)?).nth(index);
        image_view(&mut html, folder, case, name, image.and_then(Result::ok))?;
    }
    let Some(input) = case.page_input() else {
        return Ok(html);
    };
    for other in others {
        let stem = folder.join(format!("{}-{}", case.id, other.name()));
        let output = format!(
            "{}/{}-{}.ppm",
            program::work_path("review"),
            case.id,
            other.name()
        );
        let arguments = other.draw_page(&PageRequest {
            input: &input.file,
            page: input.first_page.saturating_add(page - 1),
            dpi: input.dpi,
            output: &output,
        });
        let finished = other.launcher().run(root, &arguments, &stem, DRAW_LIMIT)?;
        let image = if finished.ending == Ending::Succeeded {
            Pages::new(&read(&root.join(&output))?)
                .next()
                .and_then(Result::ok)
        } else {
            None
        };
        image_view(&mut html, folder, case, other.name(), image)?;
    }
    Ok(html)
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

/// Adds one image, saved beside the page as PNG because browsers do not show PNM files.
fn image_view(
    html: &mut String,
    folder: &Path,
    case: &Case,
    name: &str,
    image: Option<Image>,
) -> Result<(), String> {
    let Some(image) = image else {
        text_view(html, name, "No image.");
        return Ok(());
    };
    let file = format!("{}-{name}.png", case.id);
    save_png(&folder.join(&file), &image)
        .map_err(|error| format!("cannot write {file}: {error}"))?;
    let _ = writeln!(
        html,
        "<figure><figcaption>{name}</figcaption>\
         <img src=\"{file}\" alt=\"The page as {name} draws it\" width=\"{}\"></figure>",
        image.width
    );
    Ok(())
}

fn save_png(path: &Path, image: &Image) -> Result<(), png::EncodingError> {
    let mut encoder = png::Encoder::new(
        BufWriter::new(File::create(path)?),
        image.width,
        image.height,
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&image.to_rgb())?;
    writer.finish()
}

fn text_view(html: &mut String, name: &str, text: &str) {
    let _ = writeln!(
        html,
        "<figure><figcaption>{name}</figcaption><pre>{}</pre></figure>",
        escape(text)
    );
}

/// The lines around the difference.
fn excerpt(bytes: &[u8], finding: &Finding) -> String {
    let text = String::from_utf8_lossy(bytes);
    let (page, line) = match finding.rule {
        Rule::Text => (finding.difference.page.max(1) - 1, finding.difference.y),
        _ => (0, 0),
    };
    let to_index = |number: u32| usize::try_from(number).unwrap_or(usize::MAX);
    let first = to_index(line).saturating_sub(CONTEXT_LINES);
    text.split('\u{c}')
        .nth(to_index(page))
        .unwrap_or_default()
        .lines()
        .skip(first)
        .take(2 * CONTEXT_LINES + 1)
        .flat_map(|line| line.chars().take(LINE_LENGTH).chain(['\n']))
        .collect()
}

/// Makes text safe inside HTML elements and quoted attributes.
fn escape(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => safe.push_str("&amp;"),
            '<' => safe.push_str("&lt;"),
            '>' => safe.push_str("&gt;"),
            '"' => safe.push_str("&quot;"),
            _ => safe.push(ch),
        }
    }
    safe
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare::Difference;

    #[test]
    fn text_from_documents_cannot_become_markup() {
        let mut html = String::new();
        text_view(&mut html, "RuPDF", "<script>\"&");
        assert!(html.contains("<pre>&lt;script&gt;&quot;&amp;</pre>"));
    }

    #[test]
    fn an_excerpt_shows_the_lines_around_the_difference() {
        let finding = Finding {
            what: String::new(),
            rule: Rule::Text,
            difference: Difference {
                page: 2,
                y: 5,
                ..Difference::default()
            },
            ours: PathBuf::new(),
            reference: PathBuf::new(),
        };
        let text = excerpt(b"a\n\x0c0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n", &finding);
        assert_eq!(text, "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
    }
}
