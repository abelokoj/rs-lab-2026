#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use rupdf_core::archive::{
    self, Archive, CabArchive, CfbArchive, RarArchive, SevenZArchive, TarArchive, ZipArchive,
};

const READ_LIMIT: usize = 256 * 1024;

fn drain_archive(archive: &dyn Archive) {
    for name in archive.names().into_iter().take(16) {
        let _ = archive.contains(&name);
        let _ = archive.read(&name, READ_LIMIT);
    }
}

fuzz_target!(|data: &[u8]| {
    let shared: Arc<[u8]> = Arc::from(data);

    if let Ok(archive) = archive::open(Arc::clone(&shared)) {
        drain_archive(archive.as_ref());
    }
    if let Ok(zip) = ZipArchive::new(Arc::clone(&shared)) {
        drain_archive(&zip);
    }
    if let Ok(tar) = TarArchive::new(Arc::clone(&shared)) {
        drain_archive(&tar);
    }
    if let Ok(cfb) = CfbArchive::new(Arc::clone(&shared)) {
        drain_archive(&cfb);
    }
    if let Ok(cab) = CabArchive::new(Arc::clone(&shared)) {
        drain_archive(&cab);
    }
    if let Ok(rar) = RarArchive::new(Arc::clone(&shared)) {
        drain_archive(&rar);
    }
    if let Ok(sevenz) = SevenZArchive::new(shared) {
        drain_archive(&sevenz);
    }
});
