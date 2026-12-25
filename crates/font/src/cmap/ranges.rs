//! Compact, sorted storage for mappings from code ranges.

use std::collections::BTreeMap;

/// What a range maps its first code to, and how later codes follow from it.
pub(super) trait Target: Clone + PartialEq {
    /// Returns the target `steps` codes further on, or `None` if there is none.
    fn advanced(&self, steps: u32) -> Option<Self>;
}

/// The codes `low..=high`, each `len` bytes long.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Range<T> {
    pub(super) low: u32,
    pub(super) high: u32,
    pub(super) len: u8,
    pub(super) target: T,
}

/// Ranges sorted by code length and code, which never overlap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Ranges<T>(Box<[Range<T>]>);

impl<T> Default for Ranges<T> {
    fn default() -> Self {
        Self(Box::default())
    }
}

impl<T: Target> Ranges<T> {
    pub(super) fn single(range: Range<T>) -> Self {
        Self(Box::new([range]))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Range<T>> {
        self.0.iter()
    }

    pub(super) fn lookup(&self, len: u8, code: u32) -> Option<T> {
        let after = self
            .0
            .partition_point(|range| (range.len, range.low) <= (len, code));
        let range = self.0.get(after.checked_sub(1)?)?;
        if range.len != len || code > range.high {
            return None;
        }
        range.target.advanced(code - range.low)
    }
}

/// Collects ranges in any order. Where they overlap, the one added last wins.
#[derive(Debug)]
pub(super) struct RangesBuilder<T> {
    /// From code length and first code to last code and target.
    map: BTreeMap<(u8, u32), (u32, T)>,
}

impl<T: Target> RangesBuilder<T> {
    pub(super) const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
        }
    }

    pub(super) fn insert(&mut self, range: Range<T>) {
        let Range {
            low,
            high,
            len,
            target,
        } = range;
        if low > high {
            return;
        }
        // An older range that starts earlier keeps its front, and its back beyond `high`.
        let before = self.map.range_mut(..(len, low)).next_back();
        if let Some((&(old_len, old_low), old)) = before
            && old_len == len
            && old.0 >= low
        {
            let old_high = old.0;
            old.0 = low - 1;
            let old_target = old.1.clone();
            self.insert_back(len, old_low, old_high, high, &old_target);
        }
        // Older ranges that start inside keep only their back.
        while let Some((&key, _)) = self.map.range((len, low)..=(len, high)).next() {
            if let Some((old_high, old_target)) = self.map.remove(&key) {
                self.insert_back(len, key.1, old_high, high, &old_target);
            }
        }
        self.map.insert((len, low), (high, target));
    }

    /// Keeps the part of an older range that lies after `high`.
    fn insert_back(&mut self, len: u8, old_low: u32, old_high: u32, high: u32, target: &T) {
        if old_high > high
            && let Some(target) = target.advanced(high + 1 - old_low)
        {
            self.map.insert((len, high + 1), (old_high, target));
        }
    }

    /// Joins ranges that continue each other and stores the rest compactly.
    pub(super) fn finish(self) -> Ranges<T> {
        let mut ranges: Vec<Range<T>> = Vec::with_capacity(self.map.len());
        for ((len, low), (high, target)) in self.map {
            if let Some(last) = ranges.last_mut() {
                let continues = last.len == len
                    && last.high.checked_add(1) == Some(low)
                    && last.target.advanced(low - last.low).as_ref() == Some(&target);
                if continues {
                    last.high = high;
                    continue;
                }
            }
            ranges.push(Range {
                low,
                high,
                len,
                target,
            });
        }
        Ranges(ranges.into_boxed_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Target for u32 {
        fn advanced(&self, steps: u32) -> Option<Self> {
            self.checked_add(steps)
        }
    }

    fn build(ranges: &[(u32, u32, u32)]) -> Ranges<u32> {
        let mut builder = RangesBuilder::new();
        for &(low, high, target) in ranges {
            builder.insert(Range {
                low,
                high,
                len: 2,
                target,
            });
        }
        builder.finish()
    }

    #[test]
    fn the_last_range_wins_where_ranges_overlap() {
        // Compare with the obvious array for every small pair of overlapping ranges.
        for low in 0..8 {
            for high in low..8 {
                let ranges = build(&[(1, 3, 100), (5, 6, 200), (low, high, 300)]);
                for code in 0..10 {
                    let expected = if (low..=high).contains(&code) {
                        Some(300 + code - low)
                    } else if (1..=3).contains(&code) {
                        Some(99 + code)
                    } else if (5..=6).contains(&code) {
                        Some(195 + code)
                    } else {
                        None
                    };
                    assert_eq!(ranges.lookup(2, code), expected, "{low}..={high}: {code}");
                }
            }
        }
    }

    #[test]
    fn neighbors_are_joined_and_huge_ranges_stay_small() {
        let joined = build(&[(0, 0, 5), (1, 1, 6), (2, 2, 7)]);
        assert_eq!(joined.iter().count(), 1);
        let huge = build(&[(0, u32::MAX, 0), (7, 7, 1)]);
        assert_eq!(huge.iter().count(), 3);
        assert_eq!(huge.lookup(2, u32::MAX), Some(u32::MAX));
        assert_eq!(huge.lookup(1, 0), None);
    }
}
