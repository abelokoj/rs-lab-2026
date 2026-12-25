use std::sync::Arc;

use super::{Archive, ArchiveError, NameIndex, conclude, copy_limited};

/// Files held in memory, for content that a program makes itself.
#[derive(Debug, Default)]
pub struct MemoryArchive {
    index: NameIndex<Arc<[u8]>>,
}

impl MemoryArchive {
    /// Creates an archive without files.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a file, replacing any file with the same name.
    pub fn insert(&mut self, name: &str, data: impl Into<Arc<[u8]>>) {
        self.index.insert(name, data.into());
    }
}

impl Archive for MemoryArchive {
    fn names(&self) -> Vec<String> {
        self.index.names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let (name, data) = self.index.require(name)?;
        conclude(name, (copy_limited(data, limit), None), limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.index.get(name).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_with_a_limit() {
        let mut archive = MemoryArchive::new();
        archive.insert("a/b.txt", *b"hello");
        assert_eq!(archive.read("A\\B.TXT", 5).expect("file fits"), b"hello");
        assert!(matches!(
            archive.read("a/b.txt", 4),
            Err(ArchiveError::TooLarge { limit: 4, .. })
        ));
        assert!(!archive.contains("b.txt"));
    }
}
