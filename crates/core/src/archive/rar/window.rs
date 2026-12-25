use super::Failure;

/// Decoded data: the file being unpacked, and the end of the files before it in a solid archive.
#[derive(Debug, Default)]
pub(super) struct Window {
    data: Vec<u8>,
    /// How much was removed from the front of `data`.
    dropped: u64,
    /// Where the current file starts, counting what was removed.
    file_start: u64,
    /// How much of the past the current file may refer to.
    dictionary: usize,
    purpose: Purpose,
}

/// What the current file is unpacked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Purpose {
    /// Its content is wanted.
    #[default]
    Content,
    /// Only later files need it, so old data can be removed on the way.
    History,
}

impl Window {
    /// Starts the next file of a solid group.
    pub(super) fn begin_file(&mut self, dictionary: usize, purpose: Purpose) {
        self.dictionary = dictionary;
        self.purpose = purpose;
        self.trim(dictionary);
        self.file_start = self.end();
    }

    fn end(&self) -> u64 {
        self.dropped + self.data.len() as u64
    }

    fn trim(&mut self, keep: usize) {
        let excess = self.data.len().saturating_sub(keep);
        self.data.drain(..excess);
        self.dropped += excess as u64;
    }

    /// Returns how many bytes of the current file are done.
    pub(super) fn written(&self) -> u64 {
        self.end() - self.file_start
    }

    /// Returns the current file. It is complete only if its purpose is [`Purpose::Content`].
    pub(super) fn file(&self) -> &[u8] {
        let start = self.file_start.saturating_sub(self.dropped);
        usize::try_from(start)
            .ok()
            .and_then(|start| self.data.get(start..))
            .unwrap_or_default()
    }

    /// Removes data that nothing can refer to any more, unless it is wanted.
    fn forget_old_data(&mut self) {
        // Waiting until half of the data is old keeps the moving of the rest cheap.
        if self.purpose == Purpose::History && self.data.len() / 2 > self.dictionary {
            self.trim(self.dictionary);
        }
    }

    pub(super) fn push(&mut self, byte: u8) {
        self.forget_old_data();
        self.data.push(byte);
    }

    /// Repeats `length` bytes from `distance` bytes back. The two parts may overlap.
    pub(super) fn copy(&mut self, length: u64, distance: u64) -> Result<(), Failure> {
        self.forget_old_data();
        let from = usize::try_from(distance)
            .ok()
            .filter(|&distance| distance > 0)
            .and_then(|distance| self.data.len().checked_sub(distance))
            .ok_or(Failure::Damaged("compressed data refers to missing data"))?;
        let mut left = usize::try_from(length).unwrap_or(usize::MAX);
        while left > 0 {
            // What was just written also repeats, so each step can copy twice as much.
            let count = left.min(self.data.len() - from);
            self.data.extend_from_within(from..from + count);
            left -= count;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_overlap() {
        let mut window = Window::default();
        window.begin_file(1 << 16, Purpose::Content);
        window.push(b'a');
        window.push(b'b');
        assert!(window.copy(5, 2).is_ok());
        assert_eq!(window.file(), b"abababa");
        assert!(window.copy(1, 8).is_err());
        assert!(window.copy(1, 0).is_err());
    }

    #[test]
    fn history_stays_small() {
        let mut window = Window::default();
        window.begin_file(100, Purpose::History);
        window.push(b'x');
        for _ in 0..1000 {
            assert!(window.copy(50, 1).is_ok());
        }
        for _ in 0..1000 {
            window.push(b'x');
        }
        assert_eq!(window.written(), 51_001);
        assert!(window.data.len() <= 300);
        window.begin_file(100, Purpose::Content);
        assert_eq!(window.written(), 0);
        assert!(window.copy(3, 100).is_ok());
        assert_eq!(window.file(), b"xxx");
        assert!(window.copy(1, 104).is_err());
    }
}
