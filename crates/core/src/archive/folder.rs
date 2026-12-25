use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};

use super::{Archive, ArchiveError, conclude, normalize_name, read_limited};

/// Most files that [`FolderArchive`] lists.
const MAX_FILES: usize = 1_000_000;

/// Deepest folder that [`FolderArchive`] lists.
const MAX_FOLDER_DEPTH: usize = 128;

/// A folder on disk, read as an archive.
///
/// Links are followed only while they stay inside the folder, and are not listed.
#[derive(Debug, Clone)]
pub struct FolderArchive {
    /// The folder's real path, without links.
    root: PathBuf,
}

impl FolderArchive {
    /// Opens a folder.
    ///
    /// # Errors
    ///
    /// Fails if `path` is not a folder that can be read.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ArchiveError> {
        let path = path.as_ref();
        let to_error = |source| ArchiveError::Io {
            name: path.display().to_string(),
            source,
        };
        let root = path.canonicalize().map_err(to_error)?;
        fs::read_dir(&root).map_err(to_error)?;
        Ok(Self { root })
    }

    /// Finds the real path of a file, matching each folder and file name exactly if possible and
    /// otherwise without regard to case.
    fn resolve(&self, name: &str) -> Option<PathBuf> {
        let mut path = self.root.clone();
        for part in normalize_name(name).split('/') {
            if !is_plain_part(part) {
                return None;
            }
            let exact = path.join(part);
            path = if exact.symlink_metadata().is_ok() {
                exact
            } else {
                let wanted = part.to_lowercase();
                fs::read_dir(&path)
                    .ok()?
                    .filter_map(Result::ok)
                    .find(|entry| entry.file_name().to_string_lossy().to_lowercase() == wanted)?
                    .path()
            };
        }
        let real = path.canonicalize().ok()?;
        (real.starts_with(&self.root) && real.is_file()).then_some(real)
    }
}

/// Returns `true` if `part` names something directly inside a folder.
///
/// On Windows a colon would select another drive or a hidden stream of a file.
fn is_plain_part(part: &str) -> bool {
    let mut components = Path::new(part).components();
    matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !(cfg!(windows) && part.contains(':'))
}

impl Archive for FolderArchive {
    /// Lists the files in alphabetical order. Folders that cannot be read are left out.
    fn names(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut folders = vec![(self.root.clone(), String::new(), 0)];
        while let Some((folder, prefix, depth)) = folders.pop() {
            let Ok(entries) = fs::read_dir(folder) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
                if kind.is_dir() && depth < MAX_FOLDER_DEPTH {
                    folders.push((entry.path(), format!("{name}/"), depth + 1));
                } else if kind.is_file() && names.len() < MAX_FILES {
                    names.push(name);
                }
            }
        }
        names.sort_unstable();
        names
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let path = self
            .resolve(name)
            .ok_or_else(|| ArchiveError::not_found(name))?;
        let file = File::open(path).map_err(|source| ArchiveError::Io {
            name: name.to_owned(),
            source,
        })?;
        conclude(name, read_limited(file, limit), limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.resolve(name).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_folder_but_nothing_outside() {
        let base = std::env::temp_dir().join(format!("rupdf-folder-{}", std::process::id()));
        let root = base.join("root");
        fs::create_dir_all(root.join("Sub")).expect("temporary folder can be made");
        fs::write(root.join("Sub").join("тест.txt"), b"data").expect("file can be written");
        fs::write(base.join("secret"), b"secret").expect("file can be written");

        let archive = FolderArchive::open(&root).expect("folder can be opened");
        assert_eq!(archive.names(), ["Sub/тест.txt"]);
        assert_eq!(archive.read("sub/ТЕСТ.txt", 9).expect("found"), b"data");
        assert!(matches!(
            archive.read("Sub/тест.txt", 3),
            Err(ArchiveError::TooLarge { .. })
        ));
        for name in [
            "../secret",
            "..\\secret",
            "Sub",
            "",
            "Sub/тест.txt/x",
            "C:secret",
        ] {
            assert!(!archive.contains(name), "reached {name:?}");
        }
        fs::remove_dir_all(&base).expect("temporary folder can be removed");
        assert!(FolderArchive::open(&base).is_err());
    }
}
