//! MemTable to part: encode, compress, encrypt, store (`021` FR-035; T135).
//!
//! One `SSB1` block per series. The fixed pipeline is
//! `encode(per column) → assemble → compress(per block) → encrypt(per block) →
//! store`. [`PartWriterConfig::cipher`] owns the last step: a configured
//! container seals every block with the per-container AEAD key, and a cipherless
//! one stores cleartext blocks (`flags = 0`, no encryption header) at the same
//! seam (`021` T135).
//!
//! ## Block payload
//!
//! A block carries four columns, each prefixed by its **own** encoding id, so a
//! part may hold columns encoded with different encodings and a part may hold
//! blocks compressed with different codecs (`021` FR-042; T133):
//!
//! ```text
//! column_count u16 (= 4)
//! timestamps:  encoding_id u16 | len u32 | bytes   (delta / delta1)
//! ordinals:    encoding_id u16 | len u32 | bytes   (delta1)
//! expires_at:  encoding_id u16 | len u32 | bytes   (plain i64; i64::MAX = none)
//! values:      encoding_id u16 | len u32 | bytes   (gorilla f64 | plain tagged)
//! ```
//!
//! The `SSB1` header's single `encoding_id` is the timestamp column's encoding —
//! the documented representative — while the payload's column headers are the
//! authority for every column. The two delta ids never change meaning across a
//! codec/encoding switch (`021` FR-042).
//!
//! ## Footer
//!
//! ```text
//! meta_len u32 | meta json | labels_len u32 | labels json |
//! index_count u32 | (series_id u64, block_offset u64)* | crc32 u32 | footer_len u32
//! ```
//!
//! `crc32` covers `meta‖labels‖index`; `footer_len` is the whole footer length,
//! so the reader finds it from the last four bytes. The sparse `(series_id,
//! block_offset)` index is what makes a random read decode one block, not the
//! part (`021` FR-032; T132).

use std::path::{Path, PathBuf};

use spacestorage_codec::block::{BlockFlags, BlockHeader, crc32};
use spacestorage_codec::{Codec, Encoding, compress, encoding};
use uuid::Uuid;

use crate::error::TimeseriesError;
use crate::memtable::SortedRun;
use crate::model::sample::{Sample, SampleValue};
use crate::part::crypto::SharedPartCipher;
use crate::part::{FOOTER_MAGIC, PART_FORMAT_VERSION, PartMeta, PartState};

/// Per-block compression plus the two column encoding choices (`021` FR-041/
/// FR-042).
#[derive(Debug, Clone)]
pub struct PartWriterConfig {
    /// The codec applied to every block of this part.
    pub codec: Codec,
    /// The `zstd` level, `None` for the codec default (level-less codecs refuse
    /// a level at the codec crate boundary).
    pub level: Option<i32>,
    /// Timelines column encoding: `delta` (delta-of-delta) or `delta1`.
    pub timestamp_encoding: Encoding,
    /// Value column encoding: `gorilla` for an all-`f64` block, else `plain`.
    pub value_encoding: Encoding,
    /// The per-container AEAD key, when the container encrypts blocks
    /// (`021` T135/FR-035). `None` writes cleartext blocks under the same header
    /// shape. Never rendered: [`crate::part::crypto::PartCipher`] owns the bytes.
    pub cipher: Option<SharedPartCipher>,
}

impl Default for PartWriterConfig {
    fn default() -> Self {
        Self {
            codec: Codec::Zstd,
            level: None,
            timestamp_encoding: Encoding::Delta,
            value_encoding: Encoding::Gorilla,
            cipher: None,
        }
    }
}

impl PartWriterConfig {
    /// The configuration a container's options ask for (`021` FR-041/FR-042).
    pub fn from_options(options: &crate::model::options::TimeSeriesOptions) -> Self {
        let codec = Codec::parse(&options.compression.codec).unwrap_or(Codec::Zstd);
        let level = match codec {
            Codec::Zstd => Some(i32::from(options.compression.level)),
            _ => None,
        };
        let timestamp_encoding = options
            .encodings
            .get("ts")
            .and_then(|name| Encoding::parse(name))
            .filter(|encoding| matches!(encoding, Encoding::Delta | Encoding::Delta1))
            .unwrap_or(Encoding::Delta);
        let value_encoding = options
            .encodings
            .get("value")
            .and_then(|name| Encoding::parse(name))
            .filter(|encoding| matches!(encoding, Encoding::Gorilla | Encoding::Plain))
            .unwrap_or(Encoding::Gorilla);
        Self {
            codec,
            level,
            timestamp_encoding,
            value_encoding,
            cipher: None,
        }
    }

    /// Seal every block of this part with `cipher` (`021` T135).
    pub fn with_cipher(mut self, cipher: Option<SharedPartCipher>) -> Self {
        self.cipher = cipher;
        self
    }
}

/// Identity fields a writer needs; the rest of [`PartMeta`] is computed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartId {
    /// The container this part belongs to; half of the AEAD associated data.
    pub container_id: Uuid,
    pub partition_id: String,
    pub epoch: i64,
    pub interval_ms: i64,
    pub level: u8,
    pub seq: u64,
}

impl PartId {
    /// The part's file name relative to `ts/`; the other half of the associated
    /// data, and the name the footer records.
    pub fn relative_path(&self) -> String {
        format!("{}/{}-{}.part", self.partition_id, self.level, self.seq)
    }
}

/// Encode one part and write it durably, returning its completed metadata.
///
/// `path` is the final file; the bytes are written to `path.tmp`, fsynced and
/// renamed, so a reader never observes a half-written part (`021` T126).
pub fn write_part(
    path: &Path,
    run: &SortedRun,
    id: &PartId,
    config: &PartWriterConfig,
) -> Result<PartMeta, TimeseriesError> {
    let (bytes, meta) = encode_part(run, id, config)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(crate::part::storage_error)?;
    }
    let tmp = tmp_path(path);
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp).map_err(crate::part::storage_error)?;
        file.write_all(&bytes).map_err(crate::part::storage_error)?;
        file.sync_all().map_err(crate::part::storage_error)?;
    }
    std::fs::rename(&tmp, path).map_err(crate::part::storage_error)?;
    // The directory entry of the rename is what makes the part discoverable
    // after a crash, so it is fsynced too.
    if let Some(parent) = path.parent() {
        crate::part::sync_dir(parent)?;
    }
    Ok(meta)
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Encode one part into bytes plus its metadata (`021` T135).
pub fn encode_part(
    run: &SortedRun,
    id: &PartId,
    config: &PartWriterConfig,
) -> Result<(Vec<u8>, PartMeta), TimeseriesError> {
    let mut out = Vec::new();
    let mut index: Vec<(u64, u64)> = Vec::new();
    let mut used_encodings: Vec<u16> = Vec::new();
    let mut used_codecs: Vec<u16> = Vec::new();
    let mut samples = 0u64;
    let mut series_min = u64::MAX;
    let mut series_max = 0u64;
    let file_id = id.relative_path();
    let mut block_index = 0u64;

    for (series_id, series_samples) in &run.series {
        if series_samples.is_empty() {
            continue;
        }
        let offset = out.len() as u64;
        let (mut block, encodings_used) = encode_block(
            series_samples,
            config,
            id.container_id,
            &file_id,
            block_index,
        )?;
        block_index += 1;
        out.append(&mut block);
        index.push((*series_id, offset));
        samples += series_samples.len() as u64;
        series_min = series_min.min(*series_id);
        series_max = series_max.max(*series_id);
        used_encodings.extend(encodings_used);
        used_codecs.push(config.codec.id());
    }

    if series_min == u64::MAX {
        series_min = 0;
    }
    let min_ts = run.min_ts;
    let max_ts = run.max_ts;

    let labels = encode_labels(&run.labels);
    let mut meta = PartMeta {
        container_id: id.container_id,
        partition_id: id.partition_id.clone(),
        epoch: id.epoch,
        interval_ms: id.interval_ms,
        level: id.level,
        seq: id.seq,
        min_ts,
        max_ts,
        series_min,
        series_max,
        samples,
        flushed_lsn: run.flushed_lsn,
        bytes: 0,
        codecs: {
            used_codecs.sort_unstable();
            used_codecs.dedup();
            used_codecs
        },
        encodings: {
            used_encodings.sort_unstable();
            used_encodings.dedup();
            used_encodings
        },
        checksum: 0,
        state: PartState::Durable,
    };

    let footer = build_footer(&mut meta, &labels, &index)?;
    out.extend_from_slice(&footer);
    let bytes = out.len() as u64;
    meta.bytes = bytes;
    // The footer carries `bytes = 0` (the file length is not known while it is
    // being built), so the metadata returned to the caller is the authority and
    // the reader recomputes the on-disk length instead of trusting the footer.
    Ok((out, meta))
}

/// Encode one series block; returns the bytes and the encodings it used.
fn encode_block(
    samples: &[Sample],
    config: &PartWriterConfig,
    container_id: Uuid,
    file_id: &str,
    block_index: u64,
) -> Result<(Vec<u8>, Vec<u16>), TimeseriesError> {
    let timestamps: Vec<i64> = samples.iter().map(|sample| sample.ts).collect();
    let ordinals: Vec<i64> = samples.iter().map(|sample| sample.ordinal as i64).collect();
    let expiries: Vec<i64> = samples
        .iter()
        .map(|sample| sample.expires_at().unwrap_or(i64::MAX))
        .collect();

    let timestamp_encoding = config.timestamp_encoding;
    let timestamp_bytes = match timestamp_encoding {
        Encoding::Delta1 => encoding::delta1::encode(&timestamps),
        // `delta` is the frozen `003` delta-of-delta id; everything else is a
        // programming error, not a runtime choice.
        _ => encoding::delta::encode(&timestamps),
    };

    let all_float = samples
        .iter()
        .all(|sample| matches!(sample.value, SampleValue::F64(_)) && sample.exemplar.is_none());
    let value_encoding = if all_float && config.value_encoding == Encoding::Gorilla {
        Encoding::Gorilla
    } else {
        Encoding::Plain
    };
    let value_bytes = match value_encoding {
        Encoding::Gorilla => {
            let values: Vec<f64> = samples
                .iter()
                .map(|sample| match sample.value {
                    SampleValue::F64(value) => value,
                    _ => 0.0,
                })
                .collect();
            encoding::gorilla::encode_f64(&values)
        }
        _ => {
            let mut out = Vec::new();
            for sample in samples {
                let encoded = crate::wal::encode_sample_value_with_exemplar(
                    &sample.value,
                    sample.exemplar.as_deref(),
                );
                out.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
                out.extend_from_slice(&encoded);
            }
            out
        }
    };

    let mut payload = Vec::new();
    payload.extend_from_slice(&4u16.to_le_bytes());
    push_column(&mut payload, timestamp_encoding, &timestamp_bytes);
    push_column(
        &mut payload,
        Encoding::Delta1,
        &encoding::delta1::encode(&ordinals),
    );
    push_column(
        &mut payload,
        Encoding::Plain,
        &encoding::plain::encode_i64(&expiries),
    );
    push_column(&mut payload, value_encoding, &value_bytes);

    let mut header = BlockHeader::new(
        timestamp_encoding,
        config.codec,
        payload.len() as u32,
        &payload,
        BlockFlags::NONE,
    );
    let compressed = compress(config.codec, config.level, &payload)
        .map_err(|error| storage(format!("compress block: {error}")))?;
    // `BlockHeader::new` checksums the pre-compression payload; the stored
    // payload is the compressed one. Encryption is the last pipeline step, so
    // the checksum still covers the bytes before sealing.
    header.payload_len = compressed.len() as u32;
    header.crc32 = crc32(&payload);
    let stored = match &config.cipher {
        None => compressed,
        Some(cipher) => {
            let (encryption, sealed) =
                cipher.seal(&compressed, container_id.as_bytes(), file_id, block_index)?;
            header = header.with_encryption(encryption);
            header.payload_len = sealed.len() as u32;
            sealed
        }
    };
    let mut block = header.assemble();
    block.extend_from_slice(&stored);

    Ok((
        block,
        vec![
            timestamp_encoding.id(),
            Encoding::Delta1.id(),
            value_encoding.id(),
        ],
    ))
}

fn push_column(out: &mut Vec<u8>, encoding: Encoding, bytes: &[u8]) {
    out.extend_from_slice(&encoding.id().to_le_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// The label table a part carries, so its index is reproducible from the part.
fn encode_labels(
    dictionary: &crate::series_id::SeriesDictionary,
) -> Vec<(u64, Vec<(String, String)>)> {
    dictionary
        .iter()
        .map(|(id, labels)| {
            (
                id,
                labels
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
            )
        })
        .collect()
}

fn build_footer(
    meta: &mut PartMeta,
    labels: &[(u64, Vec<(String, String)>)],
    index: &[(u64, u64)],
) -> Result<Vec<u8>, TimeseriesError> {
    let labels_json =
        serde_json::to_vec(labels).map_err(|error| storage(format!("labels json: {error}")))?;
    let mut index_bytes = Vec::with_capacity(4 + index.len() * 16);
    index_bytes.extend_from_slice(&(index.len() as u32).to_le_bytes());
    for (series_id, offset) in index {
        index_bytes.extend_from_slice(&series_id.to_le_bytes());
        index_bytes.extend_from_slice(&offset.to_le_bytes());
    }

    // The checksum covers the metadata with `checksum = 0`, the labels and the
    // index — so it is independent of itself.
    meta.checksum = 0;
    let meta_json =
        serde_json::to_vec(meta).map_err(|error| storage(format!("meta json: {error}")))?;
    let mut body = Vec::new();
    body.extend_from_slice(&meta_json);
    body.extend_from_slice(&labels_json);
    body.extend_from_slice(&index_bytes);
    let checksum = crc32(&body);
    meta.checksum = checksum;
    let meta_json =
        serde_json::to_vec(meta).map_err(|error| storage(format!("meta json: {error}")))?;

    let mut footer = Vec::new();
    footer.extend_from_slice(FOOTER_MAGIC);
    footer.extend_from_slice(&PART_FORMAT_VERSION.to_le_bytes());
    footer.extend_from_slice(&(meta_json.len() as u32).to_le_bytes());
    footer.extend_from_slice(&meta_json);
    footer.extend_from_slice(&(labels_json.len() as u32).to_le_bytes());
    footer.extend_from_slice(&labels_json);
    footer.extend_from_slice(&index_bytes);
    footer.extend_from_slice(&checksum.to_le_bytes());
    // `footer_len` includes its own four bytes so the reader can slice backwards.
    let footer_len = (footer.len() + 4) as u32;
    footer.extend_from_slice(&footer_len.to_le_bytes());
    Ok(footer)
}

fn storage(detail: String) -> TimeseriesError {
    TimeseriesError::Storage { detail }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::model::options::DedupRule;
    use crate::model::series::Labels;
    use crate::part::reader::read_part_bytes;

    fn labels(name: &str, host: &str) -> Labels {
        Labels::new([
            ("__name__".to_string(), name.to_string()),
            ("host".to_string(), host.to_string()),
        ])
        .unwrap()
    }

    fn run() -> SortedRun {
        let mut dictionary = crate::series_id::SeriesDictionary::new();
        let id = dictionary.intern(&labels("cpu", "h1")).unwrap();
        let mut series = BTreeMap::new();
        series.insert(
            id,
            vec![
                Sample::new(1_000, SampleValue::F64(1.0)),
                Sample::new(2_000, SampleValue::F64(2.0)),
                Sample::new(3_000, SampleValue::F64(3.0)),
            ],
        );
        SortedRun::from_series(series, dictionary, 0, 1)
    }

    fn id() -> PartId {
        PartId {
            container_id: uuid::Uuid::nil(),
            partition_id: "epoch:0".into(),
            epoch: 0,
            interval_ms: 86_400_000,
            level: 0,
            seq: 1,
        }
    }

    /// T132: `decode(encode(x)) == x` over a full part round-trip, including the
    /// sparse `(series_id, block_offset)` index.
    #[test]
    fn t132_a_part_round_trips_through_the_family() {
        let run = run();
        let (bytes, meta) = encode_part(&run, &id(), &PartWriterConfig::default()).unwrap();
        let decoded = read_part_bytes(&bytes, None).unwrap();
        assert_eq!(decoded.run.series, run.series);
        assert_eq!(decoded.meta.samples, 3);
        assert_eq!(decoded.meta.series_min, decoded.meta.series_max);
        assert_eq!(decoded.meta.bytes, bytes.len() as u64);
        assert_eq!(decoded.index.len(), 1, "one sparse index entry per series");
        assert_eq!(decoded.index[0].1, 0, "the first block starts at offset 0");
        assert_eq!(decoded.meta.codecs, vec![Codec::Zstd.id()]);
        assert!(decoded.meta.encodings.contains(&Encoding::Delta.id()));
        assert!(decoded.meta.encodings.contains(&Encoding::Gorilla.id()));
        assert_ne!(decoded.meta.checksum, 0);
        // The label table is carried by the part.
        assert_eq!(
            decoded.run.labels.get(decoded.index[0].0).unwrap(),
            &labels("cpu", "h1")
        );
        assert_eq!(decoded.run.flushed_lsn, 1);
        let _ = DedupRule::LastWriteWins;
    }

    /// T133: a part written with `zstd + delta` stays readable after the
    /// container switches to `lz4 + delta1` (and the reverse), and one part may
    /// hold several codecs and several encodings.
    #[test]
    fn t133_a_part_stays_readable_across_an_encoding_and_codec_switch() {
        let run = run();
        let zstd_delta = PartWriterConfig {
            codec: Codec::Zstd,
            level: None,
            timestamp_encoding: Encoding::Delta,
            value_encoding: Encoding::Gorilla,
            cipher: None,
        };
        let lz4_delta1 = PartWriterConfig {
            codec: Codec::Lz4,
            level: None,
            timestamp_encoding: Encoding::Delta1,
            value_encoding: Encoding::Gorilla,
            cipher: None,
        };

        let (old_bytes, old_meta) = encode_part(&run, &id(), &zstd_delta).unwrap();
        let (new_bytes, new_meta) = encode_part(&run, &id(), &lz4_delta1).unwrap();
        let old = read_part_bytes(&old_bytes, None).unwrap();
        let new = read_part_bytes(&new_bytes, None).unwrap();
        assert_eq!(old.run.series, run.series);
        assert_eq!(new.run.series, run.series);
        assert_eq!(old.meta.codecs, vec![Codec::Zstd.id()]);
        assert_eq!(new.meta.codecs, vec![Codec::Lz4.id()]);
        assert!(old.meta.encodings.contains(&Encoding::Delta.id()));
        assert!(new.meta.encodings.contains(&Encoding::Delta1.id()));
        // `delta1` is also the ordinal column's encoding, so the decisive
        // difference is that the old part used the `delta` id and the new one
        // does not.
        assert!(!new.meta.encodings.contains(&Encoding::Delta.id()));
        // The frozen ids keep their meaning: `delta` is 1 and `delta1` is 2
        // regardless of which codec is beside them.
        assert_eq!(Encoding::Delta.id(), 1);
        assert_eq!(Encoding::Delta1.id(), 2);
    }

    /// A part holding several value kinds reports every codec and encoding it
    /// actually used.
    #[test]
    fn a_mixed_value_part_records_every_encoding() {
        let mut dictionary = crate::series_id::SeriesDictionary::new();
        let id = dictionary.intern(&labels("m", "h1")).unwrap();
        let mut series = BTreeMap::new();
        series.insert(
            id,
            vec![
                Sample::new(1_000, SampleValue::F64(1.0)),
                Sample::new(2_000, SampleValue::string("text")),
            ],
        );
        let run = SortedRun::from_series(series, dictionary, 0, 1);
        let (bytes, _) = encode_part(&run, &id_then(), &PartWriterConfig::default()).unwrap();
        let decoded = read_part_bytes(&bytes, None).unwrap();
        assert_eq!(decoded.run.series, run.series);
        assert!(decoded.meta.encodings.contains(&Encoding::Plain.id()));
    }

    /// T135 (FR-035; storage-layout §2): the pipeline seals every block, the
    /// part round-trips through the cipher, a missing key is a named refusal and
    /// a wrong key fails authentication.
    #[test]
    fn t135_an_encrypted_part_round_trips_and_a_wrong_key_is_refused() {
        use crate::part::crypto::PartCipher;
        use crate::part::reader::read_part_bytes_with_cipher;
        use std::sync::Arc;

        let run = run();
        let cipher = Arc::new(PartCipher::new([3u8; 32], 7));
        let config = PartWriterConfig::default().with_cipher(Some(Arc::clone(&cipher)));
        let container = uuid::Uuid::from_u128(0x1234_5678_9abc_def0);
        let part_id = PartId {
            container_id: container,
            partition_id: "epoch:0".into(),
            epoch: 0,
            interval_ms: 86_400_000,
            level: 0,
            seq: 1,
        };
        let (bytes, meta) = encode_part(&run, &part_id, &config).unwrap();
        assert_eq!(meta.container_id, container);

        // The stored block carries the encryption header, and it names only the
        // algorithm and the key version — never key material.
        use spacestorage_codec::block::BlockHeader;
        let (header, _) = BlockHeader::parse(&bytes).unwrap();
        assert!(header.is_encrypted());
        let encryption = header.encryption.expect("encryption header");
        assert_eq!(
            encryption.algorithm_id,
            spacestorage_crypto::aead::ALGORITHM_AES_256_GCM
        );
        assert_eq!(encryption.key_version, 7);

        // Same cipher: exact round-trip.
        let decoded = read_part_bytes_with_cipher(&bytes, None, Some(Arc::clone(&cipher))).unwrap();
        assert_eq!(decoded.run.series, run.series);

        // No key: a named refusal, never a silently empty part.
        let missing = read_part_bytes_with_cipher(&bytes, None, None).unwrap_err();
        assert!(missing.to_string().contains("is encrypted"));
        assert!(missing.to_string().contains("key_version=7"));

        // Another key: authentication failure, not a decode of garbage.
        let wrong = Arc::new(PartCipher::new([4u8; 32], 7));
        let refused = read_part_bytes_with_cipher(&bytes, None, Some(wrong)).unwrap_err();
        assert!(refused.to_string().contains("aead_authentication_failed"));
    }

    fn id_then() -> PartId {
        PartId {
            container_id: uuid::Uuid::nil(),
            partition_id: "epoch:1".into(),
            epoch: 1,
            interval_ms: 86_400_000,
            level: 0,
            seq: 1,
        }
    }
}
