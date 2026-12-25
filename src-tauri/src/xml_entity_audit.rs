#![cfg(test)]
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Class-level pin: a quick-xml parser that reads element text also reads the
//! entity references in it.
//!
//! quick-xml hands element text over in pieces: `KDE&apos;s` arrives as
//! `Event::Text("KDE")` + `Event::GeneralRef("apos")` + `Event::Text("s")`.
//! A function that matches `Event::Text` with no `Event::GeneralRef` arm drops
//! the entity, and usually keeps only one of the pieces. That is how an S3
//! bucket named "KDE's Kate Settings" reached the bucket picker as
//! "s Kate Settings" (#1461), after the same defect had been fixed parser by
//! parser in the object listings (`a&b.txt` listed as `b.txt` on Storj). It
//! kept coming back one parser at a time, so this test reads the sources and
//! asserts that the functions matching `Event::Text` without an
//! `Event::GeneralRef` arm are exactly [`ALLOWED`]. Set equality in both
//! directions, so the list cannot rot.
//!
//! Having the arm is not enough: a reference arm kept for one element leaves
//! the others reading pieces. The Jottacloud trash listing expanded
//! references in `<abspath>` only, so `<size>1&#50;3</size>` listed a size
//! of 3. The second test asserts that every value a text arm writes, a
//! reference arm of the same function writes too.
//!
//! [`ALLOWED`] is empty, and "this text holds no entity" is no reason to fill
//! it: XML lets any character arrive as a numeric reference, so a size can be
//! `1&#50;3` and a base64 secret `a&#43;b`. Four functions were first listed
//! on that reasoning (sizes, hashes, dates, credentials) and all four turned
//! out to read such values wrong.

use crate::mtime_parse_audit::{
    char_literal_len, raw_string_open, rust_files, src_dir, strip_test_modules,
};

/// (file relative to `src/`, function, why it may ignore entity references):
/// only for text the function never uses, never for text it believes cannot
/// hold one.
const ALLOWED: &[(&str, &str, &str)] = &[];

/// `source` with comments, string and char literals blanked to spaces, so a
/// comment or a string naming `Event::GeneralRef` neither hides nor fakes an
/// arm. Byte offsets and line breaks are kept.
pub(crate) fn code_only(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &source[i..];
        let end = if rest.starts_with("//") {
            i + rest.find('\n').unwrap_or(rest.len())
        } else if rest.starts_with("/*") {
            i + rest.find("*/").map_or(rest.len(), |e| e + 2)
        } else if let Some(hashes) = raw_string_open(source, i) {
            let close = format!("\"{}", "#".repeat(hashes));
            let body = i + 2 + hashes;
            body + source[body..]
                .find(&close)
                .map_or(source.len() - body, |e| e + close.len())
        } else if bytes[i] == b'"' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'"' {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            (j + 1).min(bytes.len())
        } else if let Some(len) = char_literal_len(rest) {
            i + len
        } else {
            i += rest.chars().next().map_or(1, char::len_utf8);
            continue;
        };
        for byte in &mut out[i..end] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
        i = end;
    }
    String::from_utf8(out).expect("blanking to ASCII spaces keeps UTF-8")
}

/// (name, body start, body end) of every `fn` with a body in `code`, which
/// must already be [`code_only`].
fn fn_bodies(code: &str) -> Vec<(String, usize, usize)> {
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut search = 0;
    while let Some(found) = code[search..].find("fn ") {
        let at = search + found;
        search = at + 3;
        if at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') {
            continue;
        }
        let name: String = code[at + 3..]
            .trim_start()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }
        // The body opens at the first `{` outside the parameters and any
        // array type (`-> [u8; 4]`); a `;` there first is a declaration.
        let mut depth = 0i32;
        let mut open = None;
        for (k, byte) in bytes.iter().enumerate().skip(at + 3) {
            match byte {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b'{' if depth == 0 => {
                    open = Some(k);
                    break;
                }
                b';' if depth == 0 => break,
                _ => {}
            }
        }
        let Some(open) = open else { continue };
        let mut level = 0usize;
        let mut close = code.len();
        for (k, byte) in bytes.iter().enumerate().skip(open) {
            match byte {
                b'{' => level += 1,
                b'}' => {
                    level -= 1;
                    if level == 0 {
                        close = k + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        out.push((name, open, close));
    }
    out
}

/// Names of the functions in `code` (already [`code_only`]) that match
/// `Event::Text` and have no `Event::GeneralRef` arm of their own. Each
/// occurrence belongs to the innermost function around it, so a nested
/// helper is judged on its own arms.
fn functions_missing_entity_refs(code: &str) -> Vec<String> {
    let fns = fn_bodies(code);
    let owners = |pattern: &str| -> std::collections::BTreeSet<usize> {
        code.match_indices(pattern)
            .filter_map(|(at, _)| {
                fns.iter()
                    .enumerate()
                    .filter(|(_, (_, start, end))| *start <= at && at < *end)
                    .min_by_key(|(_, (_, start, end))| end - start)
                    .map(|(index, _)| index)
            })
            .collect()
    };
    let refs = owners("Event::GeneralRef(");
    let mut names: Vec<String> = owners("Event::Text(")
        .difference(&refs)
        .map(|index| fns[*index].0.clone())
        .collect();
    names.sort();
    names
}

/// The block or expression of the arm whose pattern holds `at` in `code`
/// (already [`code_only`]): what follows its `=>`, or the block of the
/// `if let` whose pattern it is.
fn arm_body(code: &str, at: usize) -> &str {
    let bytes = code.as_bytes();
    let mut depth = 0i32;
    let mut k = at;
    let start = loop {
        match bytes.get(k) {
            None => return "",
            Some(b'(' | b'[') => depth += 1,
            Some(b')' | b']') => depth -= 1,
            Some(b'=') if depth <= 0 && bytes.get(k + 1) == Some(&b'>') => break k + 2,
            Some(b'{') if depth <= 0 => break k,
            _ => {}
        }
        k += 1;
    };
    let start = start + code[start..].len() - code[start..].trim_start().len();
    let block = bytes.get(start) == Some(&b'{');
    let mut depth = 0i32;
    for (k, byte) in bytes.iter().enumerate().skip(start) {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' => depth -= 1,
            b'}' => {
                depth -= 1;
                if depth < 0 || (block && depth == 0) {
                    return &code[start..if block { k + 1 } else { k }];
                }
            }
            b',' if depth == 0 && !block => return &code[start..k],
            _ => {}
        }
    }
    &code[start..]
}

/// The places `body` writes: receivers of `push_str`/`push` and the targets
/// of `=` and `op=`, as written (`value`, `self.name`). A receiver reached
/// through a call is the value the call starts from (`value` in
/// `value.get_or_insert_with(String::new).push_str(..)`). A `let` binding is
/// a new name, not a write.
fn writes(body: &str) -> std::collections::BTreeSet<String> {
    let bytes = body.as_bytes();
    let path_before = |end: usize| -> String {
        let mut start = end;
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric()
                || bytes[start - 1] == b'_'
                || bytes[start - 1] == b'.')
        {
            start -= 1;
        }
        body[start..end].trim_matches('.').to_string()
    };
    let mut out = std::collections::BTreeSet::new();
    for call in [".push_str(", ".push("] {
        for (at, _) in body.match_indices(call) {
            // Back over each `.method(..)` before the write.
            let mut end = body[..at].trim_end().len();
            while end > 0 && bytes[end - 1] == b')' {
                let mut depth = 0i32;
                while end > 0 {
                    end -= 1;
                    match bytes[end] {
                        b')' => depth += 1,
                        b'(' => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                }
                let method = path_before(end);
                match method.rsplit_once('.') {
                    // `value.method(`: the value is on the same line.
                    Some((value, _)) => {
                        out.insert(value.to_string());
                        end = 0;
                    }
                    // `.method(` on a line of its own, or a plain call.
                    None => {
                        let dot = body[..end - method.len()].trim_end();
                        end = dot.strip_suffix('.').map_or(0, |d| d.trim_end().len());
                    }
                }
            }
            let target = path_before(end);
            if !target.is_empty() {
                out.insert(target);
            }
        }
    }
    for (at, _) in body.match_indices('=') {
        let next = bytes.get(at + 1).copied();
        let prev = if at > 0 { bytes[at - 1] } else { b' ' };
        if matches!(next, Some(b'=' | b'>')) || matches!(prev, b'=' | b'!' | b'<' | b'>') {
            continue;
        }
        let mut end = at;
        if b"+-*/%&|^".contains(&prev) {
            end -= 1;
        }
        let end = body[..end].trim_end().len();
        let target = path_before(end);
        let before = body[..end - target.len()].trim_end();
        if target.is_empty() || before.ends_with("let") || before.ends_with("mut") {
            continue;
        }
        out.insert(target);
    }
    out
}

/// (function, values) for the functions in `code` (already [`code_only`])
/// that have an `Event::GeneralRef` arm, and whose `Event::Text` arms write
/// values none of their reference arms write.
fn values_missing_entity_refs(code: &str) -> Vec<(String, Vec<String>)> {
    let fns = fn_bodies(code);
    let by_owner = |pattern: &str| {
        let mut owned: std::collections::BTreeMap<usize, std::collections::BTreeSet<String>> =
            std::collections::BTreeMap::new();
        for (at, _) in code.match_indices(pattern) {
            let owner = fns
                .iter()
                .enumerate()
                .filter(|(_, (_, start, end))| *start <= at && at < *end)
                .min_by_key(|(_, (_, start, end))| end - start)
                .map(|(index, _)| index);
            if let Some(owner) = owner {
                owned
                    .entry(owner)
                    .or_default()
                    .extend(writes(arm_body(code, at)));
            }
        }
        owned
    };
    let refs = by_owner("Event::GeneralRef(");
    let mut out: Vec<(String, Vec<String>)> = by_owner("Event::Text(")
        .into_iter()
        .filter_map(|(owner, text)| {
            let referenced = refs.get(&owner)?;
            let missing: Vec<String> = text.difference(referenced).cloned().collect();
            (!missing.is_empty()).then(|| (fns[owner].0.clone(), missing))
        })
        .collect();
    out.sort();
    out
}

/// (file relative to `src/`, its non-test code through [`code_only`]) for
/// every source outside the tests.
fn sources() -> Vec<(String, String)> {
    let root = src_dir();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut out = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .expect("under src")
            .to_string_lossy()
            .replace('\\', "/");
        let source = std::fs::read_to_string(&path).expect("read source");
        if source.trim_start().starts_with("#![cfg(test)]") || rel.ends_with("_tests.rs") {
            continue;
        }
        out.push((rel, code_only(&strip_test_modules(&source))));
    }
    out.sort();
    out
}

fn sites() -> Vec<(String, String)> {
    let mut found = Vec::new();
    for (rel, code) in sources() {
        for name in functions_missing_entity_refs(&code) {
            found.push((rel.clone(), name));
        }
    }
    found.sort();
    found
}

#[test]
fn every_xml_text_reader_also_reads_entity_references() {
    let allowed: Vec<(String, String)> = ALLOWED
        .iter()
        .map(|(file, function, _)| (file.to_string(), function.to_string()))
        .collect();
    assert_eq!(
        sites(),
        allowed,
        "\nA function matching quick-xml `Event::Text` without an `Event::GeneralRef` \
         arm appeared or disappeared outside the tests.\n\
         Element text must accumulate its pieces and expand each reference with \
         providers::xml_text::xml_entity_to_str. Any character can arrive as a \
         reference, so no text is exempt; only text the function never uses goes \
         into ALLOWED, with its reason.\n"
    );
}

#[test]
fn every_value_read_from_text_also_reads_entity_references() {
    let mut found = Vec::new();
    for (rel, code) in sources() {
        for (function, values) in values_missing_entity_refs(&code) {
            found.push(format!("{rel} {function}: {}", values.join(", ")));
        }
    }
    assert!(
        found.is_empty(),
        "\nThese functions write a value from `Event::Text` that no \
         `Event::GeneralRef` arm of theirs writes, so a reference in it is \
         dropped and the value keeps only some of its pieces:\n  {}\n\
         Join the pieces of every such value and expand each reference into it \
         with providers::xml_text::xml_entity_to_str.\n",
        found.join("\n  ")
    );
}

/// The scanner must read code and nothing else, or the test above would be
/// blind: an arm named in a comment or a string is no arm, and a nested
/// function is judged on its own arms.
#[test]
fn the_scanner_reads_arms_in_code_only() {
    let source = r##"
fn listing() {
    match ev { Ok(Event::Text(t)) => {}, _ => {} }
    // Event::GeneralRef( in a comment is no arm
    let _ = "Event::GeneralRef(";
    let _ = r#"Event::GeneralRef("#;
    let _ = br#"a" Event::GeneralRef( "#;
    let _ = '{';
}
fn complete() {
    match ev { Ok(Event::Text(t)) => {}, Ok(Event::GeneralRef(r)) => {}, _ => {} }
}
fn outer() -> [u8; 4] {
    fn inner() { match ev { Event::Text(t) => {} } }
    match ev { Event::GeneralRef(r) => {} }
}
fn declared(x: u8);
"##;
    assert_eq!(
        functions_missing_entity_refs(&code_only(source)),
        vec!["inner", "listing"]
    );
}

/// The value check must see what each arm writes, through an `if` in a block
/// arm, in an expression arm and in an `if let`, and must not take a `let`
/// for a write: a reference arm kept for `path` alone leaves `size` reading
/// pieces.
#[test]
fn the_value_check_compares_what_the_arms_write() {
    let source = r##"
fn partial() {
    match ev {
        Ok(Event::Text(e)) => {
            if tag == "path" { path.push_str(e.as_ref()); } else { let text = e.trim(); size = text.parse(); }
        }
        Ok(Event::GeneralRef(r)) if tag == "path" => { path.push_str(&expand(r)); }
        _ => {}
    }
}
fn whole() {
    match ev {
        Event::Text(t) => { if depth == 0 { return Err(x); } if inside { self.out.push_str(&t); } }
        Event::GeneralRef(r) if inside => self.out.push_str(&expand(r)),
        _ => {}
    }
    if let Event::Text(t) = ev { count += 1; }
    if let Event::GeneralRef(r) = ev { count += 1; }
}
fn no_refs() { match ev { Event::Text(t) => n = 1, _ => {} } }
fn through_calls() {
    match ev {
        Event::Text(t) => {
            kind.get_or_insert_with(String::new).push_str(&t);
            date
                .get_or_insert_with(String::new)
                .push_str(&t);
            buffer(&mut kept, tag).push_str(&t);
        }
        Event::GeneralRef(r) => { date.get_or_insert_with(String::new).push_str(&expand(r)); }
        _ => {}
    }
}
"##;
    assert_eq!(
        values_missing_entity_refs(&code_only(source)),
        vec![
            ("partial".to_string(), vec!["size".to_string()]),
            ("through_calls".to_string(), vec!["kind".to_string()]),
        ]
    );
}
