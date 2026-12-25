//! Formats that printers read. All of them hold pages as pixels.

mod pcl;
mod pclm;
mod postscript;
mod pwg;

use rupdf_codec::image::ImageData;
use rupdf_core::options::Options;

use crate::pages::{Context, PageWriter};
use crate::raster::{Abilities, Colors};
use crate::{OutputError, OutputFormat, Sink};

pub(crate) fn writer(
    format: OutputFormat,
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    match format {
        OutputFormat::Pcl => pcl::writer(options, &context, sink),
        OutputFormat::Pclm => pclm::writer(options, &context, sink),
        OutputFormat::PostScript => postscript::writer(options, &context, sink),
        OutputFormat::Urf => pwg::urf_writer(options, &context, sink),
        _ => pwg::pwg_writer(options, &context, sink),
    }
}

/// What a printer format with 8-bit samples can hold.
const fn abilities(colors: &'static [Colors], resolution: f32) -> Abilities {
    Abilities {
        colors,
        alpha: false,
        deep: false,
        spots: false,
        resolution,
    }
}

/// The size of the drawn page in points.
fn size_in_points(header: &ImageData) -> (f32, f32) {
    let (across, down) = header.dpi.unwrap_or((72.0, 72.0));
    (
        header.width as f32 * 72.0 / across,
        header.height as f32 * 72.0 / down,
    )
}

/// Turns rows with 1 for white into rows with 1 for black, and clears the unused bits.
fn to_black_is_one(rows: &[u8], header: &ImageData, out: &mut Vec<u8>) {
    out.clear();
    out.extend(rows.iter().map(|byte| !byte));
    let unused = (8 - header.width % 8) % 8;
    for row in out.chunks_exact_mut(header.stride) {
        if let Some(last) = row.last_mut() {
            *last &= 0xff << unused;
        }
    }
}

/// A paper size that printers know.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Paper {
    /// Name in the PWG media naming standard.
    name: &'static str,
    /// Portrait size in points.
    size: (f32, f32),
    /// Number in the PCL page size command.
    pcl: u8,
}

const PAPERS: [Paper; 12] = [
    paper("na_letter_8.5x11in", 612.0, 792.0, 2),
    paper("iso_a4_210x297mm", 595.28, 841.89, 26),
    paper("na_legal_8.5x14in", 612.0, 1008.0, 3),
    paper("na_executive_7.25x10.5in", 522.0, 756.0, 1),
    paper("na_ledger_11x17in", 792.0, 1224.0, 6),
    paper("iso_a3_297x420mm", 841.89, 1190.55, 27),
    paper("iso_a5_148x210mm", 419.53, 595.28, 25),
    paper("jis_b5_182x257mm", 515.91, 728.5, 45),
    paper("na_monarch_3.875x7.5in", 279.0, 540.0, 80),
    paper("na_number-10_4.125x9.5in", 297.0, 684.0, 81),
    paper("iso_dl_110x220mm", 311.81, 623.62, 90),
    paper("iso_c5_162x229mm", 459.21, 649.13, 91),
];

const fn paper(name: &'static str, width: f32, height: f32, pcl: u8) -> Paper {
    Paper {
        name,
        size: (width, height),
        pcl,
    }
}

impl Paper {
    /// Finds the paper of this portrait size, give or take a few points.
    fn exact(width: f32, height: f32) -> Option<Self> {
        let is_near = |a: f32, b: f32| (a - b).abs() <= 4.0;
        PAPERS
            .into_iter()
            .find(|paper| is_near(paper.size.0, width) && is_near(paper.size.1, height))
    }

    /// Finds the smallest paper that a portrait page fits on, or the largest there is.
    fn for_page(width: f32, height: f32) -> Self {
        let area = |paper: &Self| paper.size.0 * paper.size.1;
        let by_area = |a: &Self, b: &Self| area(a).total_cmp(&area(b));
        let fitting = PAPERS
            .into_iter()
            .filter(|paper| paper.size.0 >= width && paper.size.1 >= height)
            .min_by(by_area);
        Self::exact(width, height)
            .or(fitting)
            .or_else(|| PAPERS.into_iter().max_by(by_area))
            .unwrap_or(PAPERS[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn papers_are_found_by_size() {
        assert_eq!(Paper::for_page(612.0, 792.0).pcl, 2);
        assert_eq!(Paper::for_page(595.0, 842.0).pcl, 26);
        assert_eq!(Paper::for_page(500.0, 700.0).pcl, 45);
        assert_eq!(Paper::for_page(5000.0, 7000.0).pcl, 27);
    }
}
