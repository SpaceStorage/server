//! Partitioning, order-preserving key encoding and the token ring.
//!
//! * [`partition_token`] is Cassandra's `Murmur3Partitioner` (MurmurHash3 x64
//!   128, seed 0, signed first half).
//! * [`encode_key`] produces bytes whose lexicographic order equals CQL order
//!   for the declared type, with `DESC` clustering columns inverted so the
//!   engine can order rows with a plain byte comparison.
//! * [`TokenRing`] answers ownership and replica sets for `SimpleStrategy` and
//!   `NetworkTopologyStrategy`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use spacestorage_types::{CqlType, CqlValue};

use crate::schema::{ClusteringOrder, ReplicationStrategy, Table};

// ---------------------------------------------------------------------------
// Murmur3
// ---------------------------------------------------------------------------

const C1: u64 = 0x87c3_7b91_1142_53d5;
const C2: u64 = 0x4cf5_ad43_2745_937f;

fn rotl(x: u64, r: u32) -> u64 {
    x.rotate_left(r)
}

fn fmix(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    k ^= k >> 33;
    k
}

/// MurmurHash3 x64 128 over `data`, returning both 64-bit halves.
pub fn murmur3_x64_128(data: &[u8], seed: u64) -> (u64, u64) {
    let mut h1 = seed;
    let mut h2 = seed;
    let mut chunks = data.chunks_exact(16);
    for block in &mut chunks {
        let mut k1 = u64::from_le_bytes(block[0..8].try_into().unwrap());
        let mut k2 = u64::from_le_bytes(block[8..16].try_into().unwrap());
        k1 = k1.wrapping_mul(C1);
        k1 = rotl(k1, 31);
        k1 = k1.wrapping_mul(C2);
        h1 ^= k1;
        h1 = rotl(h1, 27);
        h1 = h1.wrapping_add(h2);
        h1 = h1.wrapping_mul(5).wrapping_add(0x52dc_e729);
        k2 = k2.wrapping_mul(C2);
        k2 = rotl(k2, 33);
        k2 = k2.wrapping_mul(C1);
        h2 ^= k2;
        h2 = rotl(h2, 31);
        h2 = h2.wrapping_add(h1);
        h2 = h2.wrapping_mul(5).wrapping_add(0x3849_5ab5);
    }
    let tail = chunks.remainder();
    let mut k1: u64 = 0;
    let mut k2: u64 = 0;
    for (i, b) in tail.iter().enumerate() {
        if i < 8 {
            k1 |= (*b as u64) << (8 * i);
        } else {
            k2 |= (*b as u64) << (8 * (i - 8));
        }
    }
    if tail.len() > 8 {
        k2 = k2.wrapping_mul(C2);
        k2 = rotl(k2, 33);
        k2 = k2.wrapping_mul(C1);
        h2 ^= k2;
    }
    if !tail.is_empty() {
        k1 = k1.wrapping_mul(C1);
        k1 = rotl(k1, 31);
        k1 = k1.wrapping_mul(C2);
        h1 ^= k1;
    }
    h1 ^= data.len() as u64;
    h2 ^= data.len() as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix(h1);
    h2 = fmix(h2);
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    (h1, h2)
}

/// Cassandra `Murmur3Partitioner` token for a serialized key.
pub fn partition_token(key: &[u8]) -> i64 {
    murmur3_x64_128(key, 0).0 as i64
}

// ---------------------------------------------------------------------------
// Order-preserving value encoding
// ---------------------------------------------------------------------------

fn flip(v: u64) -> u64 {
    v ^ (1u64 << 63)
}

fn invert(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        *b = !*b;
    }
}

/// Encode a value so that lexicographic byte order matches CQL order.
pub fn encode_key(ty: &CqlType, value: &CqlValue) -> Vec<u8> {
    let ty = ty.unfrozen();
    let mut out = Vec::new();
    match (ty, value) {
        (CqlType::Ascii, CqlValue::Ascii(s)) | (CqlType::Text, CqlValue::Text(s)) => {
            out.extend_from_slice(s.as_bytes());
        }
        (CqlType::Blob, CqlValue::Blob(b)) => out.extend_from_slice(b),
        (CqlType::Boolean, CqlValue::Boolean(b)) => out.push(u8::from(*b)),
        (CqlType::Tinyint, CqlValue::Tinyint(v)) => out.extend_from_slice(&flip(*v as i8 as i64 as u64).to_be_bytes()),
        (CqlType::Smallint, CqlValue::Smallint(v)) => {
            out.extend_from_slice(&flip(*v as i64 as u64).to_be_bytes())
        }
        (CqlType::Int, CqlValue::Int(v)) => {
            out.extend_from_slice(&flip(*v as i64 as u64).to_be_bytes())
        }
        (CqlType::Bigint | CqlType::Counter, CqlValue::Bigint(v) | CqlValue::Counter(v)) => {
            out.extend_from_slice(&flip(*v as u64).to_be_bytes())
        }
        (CqlType::Timestamp, CqlValue::Timestamp(v))
        | (CqlType::Time, CqlValue::Time(v)) => {
            out.extend_from_slice(&flip(*v as u64).to_be_bytes())
        }
        (CqlType::Date, CqlValue::Date(v)) => out.extend_from_slice(&v.to_be_bytes()),
        (CqlType::Float, CqlValue::Float(v)) => out.extend_from_slice(&f64_order(*v as f64).to_be_bytes()),
        (CqlType::Double, CqlValue::Double(v)) => out.extend_from_slice(&f64_order(*v).to_be_bytes()),
        (CqlType::Uuid, CqlValue::Uuid(v)) | (CqlType::Timeuuid, CqlValue::Timeuuid(v)) => {
            out.extend_from_slice(&v.to_be_bytes())
        }
        (CqlType::Inet, CqlValue::Inet(ip)) => match ip {
            IpAddr::V4(v4) => {
                out.push(4);
                out.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                out.push(16);
                out.extend_from_slice(&v6.octets());
            }
        },
        (CqlType::Varint, CqlValue::Varint(v)) => {
            let mag = v.magnitude().to_vec();
            out.push(if v.is_zero() {
                1
            } else if v.is_negative() {
                0
            } else {
                2
            });
            if v.is_negative() {
                let mut len = (mag.len() as u32).to_be_bytes();
                invert(&mut len);
                out.extend_from_slice(&len);
                let mut m = mag;
                invert(&mut m);
                out.extend_from_slice(&m);
            } else {
                out.extend_from_slice(&(mag.len() as u32).to_be_bytes());
                out.extend_from_slice(&mag);
            }
        }
        (CqlType::Decimal, CqlValue::Decimal(d)) => {
            let d = d.normalized();
            let digits = d.unscaled.to_decimal_string();
            let negative = digits.starts_with('-');
            let digits = digits.trim_start_matches('-');
            // exponent = number of integer digits
            let exponent: i32 = digits.len() as i32 - d.scale;
            out.push(if digits == "0" {
                1
            } else if negative {
                0
            } else {
                2
            });
            if negative {
                let mut e = (-(exponent as i64) as u64).to_be_bytes();
                invert(&mut e);
                out.extend_from_slice(&e);
                let mut body = digits.as_bytes().to_vec();
                invert(&mut body);
                out.extend_from_slice(&body);
            } else {
                out.extend_from_slice(&flip(exponent as i64 as u64).to_be_bytes());
                out.extend_from_slice(digits.as_bytes());
            }
        }
        // Non-scalar primary-key columns are compared by their serialized form;
        // length-prefix first so shorter encodings sort first (Cassandra does the
        // same for blobs in clustering keys).
        (other, value) => {
            let mut bytes = Vec::new();
            if let Ok(b) = value.encode(other) {
                bytes = b;
            }
            out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
            out.extend_from_slice(&bytes);
        }
    }
    out
}

fn f64_order(v: f64) -> u64 {
    let bits = v.to_bits();
    if bits & (1u64 << 63) != 0 {
        !bits
    } else {
        bits | (1u64 << 63)
    }
}

/// Concatenate encoded primary-key components. Each component is
/// length-prefixed so `("ab", "c")` never collides with `("a", "bc")`.
pub fn encode_composite(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(&(part.len() as u32).to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

/// Encode the partition key of a row, in declared partition-key order.
pub fn encode_partition_key(table: &Table, values: &BTreeMap<String, CqlValue>) -> Vec<u8> {
    let mut parts = Vec::with_capacity(table.partition_key.len());
    for name in &table.partition_key {
        let ty = table.column_type(name).expect("partition key column");
        let value = values.get(name).expect("partition key value");
        parts.push(encode_key(ty, value));
    }
    encode_composite(&parts)
}

/// Encode the clustering prefix of a row. `DESC` columns are inverted so byte
/// order matches the declared clustering order.
pub fn encode_clustering(table: &Table, values: &BTreeMap<String, CqlValue>) -> Vec<u8> {
    let mut parts = Vec::with_capacity(table.clustering_key.len());
    for name in &table.clustering_key {
        let ty = table.column_type(name).expect("clustering column");
        let value = values.get(name).expect("clustering value");
        let mut bytes = encode_key(ty, value);
        // Terminator: makes prefix values order correctly when reversed, so a
        // plain inverted byte comparison equals Cassandra's DESC comparator.
        bytes.push(0);
        if table.clustering_order(name) == ClusteringOrder::Desc {
            invert(&mut bytes);
        }
        parts.push(bytes);
    }
    encode_composite(&parts)
}

/// Encode a single collection element used as a cell path.
pub fn encode_path(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 4);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

/// Decode a cell path written by [`encode_path`].
pub fn decode_path(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes(bytes[..4].try_into().ok()?) as usize;
    if bytes.len() != 4 + len {
        return None;
    }
    Some(&bytes[4..])
}

/// Cassandra-compatible serialized partition key.
///
/// This is what `Murmur3Partitioner` hashes on a real node, so `token(pk)`
/// agrees with Cassandra. A single-column key is the raw column bytes; a
/// composite key is `[u16 len][bytes][0x00]` per component, exactly
/// `CompositeType.build`.
pub fn cassandra_partition_bytes(table: &Table, values: &BTreeMap<String, CqlValue>) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(table.partition_key.len());
    for name in &table.partition_key {
        let ty = table.column_type(name).expect("partition key column");
        let value = values.get(name).expect("partition key value");
        encoded.push(value.encode(ty).unwrap_or_default());
    }
    if encoded.len() == 1 {
        return encoded.pop().unwrap_or_default();
    }
    let mut out = Vec::new();
    for part in encoded {
        out.extend_from_slice(&(part.len() as u16).to_be_bytes());
        out.extend_from_slice(&part);
        out.push(0);
    }
    out
}

/// Cassandra `Murmur3Partitioner` token for a row's partition key.
pub fn cassandra_token(table: &Table, values: &BTreeMap<String, CqlValue>) -> i64 {
    partition_token(&cassandra_partition_bytes(table, values))
}

/// Recover the partition token from stored partition data. Partition-key column
/// values live in the partition's static cells, which is how the executor
/// reconstructs them without a reversible key codec.
pub fn cassandra_token_from_partition(table: &Table, partition: &crate::store::Partition) -> Option<i64> {
    let mut values = BTreeMap::new();
    for name in &table.partition_key {
        let ty = table.column_type(name)?;
        let cell = partition
            .static_cells
            .get(&(name.clone(), Vec::new()))?;
        let bytes = cell.value.as_ref()?;
        let value = CqlValue::decode(ty, Some(bytes)).ok().flatten()?;
        values.insert(name.clone(), value);
    }
    Some(cassandra_token(table, &values))
}

// ---------------------------------------------------------------------------
// Token ring
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RingNode {
    pub host_id: String,
    pub address: IpAddr,
    pub datacenter: String,
    pub rack: String,
    pub tokens: Vec<i64>,
    pub up: bool,
}

impl RingNode {
    pub fn new(
        host_id: impl Into<String>,
        address: IpAddr,
        dc: impl Into<String>,
        rack: impl Into<String>,
        tokens: Vec<i64>,
    ) -> Self {
        Self {
            host_id: host_id.into(),
            address,
            datacenter: dc.into(),
            rack: rack.into(),
            tokens,
            up: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TokenRing {
    /// (token, node index) sorted by token.
    entries: Vec<(i64, usize)>,
    pub nodes: Vec<RingNode>,
}

impl TokenRing {
    /// Build a ring. Real Cassandra uses random tokens; a single-token node ring
    /// uses evenly spaced tokens, which is a superset of the ownership rules.
    pub fn build(mut nodes: Vec<RingNode>) -> Self {
        // Attaching peers in both directions can hand the builder the same node
        // twice; ownership must be counted once.
        let mut seen_hosts: BTreeSet<String> = BTreeSet::new();
        nodes.retain(|node| seen_hosts.insert(node.host_id.clone()));
        // Normalise: a node without explicit tokens gets evenly spaced tokens.
        let count = nodes.len().max(1);
        let mut used: BTreeSet<i64> = BTreeSet::new();
        for node in nodes.iter_mut() {
            if node.tokens.is_empty() {
                let token = i64::MIN + (i64::MAX as i128 / count as i128) as i64;
                let mut t = token;
                while used.contains(&t) {
                    t = t.wrapping_add(1);
                }
                node.tokens.push(t);
            }
            for t in &node.tokens {
                used.insert(*t);
            }
        }
        let mut entries = Vec::new();
        for (idx, node) in nodes.iter().enumerate() {
            for token in &node.tokens {
                entries.push((*token, idx));
            }
        }
        entries.sort_by_key(|(t, _)| *t);
        Self { entries, nodes }
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// First token strictly greater than `token`, wrapping around.
    pub fn next_token(&self, token: i64) -> i64 {
        if self.entries.is_empty() {
            return token;
        }
        match self.entries.binary_search_by_key(&token, |(t, _)| *t) {
            Ok(idx) => self.entries[(idx + 1) % self.entries.len()].0,
            Err(idx) => {
                if idx >= self.entries.len() {
                    self.entries[0].0
                } else {
                    self.entries[idx].0
                }
            }
        }
    }

    pub fn primary(&self, token: i64) -> Option<&RingNode> {
        if self.entries.is_empty() {
            return None;
        }
        // First token >= token (Cassandra's range is (prev, token]).
        let idx = match self.entries.binary_search_by_key(&token, |(t, _)| *t) {
            Ok(i) => i,
            Err(i) => {
                if i >= self.entries.len() {
                    0
                } else {
                    i
                }
            }
        };
        self.nodes.get(self.entries[idx].1)
    }

    /// Replica set for a token, walking the ring clockwise and honouring the
    /// keyspace replication strategy and rack awareness.
    pub fn replicas(
        &self,
        token: i64,
        strategy: &ReplicationStrategy,
    ) -> Vec<&RingNode> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        match strategy {
            ReplicationStrategy::Local => self.primary(token).into_iter().collect(),
            ReplicationStrategy::Simple {
                replication_factor,
            } => self.collect(token, |_| true, *replication_factor as usize),
            ReplicationStrategy::NetworkTopology { datacenters } => {
                let mut out: Vec<&RingNode> = Vec::new();
                // Per-DC replica counts, then a single ring walk that fills each
                // DC up to its factor; this matches NTS for a healthy ring.
                let mut needed: BTreeMap<&str, u32> = datacenters
                    .iter()
                    .map(|(dc, rf)| (dc.as_str(), *rf))
                    .collect();
                let mut seen: BTreeSet<String> = BTreeSet::new();
                let start = self.start_index(token);
                for step in 0..self.entries.len() {
                    let node = &self.nodes[self.entries[(start + step) % self.entries.len()].1];
                    let Some(remaining) = needed.get_mut(node.datacenter.as_str()) else {
                        continue;
                    };
                    if *remaining == 0 {
                        continue;
                    }
                    // Rack awareness: prefer a new rack inside a DC, but never
                    // exclude a node when no alternative exists.
                    let rack_key = format!("{}/{}", node.datacenter, node.rack);
                    let rack_seen = seen.contains(&rack_key);
                    let alt_exists = self.nodes.iter().any(|n| {
                        n.datacenter == node.datacenter && n.up && n.rack != node.rack
                    });
                    if !rack_seen || !alt_exists {
                        *remaining -= 1;
                        seen.insert(rack_key);
                        out.push(node);
                    }
                }
                out
            }
            ReplicationStrategy::Unsupported { .. } => Vec::new(),
        }
    }

    fn start_index(&self, token: i64) -> usize {
        match self.entries.binary_search_by_key(&token, |(t, _)| *t) {
            Ok(i) => i,
            Err(i) => {
                if i >= self.entries.len() {
                    0
                } else {
                    i
                }
            }
        }
    }

    fn collect<F: Fn(&RingNode) -> bool>(
        &self,
        token: i64,
        allow: F,
        want: usize,
    ) -> Vec<&RingNode> {
        let mut out: Vec<&RingNode> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut racks: BTreeSet<String> = BTreeSet::new();
        let start = self.start_index(token);
        // First pass: one node per rack (rack awareness). Second pass: fill the
        // remainder from every other up node in ring order.
        for pass in 0..2 {
            for step in 0..self.entries.len() {
                if out.len() >= want {
                    return out;
                }
                let node = &self.nodes[self.entries[(start + step) % self.entries.len()].1];
                if !allow(node) || !node.up || seen.contains(&node.host_id) {
                    continue;
                }
                let rack = format!("{}/{}", node.datacenter, node.rack);
                if pass == 0 && !racks.insert(rack) {
                    continue;
                }
                seen.insert(node.host_id.clone());
                out.push(node);
            }
        }
        out
    }

    /// Datacenter of the primary owner.
    pub fn datacenter_of(&self, token: i64) -> Option<&str> {
        self.primary(token).map(|n| n.datacenter.as_str())
    }

    /// Ordered tokens with their owner (for `nodetool ring` / the UI).
    pub fn assignments(&self) -> Vec<(i64, &RingNode)> {
        self.entries
            .iter()
            .map(|(t, idx)| (*t, &self.nodes[*idx]))
            .collect()
    }
}

/// Given a replicated write result, whether the requested consistency level is
/// satisfied.
pub fn satisfies(required: usize, acknowledged: usize) -> bool {
    acknowledged >= required
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Column, ColumnKind, Table, TableOptions};
    use spacestorage_types::CqlType;
    use uuid::Uuid;

    fn node(id: &str, dc: &str, rack: &str, tokens: Vec<i64>) -> RingNode {
        RingNode::new(id, "127.0.0.1".parse().unwrap(), dc, rack, tokens)
    }

    #[test]
    fn murmur3_matches_cassandra_vectors() {
        // Cassandra's own test vectors for MurmurHash3_x64_128 (seed 0).
        assert_eq!(
            murmur3_x64_128(b"", 0),
            (0, 0),
        );
        let (h1, _) = murmur3_x64_128(b"hello", 0);
        assert_eq!(h1, 0xcbd8_a7b3_41bd_9b02);
    }

    #[test]
    fn integer_key_order_matches_numeric_order() {
        let ty = CqlType::Int;
        let mut prev: Option<Vec<u8>> = None;
        for v in [i32::MIN, -1_000_000, -1, 0, 1, 7, 1_000_000, i32::MAX] {
            let enc = encode_key(&ty, &CqlValue::Int(v));
            if let Some(p) = &prev {
                assert!(p < &enc, "{v} must sort after the previous value");
            }
            prev = Some(enc);
        }
    }

    #[test]
    fn double_key_order_is_total() {
        let ty = CqlType::Double;
        let mut prev: Option<Vec<u8>> = None;
        for v in [f64::NEG_INFINITY, -1e300, -1.0, -0.0, 0.0, 1.0, 1e300, f64::INFINITY] {
            let enc = encode_key(&ty, &CqlValue::Double(v));
            if let Some(p) = &prev {
                assert!(p <= &enc, "{v}");
            }
            prev = Some(enc);
        }
    }

    #[test]
    fn text_order_and_desc_inversion() {
        let ty = CqlType::Text;
        let a = encode_key(&ty, &CqlValue::Text("a".into()));
        let b = encode_key(&ty, &CqlValue::Text("aa".into()));
        assert!(a < b);
        // Prefix values must reverse correctly under inversion (terminator).
        let enc = |v: &str| {
            let mut b = encode_key(&ty, &CqlValue::Text(v.into()));
            b.push(0);
            b
        };
        let mut desc_a = enc("a");
        let mut desc_aa = enc("aa");
        super::invert(&mut desc_a);
        super::invert(&mut desc_aa);
        assert!(desc_aa < desc_a);
    }

    #[test]
    fn ring_ownership_wraps() {
        let ring = TokenRing::build(vec![
            node("a", "dc1", "r1", vec![0]),
            node("b", "dc1", "r1", vec![1000]),
        ]);
        assert_eq!(ring.primary(-5).unwrap().host_id, "a");
        assert_eq!(ring.primary(0).unwrap().host_id, "a");
        assert_eq!(ring.primary(999).unwrap().host_id, "b");
        assert_eq!(ring.primary(1000).unwrap().host_id, "b");
        assert_eq!(ring.primary(1001).unwrap().host_id, "a");
    }

    #[test]
    fn simple_strategy_picks_rf_distinct_nodes() {
        let ring = TokenRing::build(vec![
            node("a", "dc1", "r1", vec![0]),
            node("b", "dc1", "r2", vec![100]),
            node("c", "dc2", "r1", vec![200]),
        ]);
        let rf2 = ReplicationStrategy::Simple {
            replication_factor: 2,
        };
        let owners = ring.replicas(10, &rf2);
        let ids: BTreeSet<&str> = owners.iter().map(|n| n.host_id.as_str()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains("b"));
    }

    #[test]
    fn network_topology_respects_datacenter_factors() {
        let ring = TokenRing::build(vec![
            node("a", "dc1", "r1", vec![0]),
            node("b", "dc1", "r2", vec![100]),
            node("c", "dc2", "r1", vec![200]),
            node("d", "dc2", "r2", vec![300]),
        ]);
        let nts = ReplicationStrategy::NetworkTopology {
            datacenters: BTreeMap::from([("dc1".to_string(), 2), ("dc2".to_string(), 1)]),
        };
        let owners = ring.replicas(50, &nts);
        assert_eq!(owners.len(), 3);
        assert_eq!(
            owners.iter().filter(|n| n.datacenter == "dc1").count(),
            2
        );
        assert_eq!(
            owners.iter().filter(|n| n.datacenter == "dc2").count(),
            1
        );
    }

    #[test]
    fn composite_key_is_unambiguous() {
        let a = encode_composite(&[b"ab".to_vec(), b"c".to_vec()]);
        let b = encode_composite(&[b"a".to_vec(), b"bc".to_vec()]);
        assert_ne!(a, b);
    }

    fn table_with_clustering(order: ClusteringOrder) -> Table {
        let def = crate::schema::TableDefinition {
            keyspace: "ks".into(),
            name: "t".into(),
            columns: vec![
                Column {
                    name: "k".into(),
                    ty: CqlType::Text,
                    kind: ColumnKind::Regular,
                    position: -1,
                },
                Column {
                    name: "c".into(),
                    ty: CqlType::Int,
                    kind: ColumnKind::Regular,
                    position: -1,
                },
            ],
            partition_key: vec!["k".into()],
            clustering_key: vec!["c".into()],
            clustering_order: BTreeMap::from([("c".into(), order)]),
            options: TableOptions::default(),
            compact_storage: false,
        };
        def.validate(Uuid::new_v4()).unwrap()
    }

    #[test]
    fn desc_clustering_encoding_reverses_order() {
        let asc = table_with_clustering(ClusteringOrder::Asc);
        let desc = table_with_clustering(ClusteringOrder::Desc);
        let mk = |v: i32| BTreeMap::from([("c".to_string(), CqlValue::Int(v))]);
        assert!(
            crate::keys::encode_clustering(&asc, &mk(1)) < crate::keys::encode_clustering(&asc, &mk(2))
        );
        assert!(
            crate::keys::encode_clustering(&desc, &mk(1)) > crate::keys::encode_clustering(&desc, &mk(2))
        );
    }
}
