// jetbox_summaries_proto.pb: map<id=1, summary=2 { workspace=9 { uri=1 } }>.
pub(crate) fn agy_workspaces(data: &[u8]) -> Vec<(String, String)> {
    fields(data)
        .filter(|&(f, w, _)| f == 1 && w == 2)
        .filter_map(|(_, _, entry)| {
            let (mut id, mut uri) = (None, None);
            for (f, w, v) in fields(entry) {
                match (f, w) {
                    (1, 2) => id = str::from_utf8(v).ok(),
                    (2, 2) if uri.is_none() => {
                        uri = fields(v)
                            .filter(|&(sf, sw, _)| sf == 9 && sw == 2)
                            .flat_map(|(_, _, ws)| fields(ws))
                            .find_map(|(wf, ww, wv)| {
                                (wf == 1 && ww == 2)
                                    .then(|| str::from_utf8(wv).ok())
                                    .flatten()
                                    .filter(|s| s.starts_with("file://"))
                            });
                    }
                    _ => {}
                }
            }
            Some((id.filter(|s| !s.is_empty())?.to_owned(), file_uri_path(uri?)?))
        })
        .collect()
}

fn file_uri_path(uri: &str) -> Option<String> {
    let bytes = uri.strip_prefix("file://")?.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = bytes.get(i + 1..i + 3).and_then(|s| str::from_utf8(s).ok())
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let path = String::from_utf8(out).ok()?;
    let trimmed = path.trim_end_matches('/');
    Some(if trimmed.is_empty() { "/".into() } else { trimmed.into() })
}

fn varint(data: &mut &[u8]) -> Option<u64> {
    let (mut val, mut shift) = (0u64, 0u32);
    while let Some((&b, rest)) = data.split_first() {
        *data = rest;
        val |= u64::from(b & 0x7f).checked_shl(shift)?;
        if b & 0x80 == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

fn fields(mut data: &[u8]) -> impl Iterator<Item = (u64, u8, &[u8])> {
    std::iter::from_fn(move || {
        let tag = varint(&mut data)?;
        let (field, wire) = (tag >> 3, (tag & 7) as u8);
        let val = match wire {
            0 => {
                let start = data;
                varint(&mut data)?;
                &start[..start.len() - data.len()]
            }
            1 | 5 => {
                let n = if wire == 1 { 8 } else { 4 };
                let (v, rest) = data.split_at_checked(n)?;
                data = rest;
                v
            }
            2 => {
                let n = usize::try_from(varint(&mut data)?).ok()?;
                let (v, rest) = data.split_at_checked(n)?;
                data = rest;
                v
            }
            _ => {
                data = &[];
                return None;
            }
        };
        Some((field, wire, val))
    })
}
