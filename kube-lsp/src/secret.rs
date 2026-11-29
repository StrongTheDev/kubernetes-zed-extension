//! Converts a Secret between `data` (base64) and `stringData` (plain text)
//! in the editor, so values can be read and edited.

use crate::tree;
use crate::yaml::{self, Doc};

/// A replacement of whole lines `start..end`.
#[derive(Debug, PartialEq)]
pub struct LineEdit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Direction {
    /// `data` to `stringData`.
    Decode,
    /// `stringData` to `data`.
    Encode,
}

/// What a Secret holds: `(key, value)` per block, in file order.
struct Blocks {
    data: Vec<(String, String)>,
    string_data: Vec<(String, String)>,
    /// Lines of each block, `(start, end)`.
    ranges: Vec<(usize, usize)>,
    indent: String,
}

fn blocks(lines: &[&str], doc: &Doc) -> Option<Blocks> {
    let root = tree::parse(lines, doc)?;
    let entries = |key: &str| -> Option<Vec<(String, String)>> {
        root.get(key)?.entries().iter().map(|(k, v)| Some((k.name.clone(), v.str()?.to_string()))).collect()
    };
    let mut ranges = Vec::new();
    let mut indent = String::new();
    for key in ["data", "stringData"] {
        let Some(node) = root.get(key) else { continue };
        // The key's line: the node starts on it for `{}` and on the next line otherwise.
        let start = (doc.start..=node.pos.line).rev().find(|l| yaml::key_of(lines[*l]).is_some_and(|(c, k, _)| k == key && c == 0))?;
        ranges.push((start, block_end(lines, doc, start)));
        let first = node.entries().first().map(|(k, _)| k.pos.line);
        if let Some(l) = first.filter(|_| indent.is_empty()) {
            indent = lines[l][..yaml::content_col(lines[l])].to_string();
        }
    }
    ranges.sort();
    Some(Blocks {
        data: entries("data").unwrap_or_default(),
        string_data: entries("stringData").unwrap_or_default(),
        ranges,
        indent: if indent.is_empty() { "  ".into() } else { indent },
    })
}

/// One past the last line of the mapping opened by the top-level key on `start`.
fn block_end(lines: &[&str], doc: &Doc, start: usize) -> usize {
    let mut end = start + 1;
    for (i, l) in lines.iter().enumerate().take(doc.end).skip(start + 1) {
        let t = l.trim_start();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if l.len() == t.len() {
            break; // back at the top level
        }
        end = i + 1;
    }
    end
}

/// Whether the doc has something to convert in `direction`.
pub fn can_convert(lines: &[&str], doc: &Doc, direction: Direction) -> bool {
    if doc.kind.as_deref() != Some("Secret") {
        return false;
    }
    let Some(b) = blocks(lines, doc) else { return false };
    match direction {
        Direction::Decode => b.data.iter().any(|(_, v)| decode_text(v).is_some()),
        Direction::Encode => !b.string_data.is_empty(),
    }
}

pub fn convert(lines: &[&str], doc: &Doc, direction: Direction) -> Result<Vec<LineEdit>, String> {
    let b = blocks(lines, doc).ok_or("could not read this Secret")?;
    let (mut data, mut string_data) = (Vec::new(), b.string_data.clone());
    match direction {
        Direction::Decode => {
            for (k, v) in &b.data {
                match decode_text(v) {
                    // `stringData` wins over `data` for the same key, as in the API.
                    Some(text) if !string_data.iter().any(|(s, _)| s == k) => string_data.push((k.clone(), text)),
                    Some(_) => {}
                    None => data.push((k.clone(), v.clone())),
                }
            }
        }
        Direction::Encode => {
            data = b.data.iter().filter(|(k, _)| !string_data.iter().any(|(s, _)| s == k)).cloned().collect();
            data.extend(string_data.drain(..).map(|(k, v)| (k, encode(v.as_bytes()))));
        }
    }
    let mut text = String::new();
    if !string_data.is_empty() {
        text.push_str("stringData:\n");
        for (k, v) in &string_data {
            text.push_str(&format!("{}{}: {}\n", b.indent, key(k), plain_value(v, &b.indent)));
        }
    }
    if !data.is_empty() {
        text.push_str("data:\n");
        for (k, v) in &data {
            text.push_str(&format!("{}{}: {v}\n", b.indent, key(k)));
        }
    }
    let mut edits: Vec<LineEdit> = b.ranges.iter().map(|&(start, end)| LineEdit { start, end, text: String::new() }).collect();
    match edits.first_mut() {
        Some(first) => first.text = text,
        None => return Err("this Secret has no data".into()),
    }
    Ok(edits)
}

fn key(k: &str) -> String {
    let plain = k.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) && !k.is_empty();
    if plain { k.to_string() } else { serde_json::to_string(k).unwrap_or_default() }
}

/// A YAML value for `text`: a literal block for multi-line text, else quoted.
fn plain_value(text: &str, indent: &str) -> String {
    let block_safe = text.contains('\n') && !text.contains('\r') && !text.starts_with([' ', '\t', '\n']);
    if !block_safe {
        return serde_json::to_string(text).unwrap_or_default(); // a valid YAML double-quoted string
    }
    let body = text.trim_end_matches('\n');
    let chomp = match text.len() - body.len() {
        0 => "-",
        1 => "",
        _ => "+",
    };
    let pad = format!("{indent}{indent}");
    let mut out = format!("|{chomp}");
    for line in body.split('\n') {
        out.push('\n');
        if !line.is_empty() {
            out.push_str(&pad);
            out.push_str(line);
        }
    }
    for _ in 1..text.len() - body.len() {
        out.push('\n'); // kept trailing blank lines for `|+`
    }
    out
}

/// Base64 that decodes to readable text.
fn decode_text(value: &str) -> Option<String> {
    let text = String::from_utf8(decode(value)?).ok()?;
    text.chars().all(|c| !c.is_control() || matches!(c, '\n' | '\t' | '\r')).then_some(text)
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn decode(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let body = digits.strip_suffix(b"==").or_else(|| digits.strip_suffix(b"=")).unwrap_or(&digits);
    if !digits.len().is_multiple_of(4) || (body.is_empty() && !digits.is_empty()) {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    for chunk in body.chunks(4) {
        let mut n = 0u32;
        for (i, b) in chunk.iter().enumerate() {
            let v = ALPHABET.iter().position(|a| a == b)? as u32;
            n |= v << (18 - 6 * i);
        }
        for i in 0..chunk.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        for s in ["", "a", "ab", "abc", "abcd", "hello world\n", "ü€"] {
            assert_eq!(decode(&encode(s.as_bytes())).unwrap(), s.as_bytes(), "{s}");
        }
        assert_eq!(encode(b"admin"), "YWRtaW4=");
        assert_eq!(decode("YWRt aW4="), Some(b"admin".to_vec()));
        assert_eq!(decode("YWRtaW4"), None);
        assert_eq!(decode("!!!!"), None);
    }

    fn apply(src: &str, edits: &[LineEdit]) -> String {
        let lines = yaml::lines(src);
        let mut out = Vec::new();
        let mut i = 0;
        for e in edits {
            out.extend(lines[i..e.start].iter().map(|l| format!("{l}\n")));
            out.push(e.text.clone());
            i = e.end;
        }
        out.extend(lines[i..].iter().map(|l| format!("{l}\n")));
        out.concat().trim_end_matches('\n').to_string() + "\n"
    }

    fn run(src: &str, d: Direction) -> String {
        let lines = yaml::lines(src);
        let docs = yaml::parse(&lines);
        apply(src, &convert(&lines, &docs[0], d).unwrap())
    }

    #[test]
    fn decodes_and_encodes() {
        let src = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\ndata:\n  user: YWRtaW4=\n  # note\n  cfg: YT0xCmI9Mgo=\n  bin: //79\ntype: Opaque\n";
        let decoded = run(src, Direction::Decode);
        assert_eq!(
            decoded,
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\nstringData:\n  user: \"admin\"\n  cfg: |\n    a=1\n    b=2\ndata:\n  bin: //79\ntype: Opaque\n"
        );
        let encoded = run(&decoded, Direction::Encode);
        assert_eq!(
            encoded,
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\ndata:\n  bin: //79\n  user: YWRtaW4=\n  cfg: YT0xCmI9Mgo=\ntype: Opaque\n"
        );
    }

    #[test]
    fn merges_into_existing_string_data() {
        let src = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\nstringData:\n  a: x\ndata:\n  a: eQ==\n  b: eg==\n";
        assert_eq!(run(src, Direction::Decode), "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\nstringData:\n  a: \"x\"\n  b: \"z\"\n");
        let lines = yaml::lines(src);
        let docs = yaml::parse(&lines);
        assert!(can_convert(&lines, &docs[0], Direction::Encode));
        let cm = src.replace("kind: Secret", "kind: ConfigMap");
        let lines = yaml::lines(&cm);
        assert!(!can_convert(&lines, &yaml::parse(&lines)[0], Direction::Decode));
    }
}
