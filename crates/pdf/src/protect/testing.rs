//! Small files for tests.

use crate::syntax::{File, OpenOptions};

/// Opens a file from its objects; object 1 is the catalog.
pub(super) fn open_text(objects: &str) -> File {
    open_bytes(
        format!("%PDF-1.7\n{objects}\ntrailer<</Root 1 0 R>>\nstartxref\n0\n%%EOF\n").into_bytes(),
    )
}

pub(super) fn open_bytes(bytes: Vec<u8>) -> File {
    File::open(bytes.into(), &OpenOptions::default()).expect("a readable file")
}

/// Returns an object that holds a stream without filters.
pub(super) fn stream(entries: &str, data: &str) -> String {
    format!(
        "<<{entries}/Length {}>>stream\n{data}\nendstream",
        data.len()
    )
}

/// Opens a file with one page of 200 by 100 points, object 3, whose content is object 4.
/// `objects` should start at 5.
pub(super) fn page_file(page: &str, content: &str, objects: &str) -> File {
    page_file_with("", page, content, objects)
}

/// Does the same with entries for the catalog.
pub(super) fn page_file_with(catalog: &str, page: &str, content: &str, objects: &str) -> File {
    open_text(&format!(
        "1 0 obj<</Type/Catalog/Pages 2 0 R{catalog}>>endobj\n\
         2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1/MediaBox[0 0 200 100]>>endobj\n\
         3 0 obj<</Type/Page/Parent 2 0 R/Contents 4 0 R{page}>>endobj\n\
         4 0 obj{}endobj\n{objects}",
        stream("", content)
    ))
}

/// Returns the decoded content of a page.
pub(super) fn page_text(file: &File, index: usize) -> String {
    let page = file.page(index).expect("a page");
    let contents = super::read::page_content(file, &page).expect("content");
    String::from_utf8_lossy(&contents).into_owned()
}
