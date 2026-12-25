//! Answers the questions of a probe file with `RuPDF`'s libraries.
//!
//! `tools/oracle/probe.c` answers the same questions with `MuPDF`, in the same words.

use std::fmt::Write as _;
use std::fs;

use rupdf_codec::crypto::{self, Padding};
use rupdf_core::{Matrix, Rect, natural_cmp, number};

use crate::probe_draw;

/// Prints one answer for each question in a file, or draws a shape script.
pub(crate) fn probe(words: &[&str]) -> Result<(), String> {
    match words {
        ["draw", rest @ ..] => probe_draw::draw(rest),
        [path] => {
            let text =
                fs::read_to_string(path).map_err(|error| format!("cannot read {path}: {error}"))?;
            print!("{}", answer_all(&text)?);
            Ok(())
        }
        _ => Err(
            "usage: rupdf-parity probe <file>, or rupdf-parity probe draw [--format FMT] [--dpi N] <file> <output>"
                .to_owned(),
        ),
    }
}

fn answer_all(text: &str) -> Result<String, String> {
    let mut answers = String::new();
    for line in text
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let answer = answer(line).map_err(|error| format!("{line}: {error}"))?;
        // Writing to a String cannot fail.
        let _ = writeln!(answers, "{line} = {answer}");
    }
    Ok(answers)
}

fn answer(line: &str) -> Result<String, String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    Ok(match words.as_slice() {
        ["real", text] => number::parse_real_lenient(text.as_bytes())
            // MuPDF keeps numbers as f32, so compare at that precision.
            .map_or_else(|| "none".to_owned(), |value| fixed(&[value as f32])),
        ["print", text] => {
            let [value] = numbers(&[*text])?;
            number::format_real_f32(value)
        }
        ["round", rest @ ..] => {
            let [x0, y0, x1, y1] = numbers(rest)?;
            let r = Rect { x0, y0, x1, y1 }.round_out();
            format!("{} {} {} {}", r.x0, r.y0, r.x1, r.y1)
        }
        ["map", rest @ ..] => {
            let [a, b, c, d, e, f, x0, y0, x1, y1] = numbers(rest)?;
            let r = Matrix { a, b, c, d, e, f }.transform_rect(Rect { x0, y0, x1, y1 });
            fixed(&[r.x0, r.y0, r.x1, r.y1])
        }
        ["concat", rest @ ..] => {
            let [a, b, c, d, e, f, g, h, i, j, k, l] = numbers(rest)?;
            let second = Matrix {
                a: g,
                b: h,
                c: i,
                d: j,
                e: k,
                f: l,
            };
            matrix(Matrix { a, b, c, d, e, f }.concat(second))
        }
        ["invert", rest @ ..] => {
            let [a, b, c, d, e, f] = numbers(rest)?;
            Matrix { a, b, c, d, e, f }
                .invert()
                .map_or_else(|| "none".to_owned(), matrix)
        }
        ["md5", data] => to_hex(&crypto::md5(&from_hex(data)?)),
        ["sha256", data] => to_hex(&crypto::sha256(&from_hex(data)?)),
        ["sha384", data] => to_hex(&crypto::sha384(&from_hex(data)?)),
        ["sha512", data] => to_hex(&crypto::sha512(&from_hex(data)?)),
        ["rc4", key, data] => to_hex(&crypto::rc4(&from_hex(key)?, &from_hex(data)?)),
        ["aes", key, first, data] => {
            let first = <[u8; 16]>::try_from(from_hex(first)?)
                .map_err(|_| "the first block needs 16 bytes")?;
            let (key, data) = (from_hex(key)?, from_hex(data)?);
            let plain = crypto::aes_cbc_decrypt(&key, &first, &data, Padding::None)
                .map_err(|error| error.to_string())?;
            to_hex(&plain)
        }
        // The order as -1, 0, or 1.
        ["compare", a, b] => (natural_cmp(a, b) as i8).to_string(),
        _ => return Err("unknown question".to_owned()),
    })
}

fn numbers<const N: usize>(words: &[&str]) -> Result<[f32; N], String> {
    let values = words
        .iter()
        .map(|word| {
            word.parse::<f32>()
                .map_err(|_| format!("'{word}' is not a number"))
        })
        .collect::<Result<Vec<f32>, String>>()?;
    <[f32; N]>::try_from(values).map_err(|values| format!("{} numbers, expected {N}", values.len()))
}

/// Four decimals each, as `probe.c` prints them.
fn fixed(values: &[f32]) -> String {
    let texts: Vec<String> = values
        .iter()
        // Adding zero turns negative zero into zero.
        .map(|value| format!("{:.4}", value + 0.0))
        .collect();
    texts.join(" ")
}

fn matrix(m: Matrix) -> String {
    fixed(&[m.a, m.b, m.c, m.d, m.e, m.f])
}

/// Reads hexadecimal digits; "-" stands for no bytes.
fn from_hex(text: &str) -> Result<Vec<u8>, String> {
    if text == "-" {
        return Ok(Vec::new());
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .filter(|pair| pair.len() == 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| "not hexadecimal".to_owned())
        })
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // Writing to a String cannot fail.
        let _ = write!(text, "{byte:02x}");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_repeat_the_question() {
        let answers =
            answer_all("# note\n\nround 0.2 0.8 9.1 9.9\ncompare page2 page10\n").unwrap();
        assert_eq!(
            answers,
            "round 0.2 0.8 9.1 9.9 = 0 0 10 10\ncompare page2 page10 = -1\n"
        );
    }

    #[test]
    fn known_answers() {
        assert_eq!(answer("md5 -").unwrap(), "d41d8cd98f00b204e9800998ecf8427e");
        // NIST SP 800-38A, F.2.2
        let aes = "aes 2b7e151628aed2a6abf7158809cf4f3c 000102030405060708090a0b0c0d0e0f \
                   7649abac8119b246cee98e9b12e9197d";
        assert_eq!(answer(aes).unwrap(), "6bc1bee22e409f96e93d7e117393172a");
        assert_eq!(
            answer("concat 2 0 0 2 0 0 1 0 0 1 10 20").unwrap(),
            "2.0000 0.0000 0.0000 2.0000 10.0000 20.0000"
        );
    }

    #[test]
    fn bad_questions_are_errors() {
        for line in [
            "what 1",
            "round 1 2 3",
            "md5 abc",
            "md5 zz",
            "round a b c d",
        ] {
            assert!(answer(line).is_err(), "{line}");
        }
    }

    #[test]
    fn every_question_in_the_repository_has_an_answer() {
        let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/../../parity/probe");
        for name in ["real", "print", "geometry", "crypto", "order"] {
            let text = fs::read_to_string(format!("{folder}/{name}.txt")).unwrap();
            assert!(answer_all(&text).is_ok(), "{name}");
        }
    }
}
