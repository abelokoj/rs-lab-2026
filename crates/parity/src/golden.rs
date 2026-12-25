//! `MuPDF`'s recorded results in `parity/golden/`, so comparisons can run without `MuPDF`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::inflate::decompress_to_vec_zlib_with_limit;

use crate::cases::{Case, sha256};
use crate::tsv;

const COLUMNS: [&str; 5] = ["case", "command", "outcome", "bytes", "sha256"];
const COMPRESSION_LEVEL: u8 = 9;

/// The result of one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub(crate) succeeded: bool,
    pub(crate) output: Vec<u8>,
}

/// One row of the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    command: String,
    succeeded: bool,
    bytes: usize,
    sha256: String,
}

#[derive(Debug)]
pub(crate) struct Golden {
    folder: PathBuf,
    entries: BTreeMap<String, Entry>,
}

impl Golden {
    /// Reads the index in `folder`, which may not exist yet.
    pub(crate) fn open(folder: PathBuf) -> Result<Self, String> {
        let index = folder.join("index.tsv");
        let mut entries = BTreeMap::new();
        if index.exists() {
            for [case, command, outcome, bytes, sha256] in tsv::read(&index, COLUMNS)? {
                let succeeded = match outcome.as_str() {
                    "succeeded" => true,
                    "failed" => false,
                    _ => return Err(format!("golden index: {case}: bad outcome '{outcome}'")),
                };
                let bytes = bytes
                    .parse()
                    .map_err(|_| format!("golden index: {case}: bad size '{bytes}'"))?;
                let entry = Entry {
                    command,
                    succeeded,
                    bytes,
                    sha256,
                };
                entries.insert(case, entry);
            }
        }
        Ok(Self { folder, entries })
    }

    /// Returns the recorded result, or `None` if the command is new or has changed.
    ///
    /// # Errors
    ///
    /// Fails if the file is missing or does not match its digest.
    pub(crate) fn load(&self, case: &Case) -> Result<Option<Outcome>, String> {
        let Some(entry) = self.entries.get(&case.id) else {
            return Ok(None);
        };
        if entry.command != case.command {
            return Ok(None);
        }
        let path = self.file(&case.id);
        let packed =
            fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        // One spare byte lets the end marker be read after the last byte of output.
        let output = decompress_to_vec_zlib_with_limit(&packed, entry.bytes.saturating_add(1))
            .map_err(|_| format!("{} is damaged", path.display()))?;
        if sha256(&output) != entry.sha256 {
            return Err(format!("{} does not match its digest", path.display()));
        }
        Ok(Some(Outcome {
            succeeded: entry.succeeded,
            output,
        }))
    }

    /// Stores a result. [`Golden::save_index`] must follow, with the returned entry.
    pub(crate) fn store(&self, case: &Case, outcome: &Outcome) -> Result<Entry, String> {
        let path = self.file(&case.id);
        fs::create_dir_all(&self.folder)
            .and_then(|()| {
                let packed = compress_to_vec_zlib(&outcome.output, COMPRESSION_LEVEL);
                fs::write(&path, packed)
            })
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        Ok(Entry {
            command: case.command.clone(),
            succeeded: outcome.succeeded,
            bytes: outcome.output.len(),
            sha256: sha256(&outcome.output),
        })
    }

    /// Adds new entries to the index.
    pub(crate) fn save_index(
        &mut self,
        new: impl IntoIterator<Item = (String, Entry)>,
    ) -> Result<(), String> {
        let before = self.entries.len();
        let mut changed = false;
        for (case, entry) in new {
            self.entries.insert(case, entry);
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        println!(
            "recorded results: {before} before, {} now",
            self.entries.len()
        );
        let rows = self.entries.iter().map(|(case, entry)| {
            let outcome = if entry.succeeded {
                "succeeded"
            } else {
                "failed"
            };
            [
                case.clone(),
                entry.command.clone(),
                outcome.to_owned(),
                entry.bytes.to_string(),
                entry.sha256.clone(),
            ]
        });
        tsv::write(&self.folder.join("index.tsv"), COLUMNS, rows)
    }

    fn file(&self, case: &str) -> PathBuf {
        self.folder.join(format!("{case}.z"))
    }
}

/// Where the repository keeps the recorded results.
pub(crate) fn folder(root: &Path) -> PathBuf {
    root.join("parity/golden")
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Outcome>();
    assert_send_sync::<Entry>();
    assert_send_sync::<Golden>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare::Rule;

    #[test]
    fn results_survive_a_round_trip_and_damage_is_noticed() {
        let folder = std::env::temp_dir().join(format!("rupdf-golden-{}", std::process::id()));
        let mut case = Case {
            id: "one".to_owned(),
            phase: 1,
            rule: Rule::Text,
            command: "info a.pdf".to_owned(),
        };
        let outcome = Outcome {
            succeeded: false,
            output: b"text".repeat(50),
        };
        let mut golden = Golden::open(folder.clone()).unwrap();
        assert_eq!(golden.load(&case), Ok(None));
        let entry = golden.store(&case, &outcome).unwrap();
        golden.save_index([(case.id.clone(), entry)]).unwrap();

        let golden = Golden::open(folder.clone()).unwrap();
        assert_eq!(golden.load(&case), Ok(Some(outcome)));
        let other = compress_to_vec_zlib(b"other", 1);
        fs::write(folder.join("one.z"), other).unwrap();
        assert!(golden.load(&case).is_err());
        case.command = "info b.pdf".to_owned();
        assert_eq!(golden.load(&case), Ok(None));
        fs::remove_dir_all(folder).unwrap();
    }
}
