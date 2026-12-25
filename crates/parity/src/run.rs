//! Runs the cases with `RuPDF`, compares them with `MuPDF`'s results, and applies the verdicts.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::cases::{self, Case, Judgement};
use crate::compare::{
    DEFAULT_COMPARE_DPI, Difference, PairedDifference, RasterOptions, Rule, Verdict, compare,
    compare_paired, compare_raster_with,
};
use crate::golden::{self, Entry, Golden, Outcome};
use crate::plant;
use crate::program::{self, Ending, Finished, Launcher, Oracle, Program, Tool};

/// `RuPDF` may never take longer than this; the plan counts it as a hang.
const OUR_LIMIT: Duration = Duration::from_secs(30);
const REFERENCE_LIMIT: Duration = Duration::from_secs(300);
/// The phase about features that `MuPDF`'s normal build leaves out.
const OPTIONAL_FEATURES_PHASE: u8 = 12;

/// How strictly raster cases guard against low-DPI single-pixel glyph confusions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum VerificationMode {
    /// Standard thresholds (with PDF page comparison rendered at [`RunOptions::dpi`], default 150).
    #[default]
    Standard,
    /// Additionally verify paired extracted text on raster `draw` cases (and tighten `< 150` dpi
    /// golden-only checks) so 1-px-per-dot letter confusions such as `T` vs `I` or `E` vs `S`
    /// cannot pass.
    PairedTextAndRaster,
}

/// Configuration for `run` and `review`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunOptions {
    /// Resolution in DPI used when rendering PDF outputs for comparison (default 150).
    pub(crate) dpi: u32,
    /// Verification strictness for raster cases.
    pub(crate) verification: VerificationMode,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            dpi: DEFAULT_COMPARE_DPI,
            verification: VerificationMode::Standard,
        }
    }
}

impl RunOptions {
    /// Reads default options from `RUPDF_COMPARE_DPI` and `RUPDF_PAIRED_TEXT`.
    ///
    /// # Errors
    ///
    /// Fails if `RUPDF_COMPARE_DPI` is set to an invalid resolution.
    pub(crate) fn from_env() -> Result<Self, String> {
        let mut options = Self::default();
        if let Ok(value) = env::var("RUPDF_COMPARE_DPI") {
            options.dpi = parse_dpi(&value)?;
        }
        if let Ok(value) = env::var("RUPDF_PAIRED_TEXT") {
            let trimmed = value.trim().to_ascii_lowercase();
            if matches!(trimmed.as_str(), "1" | "true" | "yes" | "on") {
                options.verification = VerificationMode::PairedTextAndRaster;
            }
        }
        Ok(options)
    }
}

/// Parses and validates a rendering resolution in DPI (`1..=2400`).
pub(crate) fn parse_dpi(text: &str) -> Result<u32, String> {
    let dpi: u32 = text
        .parse()
        .map_err(|_| format!("'{text}' is not a valid dpi"))?;
    if !(1..=2400).contains(&dpi) {
        return Err(format!("dpi {dpi} must be between 1 and 2400"));
    }
    Ok(dpi)
}

/// A difference between `RuPDF` and `MuPDF`, and the two files that show it.
#[derive(Debug, Clone)]
pub(crate) struct Finding {
    pub(crate) what: String,
    /// How to show the files. A PDF case can differ in its pages, text, or objects.
    pub(crate) rule: Rule,
    pub(crate) difference: Difference,
    pub(crate) ours: PathBuf,
    pub(crate) reference: PathBuf,
}

/// What came of one case.
#[derive(Debug)]
pub(crate) enum Status {
    Same,
    /// It differs, and a person has judged this very result.
    Judged(Verdict),
    /// It differs, and nobody has judged it.
    Open {
        finding: Finding,
        ours_sha256: String,
    },
    /// It could not be compared, or `RuPDF` crashed or hung.
    Broken(String),
}

/// The programs and tables that every case needs.
#[derive(Debug)]
struct Session {
    root: PathBuf,
    ours: Tool,
    our_probe: Launcher,
    mupdf: Option<References>,
    golden: Golden,
    verdicts: BTreeMap<String, Judgement>,
    options: RunOptions,
}

#[derive(Debug)]
struct References {
    mutool: Tool,
    /// The build with OCR, barcodes, and more archives, or why it is not there.
    full: Result<Tool, String>,
    probe: Launcher,
}

impl References {
    fn find(root: &Path) -> Result<Self, String> {
        let oracle = Oracle::find(root)?;
        Ok(Self {
            mutool: oracle.mutool(root, "release")?,
            full: oracle.mutool(root, "release-tesseract-barcode-archive"),
            probe: oracle.launcher(oracle.path("probe")),
        })
    }
}

/// Runs all cases due by `phase` and returns them with their status, in table order.
pub(crate) fn evaluate(
    root: PathBuf,
    phase: u8,
    options: RunOptions,
) -> Result<Vec<(Case, Status)>, String> {
    let planted = plant::self_test()?;
    println!("the comparison finds all {planted} planted errors");
    let cases = cases::read_cases(&root, phase)?;
    cases::prepare(&root, cases.iter().flat_map(Case::files))?;
    let mut session = Session {
        ours: program::our_tool(&root)?,
        our_probe: program::our_probe()?,
        mupdf: References::find(&root)
            .inspect_err(|error| println!("using recorded results only: {error}"))
            .ok(),
        golden: Golden::open(golden::folder(&root))?,
        verdicts: cases::read_verdicts(&root)?,
        root,
        options,
    };
    let results = in_parallel(&cases, |case| session.evaluate(case));
    let mut recorded = Vec::new();
    let mut statuses = Vec::with_capacity(cases.len());
    for (case, (status, entry)) in cases.into_iter().zip(results) {
        recorded.extend(entry.map(|entry| (case.id.clone(), entry)));
        statuses.push((case, status));
    }
    session.golden.save_index(recorded)?;
    Ok(statuses)
}

/// Calls `work` for every item on all processor cores and returns the results in order.
pub(crate) fn in_parallel<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(items.len()));
    let workers = thread::available_parallelism().map_or(1, usize::from);
    thread::scope(|scope| {
        for _ in 0..workers.min(items.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else {
                        break;
                    };
                    let result = work(item);
                    results
                        .lock()
                        .expect("no worker panics while it holds the lock")
                        .push((index, result));
                }
            });
        }
    });
    let mut results = results
        .into_inner()
        .expect("no worker panics while it holds the lock");
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

impl Session {
    /// Compares one case. The second value is a new reference result, if one was recorded.
    fn evaluate(&self, case: &Case) -> (Status, Option<Entry>) {
        let (reference, entry) = match self.reference(case) {
            Ok(found) => found,
            Err(error) => return (Status::Broken(error), None),
        };
        let status = self.judge(case, &reference).unwrap_or_else(Status::Broken);
        (status, entry)
    }

    /// Returns `MuPDF`'s result, running it if nothing is recorded.
    fn reference(&self, case: &Case) -> Result<(Outcome, Option<Entry>), String> {
        if let Some(outcome) = self.golden.load(case)? {
            return Ok((outcome, None));
        }
        let mupdf = self
            .mupdf
            .as_ref()
            .ok_or("no recorded result, and MuPDF is not available")?;
        let (launcher, skip) = if is_probe(case) {
            (&mupdf.probe, 1)
        } else if case.phase == OPTIONAL_FEATURES_PHASE {
            (mupdf.full.as_ref().map_err(String::clone)?.launcher(), 0)
        } else {
            (mupdf.mutool.launcher(), 0)
        };
        let (finished, outcome) = self.execute(case, launcher, skip, "mupdf", REFERENCE_LIMIT)?;
        if finished.ending == Ending::TimedOut {
            return Err(format!("MuPDF needs over {REFERENCE_LIMIT:?}"));
        }
        if outcome.succeeded && outcome.output.is_empty() {
            // Two empty results would count as the same.
            return Err("MuPDF succeeds without a result; correct the command".to_owned());
        }
        if !outcome.succeeded {
            // A mistake in the case would otherwise look like two programs that agree.
            println!("{}: MuPDF fails: {}", case.id, finished.stderr.trim());
        }
        let entry = self.golden.store(case, &outcome)?;
        Ok((outcome, Some(entry)))
    }

    fn execute(
        &self,
        case: &Case,
        launcher: &Launcher,
        skip: usize,
        name: &str,
        limit: Duration,
    ) -> Result<(Finished, Outcome), String> {
        let folder = program::work_folder(&self.root, &case.id)?;
        let output = format!("{}/{name}.out", program::work_path(&case.id));
        // A result left from an earlier run must not pass for a new one.
        remove(&self.root.join(&output))?;
        let arguments = case.arguments(&output);
        let mut finished = launcher.run(
            &self.root,
            arguments.get(skip..).unwrap_or_default(),
            &folder.join(name),
            limit,
        )?;
        let outcome = Outcome {
            succeeded: finished.ending == Ending::Succeeded,
            output: if case.has_output_file() {
                // A command that fails may write nothing.
                fs::read(self.root.join(&output)).unwrap_or_default()
            } else {
                std::mem::take(&mut finished.stdout)
            },
        };
        Ok((finished, outcome))
    }

    fn judge(&self, case: &Case, reference: &Outcome) -> Result<Status, String> {
        let (launcher, skip) = if is_probe(case) {
            (&self.our_probe, 1)
        } else {
            (self.ours.launcher(), 0)
        };
        let (finished, ours) = self.execute(case, launcher, skip, "rupdf", OUR_LIMIT)?;
        let messages = finished.stderr.trim();
        match finished.ending {
            Ending::Crashed => return Err(format!("RuPDF crashed: {messages}")),
            Ending::TimedOut => return Err(format!("RuPDF needs over {OUR_LIMIT:?}")),
            Ending::Succeeded | Ending::Failed => {}
        }
        let Some(finding) = self.differ(case, &ours, reference, messages)? else {
            return Ok(Status::Same);
        };
        // The outcome counts too, or a verdict on a failure would also cover a success.
        let mut judged = ours.output;
        judged.push(u8::from(ours.succeeded));
        let ours_sha256 = cases::sha256(&judged);
        Ok(match self.verdicts.get(&case.id) {
            Some(judgement) if judgement.ours_sha256 == ours_sha256 => {
                Status::Judged(judgement.verdict)
            }
            _ => Status::Open {
                finding,
                ours_sha256,
            },
        })
    }

    fn differ(
        &self,
        case: &Case,
        ours: &Outcome,
        reference: &Outcome,
        messages: &str,
    ) -> Result<Option<Finding>, String> {
        let folder = program::work_folder(&self.root, &case.id)?;
        let extension = if case.rule == Rule::Pdf { "pdf" } else { "out" };
        let our_file = format!("ours.{extension}");
        let reference_file = format!("reference.{extension}");
        save(&folder.join(&our_file), &ours.output)?;
        save(&folder.join(&reference_file), &reference.output)?;
        let finding = |what: String, difference| Finding {
            what,
            rule: case.rule,
            difference,
            ours: folder.join(&our_file),
            reference: folder.join(&reference_file),
        };

        let outcome = |outcome: &Outcome| [u8::from(outcome.succeeded)];
        if let Err(difference) = compare(Rule::Outcome, &outcome(ours), &outcome(reference)) {
            let what = if ours.succeeded {
                "RuPDF succeeds where MuPDF fails".to_owned()
            } else {
                format!("RuPDF fails where MuPDF succeeds: {messages}")
            };
            return Ok(Some(finding(what, difference)));
        }
        if case.rule == Rule::Outcome {
            return Ok(None);
        }
        if case.rule == Rule::Pdf {
            if reference.output.is_empty() && ours.output.is_empty() {
                return Ok(None);
            }
            return self.differ_as_pdf(case, &folder);
        }
        if case.rule == Rule::Raster {
            let raster_options = match (
                self.options.verification,
                self.mupdf.is_some(),
                case.page_input(),
            ) {
                (VerificationMode::PairedTextAndRaster, false, Some(input))
                    if input.dpi < DEFAULT_COMPARE_DPI =>
                {
                    RasterOptions::strict_for_dpi(input.dpi)
                }
                _ => RasterOptions::default(),
            };
            if self.options.verification == VerificationMode::PairedTextAndRaster
                && let Some(pair) = self.collect_paired_text(case, &folder)?
            {
                return Ok(match pair {
                    PairedTextOutcome::OurFailed(finding) => Some(finding),
                    PairedTextOutcome::Texts {
                        ours_bytes,
                        ref_bytes,
                        ours_path,
                        ref_path,
                    } => match compare_paired(
                        &ours.output,
                        &reference.output,
                        &ours_bytes,
                        &ref_bytes,
                        raster_options,
                    ) {
                        Ok(()) => None,
                        Err(PairedDifference::Raster(difference)) => {
                            Some(finding(describe(Rule::Raster, &difference), difference))
                        }
                        Err(PairedDifference::Text(difference)) => Some(Finding {
                            what: format!("paired text: {}", describe(Rule::Text, &difference)),
                            rule: Rule::Text,
                            difference,
                            ours: ours_path,
                            reference: ref_path,
                        }),
                    },
                });
            }
            return Ok(
                compare_raster_with(&ours.output, &reference.output, raster_options)
                    .err()
                    .map(|difference| finding(describe(Rule::Raster, &difference), difference)),
            );
        }
        // Damaged files can fail in both programs and still give part of a result.
        Ok(compare(case.rule, &ours.output, &reference.output)
            .err()
            .map(|difference| finding(describe(case.rule, &difference), difference)))
    }

    /// Runs paired plain-text extraction alongside a raster `draw` case when `MuPDF` is available,
    /// guarding against low-DPI 1-px-per-dot glyph confusions.
    fn collect_paired_text(
        &self,
        case: &Case,
        folder: &Path,
    ) -> Result<Option<PairedTextOutcome>, String> {
        let Some(mupdf) = &self.mupdf else {
            return Ok(None);
        };
        let work = program::work_path(&case.id);
        let our_rel = format!("{work}/ours.pair.txt");
        let ref_rel = format!("{work}/reference.pair.txt");
        let Some(our_args) = case.text_pair_arguments(&our_rel) else {
            return Ok(None);
        };
        let Some(ref_args) = case.text_pair_arguments(&ref_rel) else {
            return Ok(None);
        };
        let our_path = folder.join("ours.pair.txt");
        let ref_path = folder.join("reference.pair.txt");
        remove(&our_path)?;
        remove(&ref_path)?;
        let ref_tool = if case.phase == OPTIONAL_FEATURES_PHASE {
            mupdf.full.as_ref().map_err(String::clone)?.launcher()
        } else {
            mupdf.mutool.launcher()
        };
        let ref_done = ref_tool.run(
            &self.root,
            &ref_args,
            &folder.join("reference.pair"),
            REFERENCE_LIMIT,
        )?;
        if ref_done.ending != Ending::Succeeded {
            return Ok(None);
        }
        let our_done = self.ours.launcher().run(
            &self.root,
            &our_args,
            &folder.join("ours.pair"),
            OUR_LIMIT,
        )?;
        match our_done.ending {
            Ending::Crashed => {
                return Err(format!(
                    "RuPDF crashed during paired text check: {}",
                    our_done.stderr.trim()
                ));
            }
            Ending::TimedOut => {
                return Err(format!(
                    "RuPDF needs over {OUR_LIMIT:?} during paired text check"
                ));
            }
            Ending::Failed => {
                return Ok(Some(PairedTextOutcome::OurFailed(Finding {
                    what: format!(
                        "paired text check failed where MuPDF succeeded: {}",
                        our_done.stderr.trim()
                    ),
                    rule: Rule::Text,
                    difference: Difference::default(),
                    ours: our_path,
                    reference: ref_path,
                })));
            }
            Ending::Succeeded => {}
        }
        Ok(Some(PairedTextOutcome::Texts {
            ours_bytes: load(&our_path)?,
            ref_bytes: load(&ref_path)?,
            ours_path: our_path,
            ref_path,
        }))
    }

    /// Reads both PDF files with the same program and compares what it sees.
    fn differ_as_pdf(&self, case: &Case, folder: &Path) -> Result<Option<Finding>, String> {
        let reader = self
            .mupdf
            .as_ref()
            .map_or(&self.ours, |found| &found.mutool);
        let work = program::work_path(&case.id);
        let dpi = self.options.dpi.to_string();
        let read = |side: &str, piece: &str, before: &[&str], after: &[&str]| {
            let output = format!("{side}.{piece}");
            remove(&folder.join(&output))?;
            let (output_path, input) = (format!("{work}/{output}"), format!("{work}/{side}.pdf"));
            let arguments: Vec<String> = before
                .iter()
                .chain(&[output_path.as_str(), input.as_str()])
                .chain(after)
                .map(|word| (*word).to_owned())
                .collect();
            let stem = folder.join(format!("{output}.log"));
            reader
                .launcher()
                .run(&self.root, &arguments, &stem, REFERENCE_LIMIT)
                .map(|finished| (finished, folder.join(output)))
        };
        let page_args = ["draw", "-q", "-r", &dpi, "-F", "pam", "-o"];
        let pieces: [(&str, Rule, &[&str], &[&str]); 3] = [
            ("pages", Rule::Raster, &page_args, &[]),
            ("text", Rule::Text, &["draw", "-q", "-F", "txt", "-o"], &[]),
            ("objects", Rule::Pdf, &["show", "-o"], &["grep"]),
        ];
        for (piece, rule, before, after) in pieces {
            let (theirs, reference) = read("reference", piece, before, after)?;
            if theirs.ending != Ending::Succeeded {
                return Err(format!(
                    "{} cannot read MuPDF's file: {}",
                    reader.name(),
                    theirs.stderr.trim()
                ));
            }
            let (own, ours) = read("ours", piece, before, after)?;
            let finding = |what, difference| {
                Ok(Some(Finding {
                    what,
                    rule,
                    difference,
                    ours: ours.clone(),
                    reference: reference.clone(),
                }))
            };
            let complaint = own.stderr.trim();
            let is_clean = complaint.is_empty() || !theirs.stderr.trim().is_empty();
            if own.ending != Ending::Succeeded || !is_clean {
                let what = format!("{} complains about our file: {complaint}", reader.name());
                return finding(what, Difference::default());
            }
            let result = compare(rule, &load(&ours)?, &load(&reference)?);
            if let Err(difference) = result {
                return finding(describe(rule, &difference), difference);
            }
        }
        Ok(None)
    }
}

/// Outcome of paired text extraction for a raster `draw` case.
enum PairedTextOutcome {
    OurFailed(Finding),
    Texts {
        ours_bytes: Vec<u8>,
        ref_bytes: Vec<u8>,
        ours_path: PathBuf,
        ref_path: PathBuf,
    },
}

/// Probe cases ask the libraries, not the command-line programs.
fn is_probe(case: &Case) -> bool {
    case.command.split_whitespace().next() == Some("probe")
}

fn describe(rule: Rule, difference: &Difference) -> String {
    let Difference {
        page,
        x,
        y,
        pixels,
        max,
    } = difference;
    match rule {
        Rule::Raster => {
            format!("page {page}: {pixels} pixels differ by up to {max} from ({x}, {y}) on")
        }
        Rule::Text => format!(
            "page {page}, line {}, column {}: {pixels} characters differ",
            y + 1,
            x + 1
        ),
        Rule::Pdf => format!("{pixels} objects have no counterpart, among them object {x}"),
        Rule::Outcome => "one succeeds and the other fails".to_owned(),
    }
}

fn load(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn save(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::write(path, bytes).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn remove(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("cannot remove {}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Compares every case due by `phase` and prints what still needs work.
///
/// # Errors
///
/// Fails if a case is worse, broken, or differs without a verdict.
pub(crate) fn run(root: PathBuf, phase: u8, options: RunOptions) -> Result<(), String> {
    let results = evaluate(root, phase, options)?;
    let (mut same, mut better, mut equal, mut worse, mut open, mut broken) = (0, 0, 0, 0, 0, 0);
    for (Case { id, .. }, status) in &results {
        match status {
            Status::Same | Status::Judged(Verdict::Same) => same += 1,
            Status::Judged(Verdict::Better) => better += 1,
            Status::Judged(Verdict::Equal) => equal += 1,
            Status::Judged(Verdict::Worse) => {
                worse += 1;
                println!("{id}: worse");
            }
            Status::Open { finding, .. } => {
                open += 1;
                println!("{id}: no verdict: {}", finding.what);
            }
            Status::Broken(error) => {
                broken += 1;
                println!("{id}: {error}");
            }
        }
    }
    println!(
        "{} cases: {same} same, {better} better, {equal} equal, {worse} worse, \
         {open} without a verdict, {broken} broken",
        results.len()
    );
    if worse + open + broken == 0 {
        Ok(())
    } else {
        Err("the gate is closed; `rupdf-parity review` shows the open differences".to_owned())
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<VerificationMode>();
    assert_send_sync::<RunOptions>();
    assert_send_sync::<Finding>();
    assert_send_sync::<Status>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_run_options_use_150_dpi() {
        let options = RunOptions::default();
        assert_eq!(options.dpi, 150);
        assert_eq!(options.verification, VerificationMode::Standard);
        assert_eq!(parse_dpi("150"), Ok(150));
        assert!(parse_dpi("0").is_err());
        assert!(parse_dpi("5000").is_err());
        assert!(parse_dpi("abc").is_err());
    }

    #[test]
    fn parallel_results_keep_their_order() {
        let items: Vec<u32> = (0..1000).collect();
        let doubled = in_parallel(&items, |item| item * 2);
        assert!(doubled.iter().zip(&items).all(|(a, b)| *a == b * 2));
        assert_eq!(doubled.len(), items.len());
        assert!(in_parallel(&[], |item: &u32| *item).is_empty());
    }
}
