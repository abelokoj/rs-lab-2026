//! Bundled URW Base 35 standard PDF fonts, decompressed lazily on first request.
//!
//! Font programs come from the `(URW)++ base 35 font set` under `AGPL-3.0-or-later` with the
//! PostScript/PDF document embedding exception; see `assets/LICENSE-URW`.

use std::sync::{Arc, OnceLock};

use miniz_oxide::inflate::decompress_to_vec;

use crate::AssetSource;

struct FontSlot {
    name: &'static str,
    compressed: &'static [u8],
    unpacked: OnceLock<Option<Arc<[u8]>>>,
}

impl FontSlot {
    const fn new(name: &'static str, compressed: &'static [u8]) -> Self {
        Self {
            name,
            compressed,
            unpacked: OnceLock::new(),
        }
    }

    fn load(&self) -> Option<Arc<[u8]>> {
        self.unpacked
            .get_or_init(|| {
                decompress_to_vec(self.compressed)
                    .ok()
                    .map(Arc::<[u8]>::from)
            })
            .clone()
    }
}

static STANDARD_14_SLOTS: [FontSlot; 14] = [
    FontSlot::new(
        "NimbusMonoPS-Regular",
        include_bytes!("../assets/fonts/NimbusMonoPS-Regular.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusMonoPS-Bold",
        include_bytes!("../assets/fonts/NimbusMonoPS-Bold.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusMonoPS-Italic",
        include_bytes!("../assets/fonts/NimbusMonoPS-Italic.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusMonoPS-BoldItalic",
        include_bytes!("../assets/fonts/NimbusMonoPS-BoldItalic.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusSans-Regular",
        include_bytes!("../assets/fonts/NimbusSans-Regular.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusSans-Bold",
        include_bytes!("../assets/fonts/NimbusSans-Bold.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusSans-Italic",
        include_bytes!("../assets/fonts/NimbusSans-Italic.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusSans-BoldItalic",
        include_bytes!("../assets/fonts/NimbusSans-BoldItalic.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusRoman-Regular",
        include_bytes!("../assets/fonts/NimbusRoman-Regular.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusRoman-Bold",
        include_bytes!("../assets/fonts/NimbusRoman-Bold.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusRoman-Italic",
        include_bytes!("../assets/fonts/NimbusRoman-Italic.otf.deflate"),
    ),
    FontSlot::new(
        "NimbusRoman-BoldItalic",
        include_bytes!("../assets/fonts/NimbusRoman-BoldItalic.otf.deflate"),
    ),
    FontSlot::new(
        "StandardSymbolsPS",
        include_bytes!("../assets/fonts/StandardSymbolsPS.otf.deflate"),
    ),
    FontSlot::new(
        "D050000L",
        include_bytes!("../assets/fonts/D050000L.otf.deflate"),
    ),
];

/// An [`AssetSource`] serving the 14 standard PDF fonts from bundled URW `OpenType` faces.
///
/// Each font is deflate-compressed inside the binary and unpacked at most once per process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BundledAssets;

impl AssetSource for BundledAssets {
    fn load(&self, name: &str) -> Option<Arc<[u8]>> {
        STANDARD_14_SLOTS
            .iter()
            .find(|slot| slot.name == name)
            .and_then(FontSlot::load)
    }
}
