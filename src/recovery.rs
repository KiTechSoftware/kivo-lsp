use kivo::Analysis;

// Recovery is restricted to a temporary copy. Byte offsets before the cursor
// are preserved, so the normal source index can still answer scope queries.
fn parse(text: &str) -> Result<Analysis, kivo::Error> {
    kivo::parse_source(text.as_bytes()).map(|source| source.analysis())
}
fn closing_suffix(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut stack = Vec::new();
    let mut i = 0;
    let mut quote: Option<(u8, bool)> = None;
    let mut block = 0usize;
    let mut line = false;
    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if line {
            if b == b'\n' {
                line = false;
            }
            i += 1;
        } else if block > 0 {
            if b == b'/' && next == Some(b'*') {
                block += 1;
                i += 2;
            } else if b == b'*' && next == Some(b'/') {
                block -= 1;
                i += 2;
            } else {
                i += 1;
            }
        } else if let Some((q, triple)) = quote {
            if q == b'"' && b == b'\\' {
                i = (i + 2).min(bytes.len());
            } else if b == q && (!triple || bytes.get(i..i + 3) == Some(&[q, q, q])) {
                i += if triple { 3 } else { 1 };
                quote = None;
            } else {
                i += 1;
            }
        } else if b == b'#' || b == b'/' && next == Some(b'/') {
            line = true;
            i += 1;
        } else if b == b'/' && next == Some(b'*') {
            block = 1;
            i += 2;
        } else if b == b'"' || b == b'\'' {
            let triple = bytes.get(i..i + 3) == Some(&[b, b, b]);
            quote = Some((b, triple));
            i += if triple { 3 } else { 1 };
        } else {
            match b {
                b'{' => stack.push('}'),
                b'[' => stack.push(']'),
                b'(' => stack.push(')'),
                b'}' | b']' | b')' if stack.pop()? as u8 != b => return None,
                b'}' | b']' | b')' => (),
                _ => (),
            }
            i += 1;
        }
    }
    if quote.is_some() || block != 0 {
        return None;
    }
    let mut suffix = String::new();
    if line {
        suffix.push('\n');
    }
    suffix.extend(stack.into_iter().rev());
    Some(suffix)
}
fn mask_error_lines(mut text: String, cursor: usize) -> Option<Analysis> {
    for _ in 0..5 {
        match parse(&text) {
            Ok(a) => return Some(a),
            Err(e) => {
                let span = e.0.first()?.span.as_ref()?;
                let start = text.get(..span.start)?.rfind('\n').map_or(0, |n| n + 1);
                let end = text
                    .get(span.start..)?
                    .find('\n')
                    .map_or(text.len(), |n| span.start + n);
                if start <= cursor && cursor <= end || start == end {
                    return None;
                }
                let mut bytes = text.into_bytes();
                for b in &mut bytes[start..end] {
                    if *b != b'\r' {
                        *b = b' ';
                    }
                }
                text = String::from_utf8(bytes).ok()?;
            }
        }
    }
    None
}
pub fn recover(text: &str, cursor: usize) -> Option<Analysis> {
    let before = text.get(..cursor)?;
    let after = text.get(cursor..)?;
    // Try a local placeholder while retaining the rest of the document.
    for insert in [
        "",
        "__kivo_completion",
        "null",
        " = null",
        " = null) = null",
    ] {
        let candidate = format!("{before}{insert}{after}");
        if let Ok(a) = parse(&candidate) {
            return Some(a);
        }
        if let Some(a) = mask_error_lines(candidate, cursor) {
            return Some(a);
        }
    }
    // Keep the lexical scopes preceding the cursor and close unfinished constructs.
    let line = before.rsplit('\n').next().unwrap_or("");
    let import =
        line.trim_start().starts_with("import {") || line.trim_start().starts_with("pub import {");
    let fillers: &[&str] = if import {
        &[
            "__kivo_completion} from \"__completion__.kivo\"",
            "} from \"__completion__.kivo\"",
        ]
    } else {
        &[
            "",
            "__kivo_completion",
            "null",
            "__kivo_completion = null) = null",
            " = null) = null",
            ") = null",
            " = null",
        ]
    };
    for filler in fillers {
        let candidate = format!("{before}{filler}");
        if let Some(suffix) = closing_suffix(&candidate) {
            if let Ok(a) = parse(&format!("{candidate}{suffix}")) {
                return Some(a);
            }
        }
    }
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    parse(&before[..line_start]).ok()
}
