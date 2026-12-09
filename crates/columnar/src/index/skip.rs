//! Data-skipping indexes (`025` W5 T199, `FR-CH-083`).
//!
//! An index is declared on the table (`CREATE INDEX … TYPE … GRANULARITY n`),
//! built into the part's `.sidx` sidecar while the part is written, and
//! **consulted** by the scan's granule prune. The read path refuses to declare a
//! type it does not consult: there is no stored-but-ignored index.
//!
//! The sidecar is part metadata, written and fsynced next to the part before the
//! part is published. A part without a sidecar (an older part, or one written by
//! a path that does not build indexes) simply contributes no index entry, so the
//! prune falls back to the min/max summary and never prunes on a missing file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

/// Sidecar suffix appended to the part file name.
pub const SKIP_INDEX_SUFFIX: &str = ".sidx";
/// Sidecar magic.
pub const SKIP_INDEX_MAGIC: [u8; 4] = *b"CLX1";
/// Sidecar format version.
pub const SKIP_INDEX_VERSION: u16 = 2;
/// Legacy cleartext sidecar version, still readable (`025` W7 `T219`).
pub const SKIP_INDEX_VERSION_LEGACY: u16 = 1;
/// Sidecar body is cleartext (v2, unencrypted table).
const SIDECAR_CLEARTEXT: u8 = 0;
/// Sidecar body is AEAD-sealed with the table key (v2, encrypted table).
const SIDECAR_SEALED: u8 = 1;

/// The index types the read path consults. A name outside this set is refused at
/// `CREATE INDEX` by name — it is never stored and silently ignored.
#[derive(Debug, Clone, PartialEq)]
pub enum SkipKind {
    /// Per-granule minimum and maximum of the encoded key.
    MinMax,
    /// Per-granule set of the encoded key values, bounded by `max_rows`.
    Set { max_rows: u32 },
    /// Per-granule bloom filter over the encoded key value. The declared
    /// argument is the false-positive probability in parts per million, so
    /// `bloom_filter(0.01)` is stored as `10_000` and rendered back verbatim.
    BloomFilter { fp_ppm: u32 },
    /// Per-granule bloom filter over the tokens of a string value.
    TokenBf { bits: u32, hashes: u8 },
    /// Per-granule bloom filter over the n-grams of a string value.
    NgramBf { ngram: u8, bits: u32, hashes: u8 },
}

impl SkipKind {
    /// The canonical SQL spelling recorded on the descriptor.
    pub fn sql(&self) -> String {
        match self {
            Self::MinMax => "minmax".to_string(),
            Self::Set { max_rows } => format!("set({max_rows})"),
            Self::BloomFilter { fp_ppm } => {
                format!("bloom_filter({})", f64::from(*fp_ppm) / 1_000_000.0)
            }
            Self::TokenBf { bits, hashes } => format!("tokenbf_v1({bits}, {hashes}, 0)"),
            Self::NgramBf { ngram, bits, hashes } => {
                format!("ngrambf_v1({ngram}, {bits}, {hashes}, 0)")
            }
        }
    }

    /// The bloom filter size in bits that satisfies the declared rate for a
    /// granule of `expected` values.
    fn bloom_bits(&self, expected: usize) -> u32 {
        match self {
            Self::BloomFilter { fp_ppm } => bloom_bits_for(*fp_ppm, expected),
            Self::TokenBf { bits, .. } | Self::NgramBf { bits, .. } => *bits,
            _ => 64,
        }
    }

    /// Parse a declared type. A type this build does not consult is a `48`
    /// naming the type, never a silent `minmax` substitution.
    pub fn parse(text: &str) -> Result<Self, ColumnarError> {
        let text = text.trim();
        let (name, args) = match text.find('(') {
            Some(open) => {
                let close = text.rfind(')').ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "index_type",
                        format!("index type {text} has an unterminated argument list"),
                    )
                })?;
                if close <= open {
                    return Err(ColumnarError::bad_argument(
                        "index_type",
                        format!("index type {text} has an empty argument list"),
                    ));
                }
                (&text[..open], text[open + 1..close].to_string())
            }
            None => (text, String::new()),
        };
        let name = name.trim().to_ascii_lowercase();
        let args = || -> Result<Vec<f64>, ColumnarError> {
            if args.trim().is_empty() {
                return Ok(Vec::new());
            }
            args.split(',')
                .map(|arg| {
                    arg.trim().parse::<f64>().map_err(|_| {
                        ColumnarError::bad_argument(
                            "index_type",
                            format!("index type {text} has a non-numeric argument"),
                        )
                    })
                })
                .collect()
        };
        match name.as_str() {
            "minmax" => {
                if !args()?.is_empty() {
                    return Err(ColumnarError::bad_argument(
                        "index_type",
                        "minmax takes no arguments".to_string(),
                    ));
                }
                Ok(Self::MinMax)
            }
            "set" => {
                let args = args()?;
                if args.len() != 1 {
                    return Err(ColumnarError::bad_argument(
                        "index_type",
                        "set(N) requires exactly one argument".to_string(),
                    ));
                }
                let max_rows = u32::try_from(args[0].max(0.0) as u64).map_err(|_| {
                    ColumnarError::bad_argument("index_type", "set(N) is out of range")
                })?;
                if max_rows == 0 {
                    return Err(ColumnarError::bad_argument(
                        "index_type",
                        "set(N) requires N > 0".to_string(),
                    ));
                }
                Ok(Self::Set { max_rows })
            }
            "bloom_filter" => {
                let args = args()?;
                if args.len() != 1 {
                    return Err(ColumnarError::bad_argument(
                        "index_type",
                        "bloom_filter(p) requires exactly one argument".to_string(),
                    ));
                }
                // `bloom_filter(0.01)` is the false-positive *probability*; keep
                // it verbatim in parts per million so the definition round-trips.
                let rate = args[0];
                if !(rate > 0.0 && rate < 1.0) {
                    return Err(ColumnarError::bad_argument(
                        "index_type",
                        "bloom_filter(p) requires 0 < p < 1".to_string(),
                    ));
                }
                let fp_ppm = (rate * 1_000_000.0).round().clamp(1.0, 999_999.0) as u32;
                Ok(Self::BloomFilter { fp_ppm })
            }
            "tokenbf_v1" => {
                let args = args()?;
                if args.len() != 3 {
                    return Err(ColumnarError::bad_argument(
                        "index_type",
                        "tokenbf_v1(size, hashes, seed) requires three arguments".to_string(),
                    ));
                }
                let bits = (args[0].max(1.0) as u64).min(u64::from(u32::MAX)).max(8) as u32;
                Ok(Self::TokenBf {
                    bits,
                    hashes: (args[1].round() as i64).clamp(1, 16) as u8,
                })
            }
            "ngrambf_v1" => {
                let args = args()?;
                if args.len() != 4 {
                    return Err(ColumnarError::bad_argument(
                        "index_type",
                        "ngrambf_v1(n, size, hashes, seed) requires four arguments".to_string(),
                    ));
                }
                let ngram = (args[0].round() as i64).clamp(2, 8) as u8;
                let bits = (args[1].max(1.0) as u64).min(u64::from(u32::MAX)).max(8) as u32;
                Ok(Self::NgramBf {
                    ngram,
                    bits,
                    hashes: (args[2].round() as i64).clamp(1, 16) as u8,
                })
            }
            other => Err(ColumnarError::not_implemented(
                "index_type",
                format!(
                    "index type {other} is not consulted by the read path; refusing instead of storing an unused index"
                ),
            )),
        }
    }

}

/// A bloom filter size in bits for a declared false-positive probability in
/// parts per million, sized for `expected` values and capped so a pathological
/// declaration cannot allocate unbounded memory.
fn bloom_bits_for(fp_ppm: u32, expected: usize) -> u32 {
    let bits = expected * 1_000_000 / usize::try_from(fp_ppm.max(1)).unwrap_or(1);
    bits.clamp(64, 1 << 20) as u32
}

/// One declared index: its name, the column ordinal it indexes, and the type.
#[derive(Debug, Clone, PartialEq)]
pub struct SkipIndexSpec {
    pub name: String,
    pub column: u16,
    pub kind: SkipKind,
    /// The index entry covers this many part granules.
    pub granularity: u32,
}

impl SkipIndexSpec {
    /// The canonical definition stored on the descriptor:
    /// `<column> TYPE <type-sql> GRANULARITY <n>`.
    pub fn definition(&self) -> String {
        format!(
            "{} TYPE {} GRANULARITY {}",
            self.column,
            self.kind.sql(),
            self.granularity
        )
    }

    /// Parse one stored definition. `column` is resolved by the caller because
    /// the definition stores the ordinal that was validated at `CREATE INDEX`.
    pub fn parse(name: &str, definition: &str) -> Result<Self, ColumnarError> {
        let definition = definition.trim();
        let (column, rest) = definition.split_once(" TYPE ").ok_or_else(|| {
            ColumnarError::bad_argument(
                "index_definition",
                format!("index {name} has no TYPE clause"),
            )
        })?;
        let column: u16 = column.trim().parse().map_err(|_| {
            ColumnarError::bad_argument(
                "index_definition",
                format!("index {name} has an unknown column reference"),
            )
        })?;
        let (kind, granularity) = rest.rsplit_once(" GRANULARITY ").ok_or_else(|| {
            ColumnarError::bad_argument(
                "index_definition",
                format!("index {name} has no GRANULARITY clause"),
            )
        })?;
        let granularity: u32 = granularity.trim().parse().map_err(|_| {
            ColumnarError::bad_argument(
                "index_definition",
                format!("index {name} has an invalid GRANULARITY"),
            )
        })?;
        if granularity == 0 {
            return Err(ColumnarError::bad_argument(
                "index_definition",
                format!("index {name} requires GRANULARITY >= 1"),
            ));
        }
        Ok(Self {
            name: name.to_string(),
            column,
            kind: SkipKind::parse(kind)?,
            granularity,
        })
    }
}

/// Every index the descriptor declares, in declared order.
pub fn specs(info: &ColumnarTableInfo) -> Result<Vec<SkipIndexSpec>, ColumnarError> {
    info.skip_indexes()
        .into_iter()
        .map(|(name, definition)| SkipIndexSpec::parse(&name, &definition))
        .collect()
}

/// One index entry: the granules `[start, start + granularity)` and the data the
/// prune probes. `data` is type-tagged by the owning spec.
#[derive(Debug, Clone, PartialEq)]
pub struct SkipIndexEntry {
    pub index: String,
    pub column: u16,
    pub start: u32,
    pub granularity: u32,
    pub data: SkipIndexData,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SkipIndexData {
    MinMax {
        min: Option<Vec<u8>>,
        max: Option<Vec<u8>>,
    },
    Set(Vec<Vec<u8>>),
    Bloom(Bloom),
}

/// A deterministic bloom filter over encoded values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bloom {
    pub bits: u32,
    pub hashes: u8,
    pub words: Vec<u64>,
}

impl Bloom {
    fn new(bits: u32, hashes: u8) -> Self {
        let words = (bits as usize).div_ceil(64).max(1);
        Self {
            bits: (words * 64) as u32,
            hashes: hashes.max(1),
            words: vec![0; words],
        }
    }

    fn insert(&mut self, value: &[u8]) {
        let base = fnv1a(value);
        for index in 0..self.hashes {
            let hash = mix(base, index);
            let bit = (hash % u64::from(self.bits)) as usize;
            self.words[bit / 64] |= 1u64 << (bit % 64);
        }
    }

    /// `true` when every probe bit is set, i.e. the value *may* be present. A
    /// `false` is a proof of absence and the only reason to prune.
    pub fn may_contain(&self, value: &[u8]) -> bool {
        if self.words.is_empty() {
            return true;
        }
        let base = fnv1a(value);
        for index in 0..self.hashes {
            let hash = mix(base, index);
            let bit = (hash % u64::from(self.bits)) as usize;
            if self.words[bit / 64] & (1u64 << (bit % 64)) == 0 {
                return false;
            }
        }
        true
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn mix(base: u64, round: u8) -> u64 {
    let mut value = base ^ (u64::from(round).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 33;
    value
}

/// Split a string into the tokens `tokenbf_v1` indexes: maximal runs of ASCII
/// alphanumerics.
pub fn tokens(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            current.push(character);
        } else if !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// The n-grams of a string value.
pub fn ngrams(value: &str, n: u8) -> Vec<String> {
    let characters: Vec<char> = value.chars().collect();
    let n = n as usize;
    if n == 0 || characters.len() < n {
        return Vec::new();
    }
    characters
        .windows(n)
        .map(|window| window.iter().collect())
        .collect()
}

/// Build one granule group's entries for one spec. `values` are the group's
/// values of `spec.column`; a group with no values produces a filter that cannot
/// prune (`may_contain` is always true), never a false absence.
pub fn build_entry(
    spec: &SkipIndexSpec,
    domain: &ValueDomain,
    start: u32,
    values: &[LiteralValue],
) -> SkipIndexEntry {
    let data = match &spec.kind {
        SkipKind::MinMax => {
            let mut min: Option<Vec<u8>> = None;
            let mut max: Option<Vec<u8>> = None;
            for value in values {
                let Some(encoded) =
                    spacestorage_query::columnar_ir::encode_key(domain.clone(), value)
                else {
                    return SkipIndexEntry {
                        index: spec.name.clone(),
                        column: spec.column,
                        start,
                        granularity: spec.granularity,
                        data: SkipIndexData::MinMax {
                            min: None,
                            max: None,
                        },
                    };
                };
                min = Some(match min {
                    Some(current) if current <= encoded => current,
                    _ => encoded.clone(),
                });
                max = Some(match max {
                    Some(current) if current >= encoded => current,
                    _ => encoded,
                });
            }
            SkipIndexData::MinMax { min, max }
        }
        SkipKind::Set { max_rows } => {
            let mut set: Vec<Vec<u8>> = Vec::new();
            for value in values {
                let Some(encoded) =
                    spacestorage_query::columnar_ir::encode_key(domain.clone(), value)
                else {
                    continue;
                };
                if !set.contains(&encoded) {
                    set.push(encoded);
                }
                // The declared bound is a build limit: an over-bound granule
                // stores nothing, so the prune cannot use a truncated set.
                if set.len() > *max_rows as usize {
                    return SkipIndexEntry {
                        index: spec.name.clone(),
                        column: spec.column,
                        start,
                        granularity: spec.granularity,
                        data: SkipIndexData::Set(Vec::new()),
                    };
                }
            }
            SkipIndexData::Set(set)
        }
        SkipKind::BloomFilter { .. } => {
            let mut bloom = Bloom::new(spec.kind.bloom_bits(values.len().max(1)), 4);
            for value in values {
                if let Some(encoded) =
                    spacestorage_query::columnar_ir::encode_key(domain.clone(), value)
                {
                    bloom.insert(&encoded);
                }
            }
            SkipIndexData::Bloom(bloom)
        }
        SkipKind::TokenBf { bits, hashes } => {
            let mut bloom = Bloom::new(*bits, *hashes);
            for value in values {
                if let Some(text) = as_text(value) {
                    for token in tokens(&text) {
                        bloom.insert(token.as_bytes());
                    }
                }
            }
            SkipIndexData::Bloom(bloom)
        }
        SkipKind::NgramBf {
            ngram,
            bits,
            hashes,
        } => {
            let mut bloom = Bloom::new(*bits, *hashes);
            for value in values {
                if let Some(text) = as_text(value) {
                    for gram in ngrams(&text, *ngram) {
                        bloom.insert(gram.as_bytes());
                    }
                }
            }
            SkipIndexData::Bloom(bloom)
        }
    };
    SkipIndexEntry {
        index: spec.name.clone(),
        column: spec.column,
        start,
        granularity: spec.granularity,
        data,
    }
}

fn as_text(value: &LiteralValue) -> Option<String> {
    match value {
        LiteralValue::String(value) => Some(value.clone()),
        _ => None,
    }
}

/// The text a string-valued probe encodes, as stored by
/// [`spacestorage_query::columnar_ir::encode_key`] for `Utf8`/`Bytes`: `\0` is
/// escaped as `\0\xff` and the value ends with `\0\0`. Token and n-gram indexes
/// are built from the text value, so the probe must be decoded back to text
/// before splitting; leaving the terminator in would add grams that were never
/// indexed and prune a present value.
fn encoded_text(probe: &[u8]) -> String {
    let mut out = Vec::with_capacity(probe.len());
    let mut index = 0usize;
    while index < probe.len() {
        let byte = probe[index];
        if byte == 0 {
            if probe.get(index + 1) == Some(&0xff) {
                out.push(0);
                index += 2;
                continue;
            }
            break;
        }
        out.push(byte);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `true` when the entry proves the granule cannot contain `value` (an equality
/// predicate on `column`). Every other case is `false`: read the granule.
pub fn entry_prunes(entry: &SkipIndexEntry, kind: &SkipKind, probe: &[u8]) -> bool {
    match (&entry.data, kind) {
        (SkipIndexData::MinMax { min: None, .. }, _) => false,
        (SkipIndexData::MinMax { min, max }, SkipKind::MinMax) => {
            let (Some(min), Some(max)) = (min, max) else {
                return false;
            };
            probe < min.as_slice() || probe > max.as_slice()
        }
        (SkipIndexData::Set(values), SkipKind::Set { .. }) => {
            // An empty set means the granule was over the declared bound and
            // stored nothing usable: never prune on it.
            !values.is_empty() && !values.iter().any(|value| value == probe)
        }
        (SkipIndexData::Bloom(bloom), SkipKind::BloomFilter { .. }) => !bloom.may_contain(probe),
        (SkipIndexData::Bloom(bloom), SkipKind::TokenBf { .. }) => {
            let text = encoded_text(probe);
            let tokens = tokens(&text);
            if tokens.is_empty() {
                return false;
            }
            tokens.iter().any(|token| !bloom.may_contain(token.as_bytes()))
        }
        (SkipIndexData::Bloom(bloom), SkipKind::NgramBf { ngram, .. }) => {
            let text = encoded_text(probe);
            let grams = ngrams(&text, *ngram);
            if grams.is_empty() {
                return false;
            }
            grams.iter().any(|gram| !bloom.may_contain(gram.as_bytes()))
        }
        _ => false,
    }
}

/// The sidecar path for a part file.
pub fn sidecar_path(part: &Path) -> PathBuf {
    let mut name = part.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    name.push(SKIP_INDEX_SUFFIX);
    part.with_file_name(name)
}

/// Encode the entries of one part (cleartext, v2 container).
pub fn encode(entries: &[SkipIndexEntry]) -> Vec<u8> {
    let body = encode_entries(entries);
    let mut out = Vec::with_capacity(SKIP_INDEX_MAGIC.len() + 2 + 1 + 4 + body.len());
    out.extend_from_slice(&SKIP_INDEX_MAGIC);
    out.extend_from_slice(&SKIP_INDEX_VERSION.to_le_bytes());
    out.push(SIDECAR_CLEARTEXT);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Encode the entries of one encrypted part. The body is sealed with the
/// table key so index payloads (min/max bounds, set members) never rest in
/// cleartext next to encrypted blocks (`025` W7 `T219`).
pub fn encode_with_cipher(
    entries: &[SkipIndexEntry],
    cipher: &dyn crate::part::crypto::PartCipher,
    table_id: uuid::Uuid,
    part_name: &str,
) -> Result<Vec<u8>, ColumnarError> {
    let body = encode_entries(entries);
    let (header, sealed) = crate::part::crypto::seal_sidecar(cipher, &body, table_id, part_name)?;
    let mut out = Vec::with_capacity(7 + 18 + 4 + sealed.len());
    out.extend_from_slice(&SKIP_INDEX_MAGIC);
    out.extend_from_slice(&SKIP_INDEX_VERSION.to_le_bytes());
    out.push(SIDECAR_SEALED);
    out.extend_from_slice(&header.algorithm_id.to_le_bytes());
    out.extend_from_slice(&header.key_version.to_le_bytes());
    out.extend_from_slice(&header.nonce);
    out.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// The entry body: count followed by every entry, identical to the legacy v1
/// layout so a v1 sidecar can still be decoded by [`decode_entries`].
fn encode_entries(entries: &[SkipIndexEntry]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for entry in entries {
        out.extend_from_slice(&entry.column.to_le_bytes());
        out.extend_from_slice(&entry.start.to_le_bytes());
        out.extend_from_slice(&entry.granularity.to_le_bytes());
        out.push(kind_tag(&entry.data));
        let payload = encode_data(&entry.data);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        let name = entry.index.as_bytes();
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name);
    }
    out
}

fn kind_tag(data: &SkipIndexData) -> u8 {
    match data {
        SkipIndexData::MinMax { .. } => 0,
        SkipIndexData::Set(_) => 1,
        SkipIndexData::Bloom(_) => 2,
    }
}

fn encode_data(data: &SkipIndexData) -> Vec<u8> {
    let mut out = Vec::new();
    match data {
        SkipIndexData::MinMax { min, max } => {
            for value in [min, max] {
                match value {
                    Some(bytes) => {
                        out.push(1);
                        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                        out.extend_from_slice(bytes);
                    }
                    None => out.push(0),
                }
            }
        }
        SkipIndexData::Set(values) => {
            out.extend_from_slice(&(values.len() as u32).to_le_bytes());
            for value in values {
                out.extend_from_slice(&(value.len() as u32).to_le_bytes());
                out.extend_from_slice(value);
            }
        }
        SkipIndexData::Bloom(bloom) => {
            out.extend_from_slice(&bloom.bits.to_le_bytes());
            out.push(bloom.hashes);
            out.extend_from_slice(&(bloom.words.len() as u32).to_le_bytes());
            for word in &bloom.words {
                out.extend_from_slice(&word.to_le_bytes());
            }
        }
    }
    out
}

/// Decode a sidecar written by a cleartext table. A sealed sidecar cannot be
/// opened without the key, so it is refused by name rather than treated as
/// "no index data" (which would silently drop index pruning).
pub fn decode(bytes: &[u8]) -> Result<Vec<SkipIndexEntry>, ColumnarError> {
    decode_with_identity(bytes, None, uuid::Uuid::nil(), "")
}

/// Decode a sidecar for one part. `cipher` is `Some` only for an authorized
/// encrypted-table read; the part identity is the associated data the writer
/// sealed with, so a sidecar moved between parts or tables fails authentication.
pub fn decode_with_cipher(
    bytes: &[u8],
    cipher: &dyn crate::part::crypto::PartCipher,
    table_id: uuid::Uuid,
    part_name: &str,
) -> Result<Vec<SkipIndexEntry>, ColumnarError> {
    decode_with_identity(bytes, Some(cipher), table_id, part_name)
}

fn decode_with_identity(
    bytes: &[u8],
    cipher: Option<&dyn crate::part::crypto::PartCipher>,
    table_id: uuid::Uuid,
    part_name: &str,
) -> Result<Vec<SkipIndexEntry>, ColumnarError> {
    let mut cursor = 0usize;
    let magic = take(bytes, &mut cursor, 4)?;
    if magic != SKIP_INDEX_MAGIC {
        return Err(ColumnarError::bad_argument(
            "skip_index",
            "sidecar magic mismatch".to_string(),
        ));
    }
    let version = u16::from_le_bytes(take(bytes, &mut cursor, 2)?.try_into().unwrap());
    if version > SKIP_INDEX_VERSION {
        // `025` T217: a sidecar written by a newer product version is an
        // incompatible upgrade, refused by name rather than silently treated as
        // "no index data" (which would hide the upgrade and slow every scan).
        return Err(ColumnarError::future_version(
            "part index sidecar",
            version,
            SKIP_INDEX_VERSION,
        ));
    }
    if version == SKIP_INDEX_VERSION_LEGACY {
        return decode_entries(bytes, cursor);
    }
    if version != SKIP_INDEX_VERSION {
        return Err(ColumnarError::not_implemented(
            "skip_index",
            format!("skip-index sidecar version {version} is not readable"),
        ));
    }
    let kind = take(bytes, &mut cursor, 1)?[0];
    match kind {
        SIDECAR_CLEARTEXT => {
            let len = u32::from_le_bytes(take(bytes, &mut cursor, 4)?.try_into().unwrap()) as usize;
            let body = take(bytes, &mut cursor, len)?;
            let entries = decode_entries(body, 0)?;
            if cursor != bytes.len() {
                return Err(ColumnarError::bad_argument(
                    "skip_index",
                    "sidecar has trailing bytes".to_string(),
                ));
            }
            Ok(entries)
        }
        SIDECAR_SEALED => {
            let algorithm_id =
                u16::from_le_bytes(take(bytes, &mut cursor, 2)?.try_into().unwrap());
            let key_version =
                u32::from_le_bytes(take(bytes, &mut cursor, 4)?.try_into().unwrap());
            let nonce: [u8; 12] = take(bytes, &mut cursor, 12)?.try_into().unwrap();
            let len = u32::from_le_bytes(take(bytes, &mut cursor, 4)?.try_into().unwrap()) as usize;
            let sealed = take(bytes, &mut cursor, len)?;
            if cursor != bytes.len() {
                return Err(ColumnarError::bad_argument(
                    "skip_index",
                    "sealed sidecar has trailing bytes".to_string(),
                ));
            }
            let Some(cipher) = cipher else {
                // `025` W7 `T219`: no key means no plaintext. Refuse the sidecar
                // by name; the caller must not fall back to an unauthenticated
                // read of the encrypted blocks either.
                return Err(ColumnarError::refused(
                    1000,
                    "decryption_unavailable",
                    format!(
                        "part={part_name} table_id={table_id} sidecar is sealed but no cipher is configured"
                    ),
                ));
            };
            let header = spacestorage_codec::block::EncryptionHeader {
                algorithm_id,
                key_version,
                nonce,
            };
            let body = crate::part::crypto::open_sidecar(
                cipher, &header, sealed, table_id, part_name,
            )?;
            decode_entries(&body, 0)
        }
        other => Err(ColumnarError::bad_argument(
            "skip_index",
            format!("unknown sidecar body kind {other}"),
        )),
    }
}

fn decode_entries(bytes: &[u8], start: usize) -> Result<Vec<SkipIndexEntry>, ColumnarError> {
    let mut cursor = start;
    let count = u32::from_le_bytes(take(bytes, &mut cursor, 4)?.try_into().unwrap()) as usize;
    let mut entries = Vec::with_capacity(count.min(1 << 20));
    for _ in 0..count {
        let column = u16::from_le_bytes(take(bytes, &mut cursor, 2)?.try_into().unwrap());
        let start = u32::from_le_bytes(take(bytes, &mut cursor, 4)?.try_into().unwrap());
        let granularity = u32::from_le_bytes(take(bytes, &mut cursor, 4)?.try_into().unwrap());
        let tag = take(bytes, &mut cursor, 1)?[0];
        let len = u32::from_le_bytes(take(bytes, &mut cursor, 4)?.try_into().unwrap()) as usize;
        let payload = take(bytes, &mut cursor, len)?;
        let name_len =
            u32::from_le_bytes(take(bytes, &mut cursor, 4)?.try_into().unwrap()) as usize;
        let name = String::from_utf8(take(bytes, &mut cursor, name_len)?.to_vec()).map_err(|_| {
            ColumnarError::bad_argument("skip_index", "index name is not valid utf-8".to_string())
        })?;
        let data = decode_data(tag, payload)?;
        entries.push(SkipIndexEntry {
            index: name,
            column,
            start,
            granularity,
            data,
        });
    }
    if cursor != bytes.len() {
        return Err(ColumnarError::bad_argument(
            "skip_index",
            "sidecar has trailing bytes".to_string(),
        ));
    }
    Ok(entries)
}

fn decode_data(tag: u8, payload: &[u8]) -> Result<SkipIndexData, ColumnarError> {
    let mut cursor = 0usize;
    match tag {
        0 => {
            let mut bounds = [None, None];
            for slot in &mut bounds {
                if take(payload, &mut cursor, 1)?[0] == 1 {
                    let len =
                        u32::from_le_bytes(take(payload, &mut cursor, 4)?.try_into().unwrap())
                            as usize;
                    *slot = Some(take(payload, &mut cursor, len)?.to_vec());
                }
            }
            Ok(SkipIndexData::MinMax {
                min: bounds[0].take(),
                max: bounds[1].take(),
            })
        }
        1 => {
            let count =
                u32::from_le_bytes(take(payload, &mut cursor, 4)?.try_into().unwrap()) as usize;
            let mut values = Vec::with_capacity(count.min(1 << 20));
            for _ in 0..count {
                let len = u32::from_le_bytes(take(payload, &mut cursor, 4)?.try_into().unwrap())
                    as usize;
                values.push(take(payload, &mut cursor, len)?.to_vec());
            }
            Ok(SkipIndexData::Set(values))
        }
        2 => {
            let bits = u32::from_le_bytes(take(payload, &mut cursor, 4)?.try_into().unwrap());
            let hashes = take(payload, &mut cursor, 1)?[0];
            let words =
                u32::from_le_bytes(take(payload, &mut cursor, 4)?.try_into().unwrap()) as usize;
            let mut values = Vec::with_capacity(words.min(1 << 20));
            for _ in 0..words {
                values.push(u64::from_le_bytes(
                    take(payload, &mut cursor, 8)?.try_into().unwrap(),
                ));
            }
            Ok(SkipIndexData::Bloom(Bloom {
                bits,
                hashes,
                words: values,
            }))
        }
        other => Err(ColumnarError::bad_argument(
            "skip_index",
            format!("unknown index data tag {other}"),
        )),
    }
}

fn take<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8], ColumnarError> {
    let end = cursor.checked_add(len).ok_or_else(|| {
        ColumnarError::bad_argument("skip_index", "sidecar offset overflow".to_string())
    })?;
    if end > bytes.len() {
        return Err(ColumnarError::bad_argument(
            "skip_index",
            format!("sidecar short read at {cursor}: need {len}, have {}", bytes.len()),
        ));
    }
    let slice = &bytes[*cursor..end];
    *cursor = end;
    Ok(slice)
}

/// Build every index entry of one part from its granules. `granules` are the
/// part's granule values in granule order, keyed by column ordinal.
pub fn build_part_entries(
    specs: &[SkipIndexSpec],
    domains: &BTreeMap<u16, ValueDomain>,
    granules: &[BTreeMap<u16, Vec<LiteralValue>>],
) -> Vec<SkipIndexEntry> {
    let mut entries = Vec::new();
    for spec in specs {
        let Some(domain) = domains.get(&spec.column) else {
            continue;
        };
        let per_group = spec.granularity.max(1) as usize;
        for (group, chunk) in granules.chunks(per_group).enumerate() {
            let mut values = Vec::new();
            for granule in chunk {
                if let Some(column) = granule.get(&spec.column) {
                    values.extend(column.iter().cloned());
                }
            }
            let start = (group * per_group) as u32;
            entries.push(build_entry(spec, domain, start, &values));
        }
    }
    entries
}

/// Build a single index's entries for an existing part by reading its granules.
/// Used when `CREATE INDEX` is declared on a table that already has parts. A
/// part that cannot be read is an error; the caller decides to skip it rather
/// than fabricate an entry.
pub fn build_for_part(
    path: &Path,
    spec: &SkipIndexSpec,
    domain: &ValueDomain,
    cipher: Option<&crate::part::crypto::SharedPartCipher>,
) -> Result<Vec<SkipIndexEntry>, ColumnarError> {
    let reader = crate::part::reader::PartReader::open_with_cipher(path, cipher)?;
    let granules = reader.granule_count();
    let mut domains = vec![domain.clone(); spec.column as usize + 1];
    domains[spec.column as usize] = domain.clone();
    let mut per_granule: Vec<BTreeMap<u16, Vec<LiteralValue>>> = Vec::with_capacity(granules);
    for granule in 0..granules {
        let batch = reader.read_granule(granule as u32, &[spec.column], &domains)?;
        let mut map = BTreeMap::new();
        for column in batch.columns {
            let values = crate::plain::decode_column_data(
                &column.domain,
                &column.plain,
                column.nulls.as_deref(),
                batch.rows as usize,
            )?;
            map.insert(column.ordinal, values);
        }
        per_granule.push(map);
    }
    let domains: BTreeMap<u16, ValueDomain> = BTreeMap::from([(spec.column, domain.clone())]);
    Ok(build_part_entries(
        std::slice::from_ref(spec),
        &domains,
        &per_granule,
    ))
}

/// Write a part's sidecar durably. Called from the part writer's blocking unit,
/// after the part file itself is renamed into place.
pub fn write_sidecar(part: &Path, entries: &[SkipIndexEntry]) -> Result<u64, ColumnarError> {
    write_sidecar_bytes(part, encode(entries))
}

/// Write a part's sidecar, sealing it when the table is encrypted.
///
/// The associated data binds the sidecar to the part file name and table id, so
/// a sidecar copied onto another part (or opened with another table's key) fails
/// authentication instead of yielding forged index bounds.
pub fn write_sidecar_with_cipher(
    part: &Path,
    entries: &[SkipIndexEntry],
    cipher: Option<(&dyn crate::part::crypto::PartCipher, uuid::Uuid)>,
) -> Result<u64, ColumnarError> {
    let bytes = match cipher {
        Some((cipher, table_id)) => {
            let part_name = part
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            encode_with_cipher(entries, cipher, table_id, &part_name)?
        }
        None => encode(entries),
    };
    write_sidecar_bytes(part, bytes)
}

fn write_sidecar_bytes(part: &Path, bytes: Vec<u8>) -> Result<u64, ColumnarError> {
    let path = sidecar_path(part);
    let tmp = path.with_extension("sidx.tmp");
    {
        use std::io::Write;
        let mut handle = std::fs::File::create(&tmp)?;
        handle.write_all(&bytes)?;
        handle.sync_all()?;
    }
    std::fs::rename(&tmp, &path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(bytes.len() as u64)
}

/// Read a part's sidecar. `None` means the part has no index data (an older part
/// or a path that does not build indexes); the scan then reads the granule.
pub fn read_sidecar(part: &Path) -> Option<Result<Vec<SkipIndexEntry>, ColumnarError>> {
    read_sidecar_with(part, None)
}

/// Read a part's sidecar with the table cipher, if the caller is authorized for
/// an encrypted table. A sealed sidecar without a cipher is a named refusal.
pub fn read_sidecar_with(
    part: &Path,
    cipher: Option<&dyn crate::part::crypto::PartCipher>,
) -> Option<Result<Vec<SkipIndexEntry>, ColumnarError>> {
    let path = sidecar_path(part);
    let bytes = std::fs::read(&path).ok()?;
    match cipher {
        None => Some(decode(&bytes)),
        Some(cipher) => {
            // The part identity is only needed for a sealed body. Cleartext
            // sidecars never pay the header read.
            if !sidecar_is_sealed(&bytes) {
                return Some(decode(&bytes));
            }
            let identity = read_part_identity(part);
            match identity {
                Ok((table_id, part_name)) => {
                    Some(decode_with_cipher(&bytes, cipher, table_id, &part_name))
                }
                Err(error) => Some(Err(error)),
            }
        }
    }
}

pub(crate) fn sidecar_is_sealed(bytes: &[u8]) -> bool {
    bytes.len() >= 7
        && bytes[..4] == SKIP_INDEX_MAGIC
        && u16::from_le_bytes([bytes[4], bytes[5]]) == SKIP_INDEX_VERSION
        && bytes[6] == SIDECAR_SEALED
}

/// Read `(table_id, part_name)` from the part header. Only the header bytes are
/// read, and this runs inside the same blocking unit as the sidecar read.
fn read_part_identity(part: &Path) -> Result<(uuid::Uuid, String), ColumnarError> {
    use std::io::Read;
    let mut handle = std::fs::File::open(part)?;
    let mut prefix = [0u8; 8];
    handle.read_exact(&mut prefix)?;
    let mut header = prefix.to_vec();
    let header_len = u32::from_le_bytes(prefix[4..8].try_into().unwrap()) as usize;
    if header_len < 8 || header_len > 1 << 20 {
        return Err(ColumnarError::bad_argument(
            "skip_index",
            format!("implausible part header length {header_len}"),
        ));
    }
    header.resize(header_len, 0);
    handle.read_exact(&mut header[8..])?;
    let decoded = crate::part::footer::PartHeader::decode(&header)?;
    Ok((decoded.table_id, decoded.part_name))
}

/// Remove a part's sidecar, if present. Missing is success.
pub fn remove_sidecar(part: &Path) {
    let _ = std::fs::remove_file(sidecar_path(part));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(kind: SkipKind, column: u16, granularity: u32) -> SkipIndexSpec {
        SkipIndexSpec {
            name: "i".to_string(),
            column,
            kind,
            granularity,
        }
    }

    #[test]
    fn a_declared_type_round_trips_and_an_unconsulted_type_refuses_by_name() {
        for kind in [
            SkipKind::MinMax,
            SkipKind::Set { max_rows: 8 },
            SkipKind::BloomFilter { fp_ppm: 10_000 },
            SkipKind::TokenBf { bits: 64, hashes: 2 },
            SkipKind::NgramBf {
                ngram: 3,
                bits: 64,
                hashes: 2,
            },
        ] {
            let parsed = SkipKind::parse(&kind.sql()).unwrap();
            assert_eq!(parsed.sql(), kind.sql());
        }
        let error = SkipKind::parse("hyperspace").unwrap_err();
        assert_eq!(error.code(), 48);
        assert!(format!("{error}").contains("hyperspace"));
        assert_eq!(SkipKind::parse("minmax").unwrap(), SkipKind::MinMax);
    }

    #[test]
    fn a_definition_round_trips_and_names_a_bad_clause() {
        let spec = spec(SkipKind::BloomFilter { fp_ppm: 10_000 }, 3, 2);
        let definition = spec.definition();
        assert_eq!(SkipIndexSpec::parse("i", &definition).unwrap(), spec);
        assert_eq!(definition, "3 TYPE bloom_filter(0.01) GRANULARITY 2");
        assert_eq!(
            SkipIndexSpec::parse("i", "3 TYPE minmax").unwrap_err().code(),
            36
        );
        assert_eq!(
            SkipIndexSpec::parse("i", "3 TYPE minmax GRANULARITY 0")
                .unwrap_err()
                .code(),
            36
        );
    }

    #[test]
    fn a_bloom_filter_never_hides_a_present_value_and_prunes_an_absent_one() {
        let mut bloom = Bloom::new(512, 4);
        for value in [b"alpha".as_slice(), b"beta", b"gamma"] {
            bloom.insert(value);
        }
        for value in [b"alpha".as_slice(), b"beta", b"gamma"] {
            assert!(bloom.may_contain(value));
        }
        assert!(!bloom.may_contain(b"delta"));
    }

    #[test]
    fn a_set_index_prunes_an_absent_value_and_an_over_bound_set_never_prunes() {
        let domain = ValueDomain::Uint64;
        let spec = spec(SkipKind::Set { max_rows: 2 }, 0, 1);
        let entry = build_entry(
            &spec,
            &domain,
            0,
            &[LiteralValue::UInt(1), LiteralValue::UInt(2)],
        );
        let probe = spacestorage_query::columnar_ir::encode_key(domain.clone(), &LiteralValue::UInt(9)).unwrap();
        assert!(entry_prunes(&entry, &spec.kind, &probe));
        let present =
            spacestorage_query::columnar_ir::encode_key(domain.clone(), &LiteralValue::UInt(2)).unwrap();
        assert!(!entry_prunes(&entry, &spec.kind, &present));

        let over = build_entry(
            &spec,
            &domain,
            0,
            &[
                LiteralValue::UInt(1),
                LiteralValue::UInt(2),
                LiteralValue::UInt(3),
            ],
        );
        assert!(!entry_prunes(&over, &spec.kind, &probe));
    }

    #[test]
    fn a_sidecar_round_trips_and_a_corrupt_one_is_a_named_error() {
        let domain = ValueDomain::Utf8;
        let spec = spec(SkipKind::TokenBf { bits: 64, hashes: 2 }, 0, 1);
        let entry = build_entry(
            &spec,
            &domain,
            0,
            &[LiteralValue::String("hello world".to_string())],
        );
        let bytes = encode(std::slice::from_ref(&entry));
        assert_eq!(decode(&bytes).unwrap(), vec![entry]);
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert_eq!(decode(&bad).unwrap_err().code(), 36);
        assert_eq!(decode(&bytes[..bytes.len() - 3]).unwrap_err().code(), 36);
    }

    #[test]
    fn tokens_and_ngrams_split_the_documented_way() {
        assert_eq!(tokens("ab_cd  e9!"), vec!["ab", "cd", "e9"]);
        assert_eq!(ngrams("abcd", 3), vec!["abc", "bcd"]);
        assert!(ngrams("ab", 3).is_empty());
    }

    /// The equality probe is the *encoded* key, which ends with `\0\0`. A text
    /// index must decode it back to the value before splitting, or the
    /// terminator adds grams that were never indexed and hides a present row.
    #[test]
    fn a_text_probe_is_decoded_before_splitting() {
        let domain = ValueDomain::Utf8;
        let spec = spec(
            SkipKind::NgramBf {
                ngram: 3,
                bits: 1024,
                hashes: 2,
            },
            0,
            1,
        );
        let present = LiteralValue::String("abcdef".to_string());
        let entry = build_entry(&spec, &domain, 0, std::slice::from_ref(&present));
        let probe =
            spacestorage_query::columnar_ir::encode_key(domain.clone(), &present).unwrap();
        assert_eq!(encoded_text(&probe), "abcdef");
        assert!(
            !entry_prunes(&entry, &spec.kind, &probe),
            "a present value must never be pruned"
        );

        let absent = LiteralValue::String("zzzzzz".to_string());
        let absent =
            spacestorage_query::columnar_ir::encode_key(domain, &absent).unwrap();
        assert!(entry_prunes(&entry, &spec.kind, &absent));
    }
}
