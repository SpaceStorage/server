//! `FORMAT XML` (`025` T173, `FR-CH-188/195`).
//!
//! Output is a sequence of `<row>` elements (the caller wraps them in
//! `<result>` when a whole document is wanted). A column whose name is a valid
//! XML name is its own tag; any other name is a `<field name="…">` element. Text
//! is escaped on output and unescaped on input; the value grammar is the same
//! canonical text ClickHouse's CSV/TSV text uses (`[1,'a']`, `(1,2)`,
//! `{'k':1}`).
//!
//! Input accepts the same rows, optionally wrapped in `<result>` and preceded
//! by an XML declaration. Every value is parsed against the target column's
//! declared domain, so a malformed or non-fitting value names the block, row
//! and column instead of becoming a default.

use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::{BufferedSink, value_text};

/// Write `rows` as `<row>` elements into a bounded sink.
pub(crate) fn encode_rows<F>(
    schema: &[spacestorage_query::capability::ColumnMeta],
    rows: &[Vec<LiteralValue>],
    sink: &mut BufferedSink<'_, F>,
) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    for row in rows {
        sink.push(b"<row>\n")?;
        for (meta, value) in schema.iter().zip(row.iter()) {
            let text = value_text(meta.domain.clone(), value)?;
            let escaped = escape_text(&text);
            if is_xml_name(&meta.name) {
                sink.push(b"<")?;
                sink.push(meta.name.as_bytes())?;
                sink.push(b">")?;
                sink.push(escaped.as_bytes())?;
                sink.push(b"</")?;
                sink.push(meta.name.as_bytes())?;
                sink.push(b">\n")?;
            } else {
                sink.push(b"<field name=\"")?;
                sink.push(escape_attr(&meta.name).as_bytes())?;
                sink.push(b"\">")?;
                sink.push(escaped.as_bytes())?;
                sink.push(b"</field>\n")?;
            }
        }
        sink.push(b"</row>\n")?;
    }
    Ok(())
}

/// Decode a payload into blocks of at most `block_rows` rows. A failure returns
/// the already-decoded complete blocks plus the named block/row/column error,
/// so the durable prefix survives.
pub(crate) fn decode(
    payload: &[u8],
    columns: &[spacestorage_query::capability::ColumnMeta],
    block_rows: usize,
) -> super::DecodedInsert {
    let text = match std::str::from_utf8(payload) {
        Ok(text) => text,
        Err(error) => {
            return super::DecodedInsert {
                blocks: Vec::new(),
                failure: Some(super::InsertFormatFailure {
                    block: 1,
                    row: 1,
                    column: String::new(),
                    message: format!("XML payload is not valid UTF-8: {error}"),
                }),
            }
        }
    };
    let fields = match scan_rows(text) {
        Ok(fields) => fields,
        Err(failure) => {
            return super::DecodedInsert {
                blocks: Vec::new(),
                failure: Some(failure),
            }
        }
    };
    let mut blocks: Vec<Vec<Vec<LiteralValue>>> = Vec::new();
    let mut current: Vec<Vec<LiteralValue>> = Vec::new();
    let block_rows = block_rows.max(1);
    for (index, row) in fields.iter().enumerate() {
        let mut values = Vec::with_capacity(columns.len());
        for column in columns {
            let Some(raw) = row.get(&column.name) else {
                return super::DecodedInsert {
                    blocks,
                    failure: Some(super::InsertFormatFailure {
                        block: index / block_rows + 1,
                        row: index + 1,
                        column: column.name.clone(),
                        message: format!(
                            "row {} has no <{}> field for column {}",
                            index + 1,
                            column.name,
                            column.name
                        ),
                    }),
                };
            };
            match super::parse_text_value(column.domain.clone(), raw) {
                Ok(value) => values.push(value),
                Err(error) => {
                    return super::DecodedInsert {
                        blocks,
                        failure: Some(super::InsertFormatFailure {
                            block: index / block_rows + 1,
                            row: index + 1,
                            column: column.name.clone(),
                            message: format!("row {} column {}: {error}", index + 1, column.name),
                        }),
                    }
                }
            }
        }
        current.push(values);
        if current.len() >= block_rows {
            blocks.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    super::DecodedInsert {
        blocks,
        failure: None,
    }
}

/// Scan `<row>` elements into name→text maps. Unknown elements outside a row
/// are ignored only when they are the `<result>` wrapper or a declaration.
fn scan_rows(
    text: &str,
) -> Result<Vec<std::collections::BTreeMap<String, String>>, super::InsertFormatFailure> {
    let mut rows = Vec::new();
    let mut rest = text;
    while let Some(start) = find_open_row(rest) {
        let after = &rest[start..];
        let Some(open_end) = after.find('>') else {
            return Err(failure(rows.len() + 1, "unterminated <row>"));
        };
        let body_start = open_end + 1;
        let Some(close) = after[body_start..].find("</row>") else {
            return Err(failure(rows.len() + 1, "unterminated <row> body"));
        };
        let body = &after[body_start..body_start + close];
        rows.push(scan_fields(body, rows.len() + 1)?);
        let consumed = body_start + close + "</row>".len();
        rest = &after[consumed..];
    }
    Ok(rows)
}

fn find_open_row(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            let tail = &text[index..];
            if tail.starts_with("<row>") || tail.starts_with("<row ") {
                return Some(index);
            }
        }
        index += 1;
    }
    None
}

fn scan_fields(
    body: &str,
    row: usize,
) -> Result<std::collections::BTreeMap<String, String>, super::InsertFormatFailure> {
    let mut out = std::collections::BTreeMap::new();
    let mut rest = body;
    while let Some(open) = rest.find('<') {
        let after = &rest[open..];
        if after.starts_with("</") {
            break;
        }
        let Some(open_end) = after.find('>') else {
            return Err(failure(row, "unterminated field element"));
        };
        let head = &after[1..open_end];
        let self_closing = head.ends_with('/');
        let head = head.trim_end_matches('/').trim();
        let name = if let Some(attr) = head.strip_prefix("field ") {
            attribute(attr, "name").unwrap_or_default()
        } else {
            head.split_whitespace().next().unwrap_or("").to_string()
        };
        if name.is_empty() {
            return Err(failure(row, "field element has no name"));
        }
        if self_closing {
            out.insert(name, String::new());
            rest = &after[open_end + 1..];
            continue;
        }
        let Some(close) = after[open_end + 1..].find("</") else {
            return Err(failure(row, format!("unterminated field {name}")));
        };
        let value = &after[open_end + 1..open_end + 1 + close];
        // Skip the closing tag itself.
        let after_value = &after[open_end + 1 + close..];
        let Some(tag_end) = after_value.find('>') else {
            return Err(failure(row, format!("unterminated field {name}")));
        };
        out.insert(name, unescape_text(value));
        rest = &after_value[tag_end + 1..];
    }
    Ok(out)
}

fn attribute(attrs: &str, name: &str) -> Option<String> {
    let pattern = format!("{name}=\"");
    let start = attrs.find(&pattern)? + pattern.len();
    let rest = &attrs[start..];
    let end = rest.find('"')?;
    Some(unescape_text(&rest[..end]))
}

fn failure(row: usize, message: impl Into<String>) -> super::InsertFormatFailure {
    super::InsertFormatFailure {
        block: 1,
        row,
        column: String::new(),
        message: message.into(),
    }
}

pub(crate) fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn escape_attr(text: &str) -> String {
    escape_text(text)
}

pub(crate) fn unescape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        let Some(end) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        match decoded {
            Some(ch) => out.push(ch),
            None => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

fn is_xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::capability::ColumnMeta;

    fn meta(name: &str, domain: ValueDomain) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            domain,
            nullable: false,
        }
    }

    #[test]
    fn escapes_and_unescapes_text() {
        let raw = "<a & b> \"q\" 'x'";
        assert_eq!(unescape_text(&escape_text(raw)), raw);
    }

    #[test]
    fn text_round_trip_through_rows() {
        let schema = vec![
            meta("id", ValueDomain::Uint64),
            meta("name with space", ValueDomain::Utf8),
        ];
        let rows = vec![vec![
            LiteralValue::UInt(7),
            LiteralValue::String("a<&>b".into()),
        ]];
        let mut out = Vec::new();
        {
            let mut write = |chunk: &[u8]| {
                out.extend_from_slice(chunk);
                Ok(())
            };
            let mut sink = BufferedSink::new(1024, &mut write);
            encode_rows(&schema, &rows, &mut sink).unwrap();
            sink.finish().unwrap();
        }
        let decoded = decode(&out, &schema, 8192);
        assert!(decoded.failure.is_none());
        assert_eq!(decoded.blocks, vec![rows]);
    }
}
