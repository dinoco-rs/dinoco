//! Scanners over Rust source text shared by the attribute and type parsers.
//! They walk characters instead of tokens and step over string, byte-string,
//! raw-string and char literals, so a `,` or `)` inside one never counts.

/// The byte index just past the literal starting at `start`, or `None` when
/// no literal starts there (a lifetime such as `'a` is not a literal).
pub(crate) fn literal_end(source: &str, start: usize) -> Option<usize> {
    let rest = &source[start..];
    let body = rest.strip_prefix('b').unwrap_or(rest);
    let prefix = rest.len() - body.len();

    if let Some(raw) = body.strip_prefix('r') {
        let hashes = raw.bytes().take_while(|&byte| byte == b'#').count();
        if raw[hashes..].starts_with('"') {
            let open = start + prefix + 1 + hashes + 1;
            let close = format!("\"{}", "#".repeat(hashes));
            return source[open..].find(&close).map(|index| open + index + close.len());
        }
        return None;
    }

    if body.starts_with('"') {
        let open = start + prefix + 1;
        let mut escaped = false;
        for (index, ch) in source[open..].char_indices() {
            match ch {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => return Some(open + index + 1),
                _ => {}
            }
        }
        return None;
    }

    if body.starts_with('\'') {
        let open = start + prefix + 1;
        let mut chars = source[open..].char_indices();
        let (_, first) = chars.next()?;
        if first == '\\' {
            let mut escaped = true;
            for (index, ch) in chars {
                match ch {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '\'' => return Some(open + index + 1),
                    _ => {}
                }
            }
            return None;
        }
        // `'x'` is a char; `'a` followed by anything else is a lifetime.
        return match chars.next() {
            Some((index, '\'')) => Some(open + index + 1),
            _ => None,
        };
    }

    None
}

/// Calls `visit` with every character outside literals and its bracket
/// depth, counting `()`, `[]` and `{}`: the number of groups open around it. Stops when `visit` returns `true`,
/// returning that character's index.
fn walk(source: &str, mut visit: impl FnMut(usize, char, usize) -> bool) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = 0;

    while index < source.len() {
        let ch = source[index..].chars().next()?;
        // Only a quote, `b` or `r` can start a literal; an identifier such as
        // `bar` is told apart by `literal_end` finding no quote after it.
        let starts_word = index == 0 || !is_ident_char(source[..index].chars().next_back().unwrap_or(' '));
        if matches!(ch, '"' | '\'') || (starts_word && matches!(ch, 'b' | 'r')) {
            if let Some(end) = literal_end(source, index) {
                index = end;
                continue;
            }
        }

        match ch {
            '(' | '[' | '{' => {
                if visit(index, ch, depth) {
                    return Some(index);
                }
                depth += 1;
            }
            // A closer is visited at the depth of the group it closes, so
            // only one with no group open is at depth 0.
            ')' | ']' | '}' => {
                if visit(index, ch, depth) {
                    return Some(index);
                }
                depth = depth.saturating_sub(1);
            }
            _ => {
                if visit(index, ch, depth) {
                    return Some(index);
                }
            }
        }
        index += ch.len_utf8();
    }

    None
}

/// The index of the bracket that closes the one at `open`.
pub(crate) fn closing_bracket(source: &str, open: usize) -> Option<usize> {
    let close = match source[open..].chars().next()? {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        _ => return None,
    };
    let inner = &source[open + 1..];
    walk(inner, |_, ch, depth| depth == 0 && ch == close).map(|index| open + 1 + index)
}

/// `source` split at every `separator` outside brackets and literals, each
/// part trimmed. A trailing separator leaves no empty last part.
pub(crate) fn split_top_level(source: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    walk(source, |index, ch, depth| {
        if depth == 0 && ch == separator {
            parts.push(source[start..index].trim());
            start = index + ch.len_utf8();
        }
        false
    });
    let last = source[start..].trim();
    if !last.is_empty() {
        parts.push(last);
    }
    parts
}

pub(crate) fn is_ident_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

pub(crate) fn is_ident(value: &str) -> bool {
    let value = value.strip_prefix("r#").unwrap_or(value);
    let mut chars = value.chars();
    chars.next().is_some_and(|first| first == '_' || first.is_alphabetic()) && chars.all(is_ident_char)
}

/// `value` as the content of a Rust string literal: `"` and `\` escaped.
pub(crate) fn escape_str(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The content of a complete string literal (`"..."` or a raw string), or
/// `None` when `source` is not exactly one string literal.
pub(crate) fn unquote_str(source: &str) -> Option<String> {
    if !matches!(source.chars().next(), Some('"' | 'r')) || literal_end(source, 0) != Some(source.len()) {
        return None;
    }

    if let Some(raw) = source.strip_prefix('r') {
        let hashes = raw.bytes().take_while(|&byte| byte == b'#').count();
        return Some(raw[hashes + 1..raw.len() - 1 - hashes].to_string());
    }

    let inner = &source[1..source.len() - 1];
    let mut value = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            value.push(ch);
            continue;
        }
        match chars.next()? {
            'n' => value.push('\n'),
            'r' => value.push('\r'),
            't' => value.push('\t'),
            '0' => value.push('\0'),
            '\\' => value.push('\\'),
            '"' => value.push('"'),
            '\'' => value.push('\''),
            'x' => {
                let code = chars.by_ref().take(2).collect::<String>();
                value.push(char::from(u8::from_str_radix(&code, 16).ok()?));
            }
            'u' => {
                let code = chars.by_ref().skip(1).take_while(|&ch| ch != '}').collect::<String>();
                value.push(char::from_u32(u32::from_str_radix(&code, 16).ok()?)?);
            }
            // A line continuation: the newline and the indentation after it.
            '\n' => {
                let rest = chars.as_str().trim_start();
                chars = rest.chars();
            }
            _ => return None,
        }
    }
    Some(value)
}

/// Whether `source` is a number literal: `5`, `-1`, `2.5`, `1_000`, `1e3`,
/// `0xff`, `10u8`.
pub(crate) fn is_number(source: &str) -> bool {
    let digits = source.strip_prefix('-').unwrap_or(source);
    digits.chars().next().is_some_and(|first| first.is_ascii_digit())
        && digits.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.'))
        && !digits.ends_with('.')
}
