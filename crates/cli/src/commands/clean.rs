//! `rupdf clean` -- repair, rewrite, garbage-collect, compress/decompress, sanitize, linearize,
//! encrypt/decrypt, and subset pages of a PDF file.

use std::fs;
use std::sync::Arc;

use rupdf_core::CancelToken;
use rupdf_pdf::content::{Sanitizer, rewrite_pages};
use rupdf_pdf::protect::{ResubsetOptions, resubset_fonts};
use rupdf_pdf::resource::Loader;
use rupdf_pdf::syntax::write::{
    Compression, EncryptionChange, Garbage, StreamMode, WriteMode, WriteOptions, save,
};
use rupdf_pdf::syntax::{
    Edit, EncryptionMethod, EncryptionSettings, File, OpenOptions, Permissions, check,
};
use serde_json::json;

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{RunIo, build_loader_options};
use crate::pages::parse_page_ranges;

const CLEAN_SHORT: &str = "p:gzfidacslSDE:O:u:o:P:It";
const CLEAN_LONG: &[LongFlag] = &[
    LongFlag::switch("pretty"),
    LongFlag::switch("decrypt"),
    LongFlag::switch("incremental"),
    LongFlag::switch("objstms"),
    LongFlag::switch("subset-fonts"),
    LongFlag::switch("deterministic"),
    LongFlag::switch("brotli"),
    LongFlag::value("user-password"),
    LongFlag::value("owner-password"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Runs the `clean` command.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable PDF, or write errors.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: CLEAN_SHORT,
        long: CLEAN_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        write_help(io)?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let has_encrypt = parsed.value('E').is_some();

    // Determine output path: positional[1] (unless omitted, defaulting to `out.pdf`), or `-o`
    // when encryption is not active.
    let (output_path, page_specs): (String, &[String]) =
        if let Some(pos_out) = parsed.positionals().get(1) {
            (pos_out.clone(), &parsed.positionals()[2..])
        } else if !has_encrypt && let Some(o_val) = parsed.value('o') {
            (o_val.to_owned(), &[])
        } else {
            ("out.pdf".to_owned(), &[])
        };

    let raw_bytes: Arc<[u8]> = fs::read(input_path)?.into();
    let input_len = raw_bytes.len();
    let open_opts = OpenOptions {
        password: parsed.value('p').map(str::to_owned),
        ..OpenOptions::default()
    };
    let opened = File::open(raw_bytes, &open_opts)?;
    let checked = check(&opened)?;
    let problems_found = checked.problems.len();
    let mut file = checked.file;

    // Optional page subsetting.
    let orig_page_count = file.page_count();
    if !page_specs.is_empty() {
        let selected = parse_page_ranges(page_specs, orig_page_count)?;
        let mut edit = Edit::new(&file);
        edit.rearrange_pages(&selected)?;
        file = edit.commit();
    }

    let cancel = CancelToken::new();

    // Optional content-stream cleaning / sanitization (-c or -s).
    if parsed.has('c') || parsed.has('s') {
        let loader = Loader::new(file.clone(), build_loader_options(&parsed)?);
        let all_pages: Vec<usize> = (0..file.page_count()).collect();
        let mut edit = Edit::new(&file);
        let mut sanitizer = Sanitizer::new();
        rewrite_pages(&mut edit, &loader, &all_pages, &mut sanitizer, &cancel)?;
        file = edit.commit();
    }

    // Optional font resubsetting (--subset-fonts).
    if parsed.has_long("subset-fonts") {
        let loader = Loader::new(file.clone(), build_loader_options(&parsed)?);
        let (resub, _) = resubset_fonts(&file, &loader, &ResubsetOptions::default(), &cancel)?;
        file = resub;
    }

    let garbage = match parsed.count('g') {
        0 => Garbage::None,
        1 => Garbage::Unused,
        2 => Garbage::Compact,
        3 => Garbage::MergeDuplicates,
        _ => Garbage::MergeStreams,
    };

    let streams = if parsed.has('d') {
        StreamMode::Decompress
    } else if parsed.has('z') || parsed.has('f') || parsed.has('i') {
        StreamMode::Compress
    } else {
        StreamMode::Keep
    };

    let compression = if parsed.has_long("brotli") {
        Compression::Brotli(6)
    } else {
        Compression::Flate(6)
    };

    let encryption = if parsed.has('D') || parsed.has_long("decrypt") {
        EncryptionChange::Remove
    } else if let Some(enc_name) = parsed.value('E') {
        let method = parse_encryption_method(enc_name)?;
        let user_pw = parsed
            .value('u')
            .or_else(|| parsed.long_value("user-password"))
            .unwrap_or("")
            .to_owned();
        let owner_pw = parsed
            .value('O')
            .or_else(|| parsed.value('o'))
            .or_else(|| parsed.long_value("owner-password"))
            .unwrap_or("")
            .to_owned();
        let permissions = match parsed.value('P') {
            Some(p_str) => parse_permissions(p_str)?,
            None => Permissions::ALL,
        };
        EncryptionChange::Set(EncryptionSettings {
            method,
            user_password: user_pw,
            owner_password: owner_pw,
            permissions,
            plain_metadata: false,
        })
    } else {
        EncryptionChange::Keep
    };

    let linearize = parsed.has('l');
    let object_streams = (parsed.has('S') || parsed.has_long("objstms")) && !linearize;
    let pretty = parsed.has_long("pretty") || (!parsed.has('t') && parsed.has('d'));
    let mode = if parsed.has('I') || parsed.has_long("incremental") {
        WriteMode::Incremental
    } else {
        WriteMode::Rewrite
    };

    let write_opts = WriteOptions {
        mode,
        streams,
        compression,
        garbage,
        encryption,
        object_streams,
        linearize,
        pretty,
        ascii: parsed.has('a'),
        deterministic: parsed.has_long("deterministic"),
        ..WriteOptions::default()
    };

    save(&file, &output_path, &write_opts)?;
    let output_len = fs::metadata(&output_path).map(|m| m.len()).unwrap_or(0);

    if json_mode {
        io.write_json(&json!({
            "command": "clean",
            "input": input_path,
            "output": output_path,
            "input_bytes": input_len,
            "output_bytes": output_len,
            "input_pages": orig_page_count,
            "output_pages": file.page_count(),
            "structural_problems_checked": problems_found,
            "garbage_level": parsed.count('g').min(4),
            "linearized": linearize,
            "object_streams": object_streams,
        }))?;
    }

    Ok(())
}

fn parse_encryption_method(name: &str) -> CliResult<EncryptionMethod> {
    match name.trim().to_ascii_lowercase().as_str() {
        "rc4-40" | "rc440" => Ok(EncryptionMethod::Rc4Bits40),
        "rc4-128" | "rc4128" | "rc4" => Ok(EncryptionMethod::Rc4Bits128),
        "aes-128" | "aes128" => Ok(EncryptionMethod::Aes128),
        "aes-256" | "aes256" | "aes" => Ok(EncryptionMethod::Aes256),
        "aes-256-gcm" | "aes256-gcm" | "aes-gcm" | "gcm" => Ok(EncryptionMethod::Aes256Gcm),
        "none" => Err(CliError::usage("use -D / --decrypt to remove encryption")),
        other => Err(CliError::usage(format!(
            "unknown encryption method {other:?}; expected rc4-40, rc4-128, aes-128, aes-256, or aes-256-gcm"
        ))),
    }
}

fn parse_permissions(spec: &str) -> CliResult<Permissions> {
    if let Ok(raw) = spec.trim().parse::<i32>() {
        return Ok(Permissions::from_entry(raw));
    }
    let mut perms = Permissions::NONE;
    for token in spec.split(',') {
        match token.trim().to_ascii_lowercase().as_str() {
            "all" => perms = Permissions::ALL,
            "none" => perms = Permissions::NONE,
            "print" => perms = perms.with(Permissions::PRINT),
            "print-hq" | "hqprint" => {
                perms = perms
                    .with(Permissions::PRINT)
                    .with(Permissions::PRINT_HIGH_QUALITY);
            }
            "modify" => perms = perms.with(Permissions::MODIFY),
            "copy" => perms = perms.with(Permissions::COPY),
            "annotate" => perms = perms.with(Permissions::ANNOTATE),
            "forms" | "fill-forms" => perms = perms.with(Permissions::FILL_FORMS),
            "accessibility" => perms = perms.with(Permissions::ACCESSIBILITY),
            "assemble" => perms = perms.with(Permissions::ASSEMBLE),
            other => {
                return Err(CliError::usage(format!(
                    "invalid permission token {other:?}; expected integer bitmask or comma-separated names"
                )));
            }
        }
    }
    Ok(perms)
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} clean [options] <input.pdf> [output.pdf] [pages...]\n\
         \n\
         Repair, rewrite, garbage-collect, compress/decompress, sanitize, linearize,\n\
         encrypt/decrypt, and subset pages of a PDF file.\n\
         Note: Unlike MuPDF 1.28, RuPDF fully supports linearized saving (-l) and\n\
         ISO/TS 32003 AES-256-GCM encryption (-E aes-256-gcm).\n\
         \n\
         Options:\n\
           -p <password>  Password for encrypted input PDF\n\
           -g             Garbage collect unused objects (-gg compact, -ggg dedup, -gggg dedup streams)\n\
           -z             Compress streams (Flate; add --brotli for Brotli)\n\
           -f             Compress font streams\n\
           -i             Compress image streams\n\
           -d             Decompress streams\n\
           -a             ASCII-hex encode streams\n\
           -c             Clean/normalize content streams\n\
           -s             Sanitize content streams\n\
           -l             Linearize output PDF for fast web view\n\
           -S             Compress objects into PDF 1.5 object streams (alias: --objstms)\n\
           -I             Incremental update save (alias: --incremental)\n\
           -D             Decrypt (remove encryption; alias: --decrypt)\n\
           -E <method>    Encrypt: rc4-40, rc4-128, aes-128, aes-256, aes-256-gcm\n\
           -u <password>  User password when encrypting\n\
           -O <password>  Owner password when encrypting (also -o when -E is set)\n\
           -P <perms>     Permission bitmask or names (print,copy,modify,annotate,forms,assemble)\n\
           -t             Compact object formatting\n\
           --pretty       Pretty-print PDF dictionaries\n\
           --subset-fonts Re-subset embedded fonts to used glyphs\n\
           --deterministic Produce repeatable byte-identical output\n\
           --json         Emit JSON summary",
        io.program
    )?;
    Ok(())
}
