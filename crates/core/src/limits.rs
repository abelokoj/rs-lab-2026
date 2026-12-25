//! Bounds on what hostile input may consume.

const MIB: usize = 1024 * 1024;

/// Resource limits for one document.
///
/// More limits may be added later, so other crates start from the defaults and change fields.
///
/// # Examples
///
/// ```
/// use rupdf_core::Limits;
///
/// let mut limits = Limits::default();
/// limits.max_cache = 64 * 1024 * 1024;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Limits {
    /// Bytes that one decoded stream may produce.
    pub max_decoded_stream: usize,
    /// Bytes in one decoded image or page bitmap.
    pub max_bitmap: usize,
    /// Bytes kept in the resource cache.
    pub max_cache: usize,
    /// Levels of nested objects, forms, or groups.
    pub max_depth: usize,
    /// Bytes in the sample table of one function.
    pub max_function_samples: usize,
    /// Steps one script may run.
    pub max_script_steps: u64,
    /// Bytes scripts may use.
    pub max_script_memory: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_decoded_stream: 512 * MIB,
            max_bitmap: 512 * MIB,
            max_cache: 256 * MIB,
            max_depth: 256,
            max_function_samples: 100 * MIB,
            max_script_steps: 10_000_000,
            max_script_memory: 100 * MIB,
        }
    }
}
