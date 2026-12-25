//! Whole-page tests. The streams were made for this purpose, and an independent decoder gives the
//! same pages.

use super::*;

/// Name, stream, and page of 24 by 16 pixels.
#[rustfmt::skip]
const PAGES: &[(&str, &str, &str)] = &[
    ("template 0, typical rows",
        "0000000030000100000013000000180000001000000000000000000000000000000126000100\
         00003300000018000000100000000000000000000803fffdff02fefefe5ac7c7b3b8eb140eaf\
         3907cb27da7f6118e8dcb8a9c9ddffac",
        "710004f228080407c40407c40407c4826894c209c443e000f08010f08010f08010f08010f080\
         10f08010f08010f08010"),
    ("template 0, moved pixels",
        "0000000030000100000013000000180000001000000000000000000000000000000126000100\
         00004c00000018000000100000000000000000000005fdfdfffa00fefe3685c693475f4edd89\
         a836e1bbed3fb096a9efde680e89b46ae04caa350f2fb4c1a8cba2f03a25a016b5a5fa7bfb44\
         4dffac",
        "3880023c8a020080f89609a25184138843e0007840084013014e4bcbca4ce90aa56d6f080188\
         0994800140010f489421"),
    ("template 1",
        "0000000030000100000013000000180000001000000000000000000000000000000126000100\
         00004600000018000000100000000000000000000203ff366128ed9f3c88aec9f2e3c477d201\
         afe354f7eb4c3a6f228c680e99bc27516d306c54bac30e8950d87132d43a6d6e5fffac",
        "3880023c8a020080f89609a25184138843e0007840084013014e4bcbca4ce90aa56d6f080188\
         0994800140010f489421"),
    ("template 2, typical, moved pixel",
        "0000000030000100000013000000180000001000000000000000000000000000000126000100\
         00002d00000018000000100000000000000000000cf7fe576f709f229eaccf7842ada8c9e2b5\
         47287aab4209fa8fffac",
        "710004f228080407c40407c40407c4826894c209c443e000f08010f08010f08010f08010f080\
         10f08010f08010f08010"),
    ("template 3",
        "0000000030000100000013000000180000001000000000000000000000000000000126000100\
         00004600000018000000100000000000000000000602ff3664922d25a2dc9a5b25e145e43a59\
         c72fb0c9d4fe67a0922528f0edd2a2e5f698352732c0bacef7d181675b4e29785bffac",
        "3880023c8a020080f89609a25184138843e0007840084013014e4bcbca4ce90aa56d6f080188\
         0994800140010f489421"),
    ("refinement 0",
        "0000000030000100000013000000180000001000000000000000000000000000000126000100\
         00004300000018000000100000000000000000000402ffb352cfa0f26600afc89aacd77268dd\
         f126dea919e1eb1c409aba13fc9dc62dcc150a58d44922520617e1037f7fffac000000022a00\
         0100000049000000180000001000000000000000000402feff03023ad5003f03b50db8db7e72\
         381a4fa41116ea9b50fbd171ce86216e6311a744fb6bdc8e62c37380ccc44b602cd5776d833f\
         ffac",
        "a87d7f2780014a0027d78adbfdb525406d1bd2d60ff033f122c18723935548ffb236f75b2641\
         d67494407e15cb280d04"),
    ("refinement 1",
        "0000000030000100000013000000180000001000000000000000000000000000000124000100\
         00004300000018000000100000000000000000000402ffb352cfa0f26600afc89aacd77268dd\
         f126dea919e1eb1c409aba13fc9dc62dcc150a58d44922520617e1037f7fffac000000022a20\
         0101000000460000001800000010000000000000000004035249b07ed76a3efb6dc9f0268b19\
         8aef4bceff56e068bbaa738cbe171850e51bbc0cba98017ea3a023ab1e694ce33ce0f2afffac",
        "a87d7f2780014a0027d78adbfdb525406d1bd2d60ff033f122c18723935548ffb236f75b2641\
         d67494407e15cb280d04"),
    ("halftone arithmetic",
        "0000000030000100000013000000180000001000000000000000000000000000000110000100\
         00001302040400000004560e9697e38e3cc740abffac00000002162001010000002f00000018\
         000000100000000000000000000a0000000700000005fffffed40000032003e800b496caba8c\
         b84727ffac",
        "000000003021000a380207982399063801239811ac051c0003c0010cc011cc311c921dccd160\
         820680910098d600de06"),
    ("halftone MMR",
        "0000000030000100000013000000180000001000000000000000000000000000000110000100\
         00001b010404000000043991f3088f85a14904a22ca89c45d17e300100100000000216200101\
         0000004c0000001800000010000000000000000000010000000700000005fffffed400000320\
         03e800b404a4d7f48288c9ae128008008023a0417bf6904082569600200223d410574ad28455\
         c0040040",
        "0002dc0199c431107d0003d701116e2400e316003e6e01f9e217803e0e01fc0212701f25100c\
         6af9c041500009a0096d"),
    ("text arithmetic",
        "0000000030000100000013000000180000001000000000000000000000000000000100000100\
         000013060003ff00000003000000037e26dc98b3ffac000000020020010100000023160203ff\
         00000006000000037b483518c8476b9c0a36934a170fe263d1623560afffac00000003064001\
         02010000002900000018000000100000000000000000008a82000000057497de374fdad6ec39\
         5601746a2161a4ffac",
        "fffff3003ff3003872e3f87bffffffffffffffffffffffffffffffffffffffa977ffbd87ffff\
         ffffffffffffffffffff"),
    ("text huffman",
        "0000000030000100000013000000180000001000000000000000000000000000000100000100\
         00001902150000000300000003d73e5f00fffff0d5fbb06bfff000c000000002002001010000\
         002112170000000500000003b04b060fffacf982983007ffacc1598400cfffacf80508000000\
         0306400102010000003200000018000000100000000000000000008847146800000003000100\
         00000000000000000000000000100180007ab803711a",
        "0000000000000000007ff8007dd8007ff80000c00000c0000040000000000080000080000000\
         00000000000000000000"),
    ("unknown length",
        "00000000300001000000130000001800000010000000000000000000000000000001260001ff\
         ffffff00000018000000100000000000000000000602ffd26aed0eabd8ed8bc82550e00f850c\
         53f9cb73815d7015fd1d3147a9874f8734702546ceaa5ab6996c112d5121dfffac00000010",
        "8350050000943110410050000100009420002e0002804b00880744100061682c034036612702\
         182020180c42200ca141"),
    ("unknown height",
        "000000003000010000001300000018ffffffff000000000000000000801000000001260001ff\
         ffffff00000018000000100000000000000000000602ffd26aed0eabd8ed8bc82550e00f850c\
         53f9cb73815d7015fd1d3147a9874f8734702546ceaa5ab6996c112d5121dfffac0000001000\
         000002320001000000040000000f",
        "8350050000943110410050000100009420002e0002804b00880744100061682c034036612702\
         182020180c42200ca141"),
    ("custom table",
        "0000000030000100000013000000180000001000000000000000000000000000000135000100\
         00000d4400000000000101102448700c00000002002001010000003102510000000300000003\
         e1c7e00080100040e1cfe68026a82e163650e12a49256ebd4070f80000000000000000000000\
         c000000003062002010000002800000018000000100000000000000000000ffc0000000894dc\
         406581cb78bfb5b229193a163fffac",
        "f1fffff0fffff4fffffffffffffffffe3ffffc7ffffc3ffffd3ff1fffff1fffff1fffff1ffff\
         f1fffff1ff1ff1ff7ff1"),
];

/// A dictionary for all pages, a stream that uses it, and the page.
#[rustfmt::skip]
const WITH_GLOBALS: [&str; 3] = [
    "000000010000000000001c060003ff000000020000000365b70d37d444d90aa8140a94857fff\
     ac",
    "0000000030000100000013000000180000001000000000000000000000000000000306200101\
     0000001d0000001800000010000000000000000000742c0000000294f39661ffac",
    "33000000000000000000000000c00004a0000420000000000000000000000000000000000000\
     00000000000000000000",
];

fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text
        .chars()
        .filter_map(|c| c.to_digit(16))
        .map(|digit| digit as u8)
        .collect();
    digits
        .chunks(2)
        .map(|pair| (pair[0] << 4) | pair[1])
        .collect()
}

#[test]
fn pages_match_an_independent_decoder() {
    for (name, stream, expected) in PAGES {
        let page = decode_embedded(&hex(stream), None, 1 << 20);
        assert_eq!(page.error, None, "{name}");
        assert_eq!((page.width, page.height), (24, 16), "{name}");
        assert_eq!(page.data, hex(expected), "{name}");
    }
}

#[test]
fn segments_can_come_from_globals() {
    let [globals, stream, expected] = WITH_GLOBALS.map(hex);
    let page = decode_embedded(&stream, Some(&globals), 1 << 20);
    assert_eq!((page.data, page.error), (expected.clone(), None));
    let without = decode_embedded(&stream, None, 1 << 20);
    assert!(without.error.is_some());
    // The PDF filter gives 0 for black.
    let filter = crate::Filter::Jbig2 {
        globals: Some(globals),
    };
    let inverse: Vec<u8> = expected.iter().map(|byte| !byte).collect();
    assert_eq!(crate::decode(&stream, &filter, 1 << 20).data, inverse);
}

#[test]
fn files_can_be_sequential_or_have_all_headers_first() {
    let (_, stream, expected) = PAGES[0];
    let stream = hex(stream);
    let end = [0, 0, 0, 9, 51, 0, 0, 0, 0, 0, 0];
    let one_page = [0, 0, 0, 1];

    let sequential = [&FILE_ID[..], &[1], &one_page, &stream, &end].concat();
    let page = decode_file(&sequential, 1, 1 << 20);
    assert_eq!((page.data, page.error), (hex(expected), None));

    // Page information: a header of 11 bytes and 19 bytes of data. The region follows.
    let (info, region) = stream.split_at(30);
    let headers = [&info[..11], &region[..11], &end].concat();
    let data = [&info[11..], &region[11..]].concat();
    let random_access = [&FILE_ID[..], &[0], &one_page, &headers, &data].concat();
    let page = decode_file(&random_access, 1, 1 << 20);
    assert_eq!((page.data, page.error), (hex(expected), None));

    assert!(decode_file(&sequential, 2, 1 << 20).error.is_some());
    assert!(decode_file(b"not a file", 1, 1 << 20).error.is_some());
}

#[test]
fn a_cut_stream_still_gives_a_page() {
    for (name, stream, _) in PAGES {
        let stream = hex(stream);
        for length in 0..stream.len() {
            let page = decode_embedded(&stream[..length], None, 1 << 20);
            if length >= 30 && *name != "unknown height" {
                assert_eq!(page.data.len(), 48, "{name} cut to {length}");
            }
        }
    }
}

#[test]
fn damaged_streams_neither_panic_nor_exceed_the_limit() {
    for (_, stream, _) in PAGES {
        let stream = hex(stream);
        // Zeros include the high bytes of sizes, and huge regions would make this test slow.
        for place in (0..stream.len()).filter(|&place| stream[place] != 0) {
            for value in [0x00, 0x01, 0x7F, 0xFF] {
                let mut damaged = stream.clone();
                damaged[place] = value;
                assert!(decode_embedded(&damaged, None, 4096).data.len() <= 4096);
            }
        }
    }
}

#[test]
fn huge_pages_are_refused() {
    let mut stream = hex(PAGES[0].1);
    stream[11..19].fill(0x7F);
    let page = decode_embedded(&stream, None, 1 << 20);
    assert_eq!(page.error, Some(CodecError::LimitExceeded));
    assert!(page.data.is_empty());
}
