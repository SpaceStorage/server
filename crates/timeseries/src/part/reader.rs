//! Sparse index, block decode and columnar reads (`021` FR-032/FR-042; T136).
//!
//! The reader parses the `PFT1` footer, verifies its checksum, rebuilds the
//! label dictionary and the sparse `(series_id, block_offset)` index, then
//! decodes one block per series. A block written by an older release is decoded
//! by the encoding id **inside** the block, never by this build's current
//! default (`021` FR-042), so changing the container's codec or encoding never
//! makes an existing part unreadable.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use spacestorage_codec::block::{BlockHeader, crc32};
use spacestorage_codec::{Codec, Encoding, decompress, encoding};

use crate::error::TimeseriesError;
use crate::index::postings::LabelIndex;
use crate::memtable::SortedRun;
use crate::model::sample::{Sample, SampleValue};
use crate::model::series::Labels;
use crate::part::crypto::SharedPartCipher;
use crate::part::{FOOTER_MAGIC, PART_FORMAT_VERSION, Part, PartMeta};
use crate::series_id::SeriesDictionary;

/// Read and decode a part file without a cipher (cleartext parts only). `dir`
/// is used only to record the absolute path.
pub fn read_part(path: &Path, dir: Option<&Path>) -> Result<Part, TimeseriesError> {
    read_part_with_cipher(path, dir, None)
}

/// Read and decode a part file, opening sealed blocks with `cipher`
/// (`021` T135/FR-035).
pub fn read_part_with_cipher(
    path: &Path,
    dir: Option<&Path>,
    cipher: Option<SharedPartCipher>,
) -> Result<Part, TimeseriesError> {
    let bytes = std::fs::read(path).map_err(crate::part::storage_error)?;
    let mut part = read_part_bytes_with_cipher(&bytes, dir, cipher)?;
    part.path = Some(match dir {
        Some(dir) if path.is_relative() => dir.join(path),
        _ => path.to_path_buf(),
    });
    Ok(part)
}

/// Decode a part from bytes without a cipher (the in-memory test seam).
pub fn read_part_bytes(bytes: &[u8], dir: Option<&Path>) -> Result<Part, TimeseriesError> {
    read_part_bytes_with_cipher(bytes, dir, None)
}

/// Decode a part from bytes, opening sealed blocks with `cipher`.
pub fn read_part_bytes_with_cipher(
    bytes: &[u8],
    _dir: Option<&Path>,
    cipher: Option<SharedPartCipher>,
) -> Result<Part, TimeseriesError> {
    if bytes.len() < 4 {
        return Err(storage("part shorter than its footer length".to_string()));
    }
    let footer_len = u32::from_le_bytes(
        bytes[bytes.len() - 4..]
            .try_into()
            .expect("four footer-length bytes"),
    ) as usize;
    if footer_len < 8 || footer_len > bytes.len() {
        return Err(storage(format!(
            "invalid footer length {footer_len} for a {}-byte part",
            bytes.len()
        )));
    }
    let footer_start = bytes.len() - footer_len;
    let footer = &bytes[footer_start..bytes.len() - 4];

    if footer.len() < 10 || &footer[0..4] != FOOTER_MAGIC {
        return Err(storage("bad part footer magic".to_string()));
    }
    let version = u16::from_le_bytes([footer[4], footer[5]]);
    if version != PART_FORMAT_VERSION {
        return Err(storage(format!(
            "unsupported part format version {version} (this build reads {PART_FORMAT_VERSION})"
        )));
    }
    let mut cursor = 6usize;
    let meta_len = take_u32(footer, &mut cursor)? as usize;
    let meta_json = take(footer, &mut cursor, meta_len)?;
    let mut meta: PartMeta = serde_json::from_slice(meta_json)
        .map_err(|error| storage(format!("meta json: {error}")))?;
    let labels_len = take_u32(footer, &mut cursor)? as usize;
    let labels_json = take(footer, &mut cursor, labels_len)?;
    let index_start = cursor;
    let index_count = take_u32(footer, &mut cursor)? as usize;
    let mut index = Vec::with_capacity(index_count);
    for _ in 0..index_count {
        let series_id =
            u64::from_le_bytes(take(footer, &mut cursor, 8)?.try_into().expect("8 bytes"));
        let offset = u64::from_le_bytes(take(footer, &mut cursor, 8)?.try_into().expect("8 bytes"));
        index.push((series_id, offset));
    }
    let index_bytes = &footer[index_start..cursor];
    let checksum = take_u32(footer, &mut cursor)?;
    if cursor != footer.len() {
        return Err(storage(format!(
            "trailing {} footer bytes",
            footer.len() - cursor
        )));
    }

    // The checksum binds the metadata, the label table and the index.
    meta.checksum = 0;
    let recomputed = {
        let meta_zero =
            serde_json::to_vec(&meta).map_err(|error| storage(format!("meta json: {error}")))?;
        let mut body = Vec::new();
        body.extend_from_slice(&meta_zero);
        body.extend_from_slice(labels_json);
        body.extend_from_slice(index_bytes);
        crc32(&body)
    };
    if recomputed != checksum {
        return Err(storage(format!(
            "part footer checksum mismatch: stored {checksum} computed {recomputed}"
        )));
    }
    meta.checksum = checksum;
    // The file length is the authoritative size; the footer predates it.
    meta.bytes = bytes.len() as u64;

    let raw_labels: Vec<(u64, Vec<(String, String)>)> = serde_json::from_slice(labels_json)
        .map_err(|error| storage(format!("labels json: {error}")))?;
    let mut dictionary = SeriesDictionary::new();
    let mut by_id: BTreeMap<u64, Labels> = BTreeMap::new();
    for (id, pairs) in raw_labels {
        let labels =
            Labels::new(pairs).map_err(|error| storage(format!("part series {id}: {error}")))?;
        dictionary
            .intern(&labels)
            .map_err(|error| storage(format!("part series {id}: {error}")))?;
        by_id.insert(id, labels);
    }

    let mut series: BTreeMap<u64, Vec<Sample>> = BTreeMap::new();
    let file_id = meta.relative_path();
    let mut block_index = 0u64;
    for (series_id, offset) in &index {
        if *offset as usize >= footer_start {
            return Err(storage(format!(
                "series {series_id} block offset {offset} is outside the part body"
            )));
        }
        let samples = decode_block(
            bytes,
            *offset as usize,
            footer_start,
            meta.container_id,
            &file_id,
            block_index,
            cipher.as_deref(),
        )?;
        block_index += 1;
        series.insert(*series_id, samples);
    }

    let index_for_run = LabelIndex::from_dictionary(&dictionary)
        .map_err(|error| storage(format!("part label index: {error}")))?;
    let mut run = SortedRun::from_series(series, dictionary, meta.bytes, meta.flushed_lsn);
    run.index = index_for_run;
    Ok(Part {
        meta,
        run,
        path: None,
        index,
    })
}

#[allow(clippy::too_many_arguments)]
fn decode_block(
    bytes: &[u8],
    offset: usize,
    body_end: usize,
    container_id: uuid::Uuid,
    file_id: &str,
    block_index: u64,
    cipher: Option<&crate::part::crypto::PartCipher>,
) -> Result<Vec<Sample>, TimeseriesError> {
    let available = &bytes[offset..body_end];
    let (header, header_len) = BlockHeader::parse(available)
        .map_err(|error| storage(format!("block header at {offset}: {error}")))?;
    let payload_end = header_len + header.payload_len as usize;
    if payload_end > available.len() {
        return Err(storage(format!(
            "block at {offset} declares {} payload bytes, {} available",
            header.payload_len,
            available.len() - header_len
        )));
    }
    let stored = &available[header_len..payload_end];
    // The pipeline is `compress → encrypt`, so the stored bytes are opened
    // first and decompressed second (`021` FR-035).
    let decompressed_input = if header.is_encrypted() {
        let Some(encryption) = header.encryption.as_ref() else {
            return Err(storage(format!(
                "block at {offset} is flagged encrypted but carries no encryption header"
            )));
        };
        let cipher = cipher.ok_or_else(|| {
            storage(format!(
                "block at {offset} is encrypted; the container key is not loaded (key_version={})",
                encryption.key_version
            ))
        })?;
        cipher.open(
            encryption,
            stored,
            container_id.as_bytes(),
            file_id,
            block_index,
        )?
    } else {
        stored.to_vec()
    };
    let codec = Codec::from_id(header.codec.id())
        .ok_or_else(|| storage(format!("unknown codec id {}", header.codec.id())))?;
    let payload = decompress(codec, &decompressed_input, header.uncompressed_len as usize)
        .map_err(|error| storage(format!("block at {offset}: {error}")))?;
    if crc32(&payload) != header.crc32 {
        return Err(storage(format!(
            "block at {offset} checksum mismatch: corrupt part"
        )));
    }

    let mut cursor = 0usize;
    let column_count =
        u16::from_le_bytes(take(&payload, &mut cursor, 2)?.try_into().expect("2 bytes"));
    if column_count != 4 {
        return Err(storage(format!(
            "block at {offset} has {column_count} columns, expected 4"
        )));
    }
    let (timestamp_encoding, timestamps) = read_i64_column(&payload, &mut cursor, offset)?;
    if !matches!(timestamp_encoding, Encoding::Delta | Encoding::Delta1)
        || timestamp_encoding != header.encoding
    {
        return Err(storage(format!(
            "block at {offset} timestamp encoding {} disagrees with its header {}",
            timestamp_encoding.name(),
            header.encoding.name()
        )));
    }
    let (_, ordinals) = read_i64_column(&payload, &mut cursor, offset)?;
    let (_, expiries_i64) = read_i64_column(&payload, &mut cursor, offset)?;
    let (value_encoding, value_bytes) = read_column(&payload, &mut cursor, offset)?;
    if cursor != payload.len() {
        return Err(storage(format!(
            "block at {offset} has {} trailing bytes",
            payload.len() - cursor
        )));
    }

    let values = decode_values(value_encoding, value_bytes)?;
    if timestamps.len() != ordinals.len()
        || timestamps.len() != values.len()
        || timestamps.len() != expiries_i64.len()
    {
        return Err(storage(format!(
            "block at {offset} column lengths disagree: ts={} ordinal={} value={} expiry={}",
            timestamps.len(),
            ordinals.len(),
            values.len(),
            expiries_i64.len()
        )));
    }

    let mut samples = Vec::with_capacity(timestamps.len());
    for at in 0..timestamps.len() {
        let expires_at = if expiries_i64[at] == i64::MAX {
            None
        } else {
            Some(expiries_i64[at])
        };
        let mut sample =
            Sample::new(timestamps[at], values[at].0.clone()).with_ordinal(ordinals[at] as u64);
        sample.exemplar = values[at].1.clone().map(Box::new);
        sample.set_expires_at(expires_at);
        samples.push(sample);
    }
    samples.sort_by_key(|sample| sample.ts);
    Ok(samples)
}

fn read_column<'a>(
    payload: &'a [u8],
    cursor: &mut usize,
    offset: usize,
) -> Result<(Encoding, &'a [u8]), TimeseriesError> {
    let id = u16::from_le_bytes(take(payload, cursor, 2)?.try_into().expect("2 bytes"));
    let encoding = Encoding::from_id(id)
        .ok_or_else(|| storage(format!("block at {offset} names unknown encoding {id}")))?;
    let len = take_u32(payload, cursor)? as usize;
    Ok((encoding, take(payload, cursor, len)?))
}

fn read_i64_column(
    payload: &[u8],
    cursor: &mut usize,
    offset: usize,
) -> Result<(Encoding, Vec<i64>), TimeseriesError> {
    let (encoding, bytes) = read_column(payload, cursor, offset)?;
    let values = match encoding {
        Encoding::Delta => encoding::delta::decode(bytes),
        Encoding::Delta1 => encoding::delta1::decode(bytes),
        Encoding::Plain => encoding::plain::decode_i64(bytes),
        other => {
            return Err(storage(format!(
                "block at {offset}: {} is not an integer column encoding",
                other.name()
            )));
        }
    }
    .map_err(|error| storage(format!("block at {offset}: {error}")))?;
    Ok((encoding, values))
}

fn decode_values(
    encoding: Encoding,
    bytes: &[u8],
) -> Result<Vec<(SampleValue, Option<crate::model::sample::Exemplar>)>, TimeseriesError> {
    match encoding {
        Encoding::Gorilla => {
            let values = encoding::gorilla::decode_f64(bytes)
                .map_err(|error| storage(format!("gorilla values: {error}")))?;
            Ok(values
                .into_iter()
                .map(|value| (SampleValue::F64(value), None))
                .collect())
        }
        Encoding::Plain => {
            let mut cursor = 0usize;
            let mut values = Vec::new();
            while cursor < bytes.len() {
                let len = take_u32(bytes, &mut cursor)? as usize;
                let raw = take(bytes, &mut cursor, len)?;
                values.push(
                    crate::wal::decode_sample_value_with_exemplar(raw)
                        .map_err(|error| storage(format!("value column: {error}")))?,
                );
            }
            Ok(values)
        }
        other => Err(storage(format!(
            "value column encoding {} is not supported",
            other.name()
        ))),
    }
}

fn take<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    count: usize,
) -> Result<&'a [u8], TimeseriesError> {
    if *cursor + count > bytes.len() {
        return Err(storage(format!(
            "truncated at {}: need {count} bytes of {}",
            *cursor,
            bytes.len()
        )));
    }
    let slice = &bytes[*cursor..*cursor + count];
    *cursor += count;
    Ok(slice)
}

fn take_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, TimeseriesError> {
    Ok(u32::from_le_bytes(
        take(bytes, cursor, 4)?.try_into().expect("4 bytes"),
    ))
}

fn storage(detail: String) -> TimeseriesError {
    TimeseriesError::Storage { detail }
}

/// The absolute path a listed part resolves to under a container directory.
pub fn absolute_path(dir: &Path, relative: &str) -> PathBuf {
    dir.join(crate::part::PARTS_DIR).join(relative)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::part::writer::{PartId, PartWriterConfig, encode_part};

    fn part_bytes(value: SampleValue, with_expiry: bool) -> Vec<u8> {
        let mut dictionary = SeriesDictionary::new();
        let labels = Labels::new([
            ("__name__".to_string(), "m".to_string()),
            ("host".to_string(), "h".to_string()),
        ])
        .unwrap();
        let id = dictionary.intern(&labels).unwrap();
        let mut sample = Sample::new(1_000, value).with_ordinal(3);
        if with_expiry {
            sample = sample.with_expiry(5_000);
        }
        let mut series = BTreeMap::new();
        series.insert(id, vec![sample]);
        let run = SortedRun::from_series(series, dictionary, 0, 3);
        let (bytes, _) = encode_part(
            &run,
            &PartId {
                container_id: uuid::Uuid::nil(),
                partition_id: "epoch:0".into(),
                epoch: 0,
                interval_ms: 86_400_000,
                level: 0,
                seq: 1,
            },
            &PartWriterConfig::default(),
        )
        .unwrap();
        bytes
    }

    /// T132: a part carries its own label table and index, so a decoded part is
    /// complete on its own.
    #[test]
    fn t132_a_decoded_part_rebuilds_its_label_index_and_expiry() {
        let bytes = part_bytes(SampleValue::F64(1.5), true);
        let part = read_part_bytes(&bytes, None).unwrap();
        let (id, _) = part.index[0];
        let sample = &part.run.series[&id][0];
        assert_eq!(sample.expires_at(), Some(5_000));
        assert_eq!(sample.ordinal, 3);
        assert_eq!(part.run.labels.get(id).unwrap().metric_name(), Some("m"));
        assert!(
            part.run.index.postings_count() >= part.run.labels.len(),
            "the part rebuilds its own label index"
        );
        assert_eq!(part.block_offset(id), Some(0));
        assert_eq!(part.block_offset(id + 1), None);
    }

    /// T135 (FR-035; storage-layout §2): the associated data binds a block to
    /// `container_id ‖ file_id ‖ block_index`, so a block replayed in another
    /// container or at another offset fails authentication instead of decoding.
    #[test]
    fn t135_a_block_replayed_under_another_container_or_offset_is_refused() {
        use crate::part::crypto::PartCipher;
        use std::sync::Arc;

        let cipher = Arc::new(PartCipher::new([11u8; 32], 2));
        let container = uuid::Uuid::from_u128(0x0bad_c0de_0000_0001);
        let mut dictionary = SeriesDictionary::new();
        let first = dictionary
            .intern(&Labels::new([("__name__".into(), "a".into())]).unwrap())
            .unwrap();
        let second = dictionary
            .intern(&Labels::new([("__name__".into(), "b".into())]).unwrap())
            .unwrap();
        let mut series = BTreeMap::new();
        series.insert(first, vec![Sample::new(1_000, SampleValue::F64(1.0))]);
        series.insert(second, vec![Sample::new(2_000, SampleValue::F64(2.0))]);
        let run = SortedRun::from_series(series, dictionary, 0, 1);
        let part_id = PartId {
            container_id: container,
            partition_id: "epoch:0".into(),
            epoch: 0,
            interval_ms: 86_400_000,
            level: 0,
            seq: 1,
        };
        let (bytes, meta) = encode_part(
            &run,
            &part_id,
            &PartWriterConfig::default().with_cipher(Some(Arc::clone(&cipher))),
        )
        .unwrap();
        let file_id = meta.relative_path();
        let footer_len = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()) as usize;
        let body_end = bytes.len() - footer_len;
        let header_len = {
            let (header, consumed) = BlockHeader::parse(&bytes).unwrap();
            assert!(header.is_encrypted());
            consumed
        };
        let first_offset = header_len; // block 0 starts right after its own header
        let _ = first_offset;

        // Correct bound metadata: the first block decodes.
        let decoded = decode_block(
            &bytes,
            header_len_of(&bytes, 0),
            body_end,
            container,
            &file_id,
            0,
            Some(cipher.as_ref()),
        )
        .unwrap();
        assert_eq!(decoded.len(), 1);

        // Another container id (same file bytes): authentication fails.
        let other = uuid::Uuid::from_u128(0x0bad_c0de_0000_0002);
        let error = decode_block(
            &bytes,
            header_len_of(&bytes, 0),
            body_end,
            other,
            &file_id,
            0,
            Some(cipher.as_ref()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("aead_authentication_failed"));

        // The same block read as block index 1 (a replayed offset): fails.
        let error = decode_block(
            &bytes,
            header_len_of(&bytes, 0),
            body_end,
            container,
            &file_id,
            1,
            Some(cipher.as_ref()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("aead_authentication_failed"));
    }

    /// The first block of a just-encoded part starts at offset 0.
    fn header_len_of(bytes: &[u8], _index: u64) -> usize {
        let _ = bytes;
        0
    }

    /// T133: every value kind survives the tagged `plain` value column.
    #[test]
    fn a_plain_value_column_round_trips_every_kind() {
        for value in [
            SampleValue::I64(-9),
            SampleValue::Bool(true),
            SampleValue::string("text"),
            SampleValue::Stale,
            SampleValue::histogram_value(crate::model::sample::Histogram::new(2, 3.0)),
        ] {
            let bytes = part_bytes(value.clone(), false);
            let part = read_part_bytes(&bytes, None).unwrap();
            let id = part.index[0].0;
            assert_eq!(part.run.series[&id][0].value, value);
        }
    }

    /// A corrupted footer is a named refusal, not a silent empty part.
    #[test]
    fn a_corrupt_footer_is_refused() {
        let mut bytes = part_bytes(SampleValue::F64(1.0), false);
        let len = bytes.len();
        // Flip a byte of the stored footer checksum (immediately before the
        // trailing `footer_len`), so the recomputed checksum cannot match.
        bytes[len - 8] ^= 0xFF;
        let error = read_part_bytes(&bytes, None).unwrap_err();
        assert!(error.to_string().contains("storage_error"), "{error}");
    }

    /// The `LAST_BLOCK` flag is defined for the final block; a part with several
    /// blocks decodes them all.
    #[test]
    fn several_series_blocks_are_all_decoded() {
        let mut dictionary = SeriesDictionary::new();
        let mut series = BTreeMap::new();
        for (name, host, value) in [("a", "h1", 1.0), ("b", "h2", 2.0), ("c", "h3", 3.0)] {
            let labels = Labels::new([
                ("__name__".to_string(), name.to_string()),
                ("host".to_string(), host.to_string()),
            ])
            .unwrap();
            let id = dictionary.intern(&labels).unwrap();
            series.insert(id, vec![Sample::new(1_000, SampleValue::F64(value))]);
        }
        let run = SortedRun::from_series(series, dictionary, 0, 1);
        let (bytes, _) = encode_part(
            &run,
            &PartId {
                container_id: uuid::Uuid::nil(),
                partition_id: "epoch:0".into(),
                epoch: 0,
                interval_ms: 86_400_000,
                level: 0,
                seq: 1,
            },
            &PartWriterConfig::default(),
        )
        .unwrap();
        let part = read_part_bytes(&bytes, None).unwrap();
        assert_eq!(part.index.len(), 3);
        assert_eq!(part.run.samples(), 3);
        assert_eq!(part.meta.samples, 3);
        // Offsets strictly increase, so the index really is sparse and ordered.
        for pair in part.index.windows(2) {
            assert!(pair[0].1 < pair[1].1);
        }
    }
}
