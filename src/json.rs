pub(crate) fn members(v: &[u8]) -> Members<'_> {
    let at = space(v, 0);
    match v.get(at) {
        Some(b'{') => Members {
            v,
            at: at + 1,
            keyed: true,
        },
        Some(b'[') => Members {
            v,
            at: at + 1,
            keyed: false,
        },
        _ => Members {
            v,
            at: v.len(),
            keyed: false,
        },
    }
}

pub(crate) fn member<'a>(v: &'a [u8], key: &str) -> &'a [u8] {
    members(v)
        .find(|(k, _)| *k == key.as_bytes())
        .map_or(b"", |(_, v)| v)
}

pub(crate) struct Members<'a> {
    v: &'a [u8],
    at: usize,
    keyed: bool,
}

impl<'a> Iterator for Members<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let v = self.v;
        let mut at = space(v, self.at);
        if v.get(at) == Some(&b',') {
            at = space(v, at + 1);
        }
        let mut key: &[u8] = b"";
        if self.keyed {
            if v.get(at) != Some(&b'"') {
                return None;
            }
            let end = skip(v, at)?;
            key = &v[at + 1..end - 1];
            at = space(v, end);
            if v.get(at) != Some(&b':') {
                return None;
            }
            at = space(v, at + 1);
        }
        let end = skip(v, at)?;
        if end == at {
            return None;
        }
        self.at = end;
        Some((key, &v[at..end]))
    }
}

fn space(v: &[u8], mut at: usize) -> usize {
    while matches!(v.get(at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        at += 1;
    }
    at
}

fn skip(v: &[u8], at: usize) -> Option<usize> {
    let mut end = at;
    match *v.get(at)? {
        b'"' => loop {
            end += 1;
            match *v.get(end)? {
                b'"' => return Some(end + 1),
                b'\\' => end += 1,
                _ => {}
            }
        },
        b'{' | b'[' => {
            let mut depth = 0usize;
            loop {
                match *v.get(end)? {
                    b'"' => end = skip(v, end)? - 1,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' if depth == 1 => return Some(end + 1),
                    b'}' | b']' => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
        }
        _ => {
            while !matches!(
                v.get(end),
                None | Some(b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
            ) {
                end += 1;
            }
            Some(end)
        }
    }
}

pub(crate) fn string(v: &[u8], limit: usize) -> String {
    let Some(v) = v.strip_prefix(b"\"").and_then(|v| v.strip_suffix(b"\"")) else {
        return String::new();
    };
    let mut out = Vec::with_capacity(v.len().min(limit));
    let mut at = 0;
    while at < v.len() && out.len() < limit {
        if v[at] != b'\\' {
            let run = v[at..]
                .iter()
                .position(|&c| c == b'\\')
                .unwrap_or(v.len() - at);
            let run = run.min(limit - out.len());
            out.extend_from_slice(&v[at..at + run]);
            at += run;
            continue;
        }
        let Some(&c) = v.get(at + 1) else { break };
        at += 2;
        match c {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'u' => {
                let mut point = hex(v, at).unwrap_or(0xFFFD);
                at += 4;
                if (0xD800..0xDC00).contains(&point)
                    && v.get(at..at + 2) == Some(b"\\u")
                    && let Some(low @ 0xDC00..0xE000) = hex(v, at + 2)
                {
                    point = 0x10000 + ((point - 0xD800) << 10) + (low - 0xDC00);
                    at += 6;
                }
                let c = char::from_u32(point).unwrap_or(char::REPLACEMENT_CHARACTER);
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
            c => out.push(c),
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn hex(v: &[u8], at: usize) -> Option<u32> {
    u32::from_str_radix(str::from_utf8(v.get(at..at + 4)?).ok()?, 16).ok()
}

pub(crate) fn is_string(v: &[u8]) -> bool {
    v.starts_with(b"\"") && skip(v, 0) == Some(v.len())
}

pub(crate) fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
