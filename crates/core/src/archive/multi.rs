use std::collections::HashSet;

use super::{Archive, ArchiveError, normalize_name};

/// Several archives that look like one. The first archive that has a file supplies it.
#[derive(Debug, Default)]
pub struct MultiArchive {
    mounts: Vec<Mount>,
}

#[derive(Debug)]
struct Mount {
    /// Folder that the archive's files appear in; empty for the top.
    prefix: String,
    archive: Box<dyn Archive>,
}

impl MultiArchive {
    /// Creates an archive that contains nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an archive after those already there.
    ///
    /// Its files appear inside the folder `prefix`, or at the top if `prefix` is empty.
    pub fn mount(&mut self, prefix: &str, archive: Box<dyn Archive>) {
        self.mounts.push(Mount {
            prefix: normalize_name(prefix),
            archive,
        });
    }
}

impl Mount {
    /// Returns the name inside this archive, or `None` if `name` is outside its folder.
    fn inner_name<'name>(&self, name: &'name str) -> Option<&'name str> {
        if self.prefix.is_empty() {
            return Some(name);
        }
        let depth = self.prefix.split('/').count();
        let (split, _) = name.match_indices('/').nth(depth - 1)?;
        let folder = &name[..split];
        let is_same = folder == self.prefix || folder.to_lowercase() == self.prefix.to_lowercase();
        is_same.then_some(&name[split + 1..])
    }
}

impl Archive for MultiArchive {
    fn names(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut names = Vec::new();
        for mount in &self.mounts {
            for name in mount.archive.names() {
                let name = if mount.prefix.is_empty() {
                    name
                } else {
                    format!("{}/{name}", mount.prefix)
                };
                if seen.insert(name.clone()) {
                    names.push(name);
                }
            }
        }
        names
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let path = normalize_name(name);
        for mount in &self.mounts {
            let Some(inner) = mount.inner_name(&path) else {
                continue;
            };
            match mount.archive.read(inner, limit) {
                Err(ArchiveError::NotFound { .. }) => {}
                result => return result,
            }
        }
        Err(ArchiveError::not_found(name))
    }

    fn contains(&self, name: &str) -> bool {
        let path = normalize_name(name);
        self.mounts.iter().any(|mount| {
            mount
                .inner_name(&path)
                .is_some_and(|inner| mount.archive.contains(inner))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::MemoryArchive;
    use super::*;

    fn with(name: &str, data: &[u8]) -> Box<dyn Archive> {
        let mut archive = MemoryArchive::new();
        archive.insert(name, data);
        Box::new(archive)
    }

    #[test]
    fn searches_in_order_and_under_prefixes() {
        let mut archive = MultiArchive::new();
        archive.mount("", with("a", b"first"));
        archive.mount("", with("a", b"second"));
        archive.mount("Fonts/Extra/", with("x.ttf", b"font"));
        assert_eq!(archive.read("a", 9).expect("found"), b"first");
        assert_eq!(
            archive.read("fonts/extra/X.ttf", 9).expect("found"),
            b"font"
        );
        assert_eq!(archive.names(), ["a", "Fonts/Extra/x.ttf"]);
        assert!(archive.contains("./Fonts/../Fonts/Extra/x.ttf"));
        for missing in [
            "x.ttf",
            "Fonts/x.ttf",
            "Fonts/ExtraX/x.ttf",
            "Fonts/Extra",
            "",
        ] {
            assert!(!archive.contains(missing), "found {missing:?}");
        }
    }
}
