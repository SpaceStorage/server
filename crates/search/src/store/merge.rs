//! Tiered merge (`T115`/`T116`; FR-OS-1704; FR-OS-1311;
//! `contracts/segment-format-v1.md` §7).
//!
//! A merge rewrites **live** documents of its inputs into one new segment:
//! terms are unioned by byte order, postings are concatenated with doc-id
//! remapping and deleted docs dropped, doc values are concatenated in the new
//! doc order (`DV_SORTED` re-sorted), norms/stored are concatenated, and the
//! output's `LIVE` column is every doc live because the deletes are baked in.
//!
//! ```text
//! merge(inputs, live) → SegmentWriter
//!   → write <new>.seg through the blocking seam
//!   → commit_generation (manifest durable before the searcher swap)
//!   → delete the input .seg/.del files
//!   → append a Merge marker
//! ```
//!
//! A crash before the manifest commit leaves the previous generation intact;
//! the new file is a `.tmp` and is reaped by recovery (§1.1). The report carries
//! the real before/after segment counts and bytes, never a fabricated counter.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use uuid::Uuid;

use crate::seg::{
    DvNum, DvOrd, DvSorted, FieldEntry, FieldFlags, FieldInput, LiveDocs, Norms, Posting,
    SegmentConfig, SegmentInput, SegmentReader, SortedEntry, StoredFields, TermPostings, TypeId,
    VectorColumn,
};

use super::blocking::{self, SITE_MERGE_COMMIT, SITE_MERGE_DELETE, SITE_MERGE_REWRITE};
use super::error::StoreError;
use super::shard::{SegmentSet, ShardStore};
use super::txn::{SearchMarker, SearchMarkerRecord};

/// The merge policy parameters (`index.merge.policy.*`, R6).
#[derive(Debug, Clone, PartialEq)]
pub struct MergePolicy {
    /// A level accumulates this many segments before it is merged.
    pub segments_per_tier: usize,
    /// Upper bound on the inputs of one merge.
    pub max_merge_at_once: usize,
    /// A merge whose projected output exceeds this is not admitted.
    pub max_merged_segment: u64,
    /// Segments below this floor are merged eagerly.
    pub floor_segment: u64,
    /// Deleted fraction above which a segment is merged even without a full tier.
    pub deletes_pct_allowed: f64,
    /// Expunge-only merges require at least this deleted fraction.
    pub expunge_deletes_allowed: f64,
}

impl Default for MergePolicy {
    fn default() -> Self {
        Self {
            segments_per_tier: 8,
            max_merge_at_once: 8,
            max_merged_segment: 4 * 1024 * 1024 * 1024,
            floor_segment: 16 * 1024 * 1024,
            deletes_pct_allowed: 0.33,
            expunge_deletes_allowed: 0.10,
        }
    }
}

impl MergePolicy {
    /// The tiered policy with explicit tiers.
    pub fn tiered(segments_per_tier: usize, max_merge_at_once: usize) -> Self {
        Self {
            segments_per_tier: segments_per_tier.max(2),
            max_merge_at_once: max_merge_at_once.max(2),
            ..Self::default()
        }
    }
}

/// One segment's merge-relevant statistics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentStat {
    pub id: Uuid,
    pub bytes: u64,
    pub live: u64,
    pub max_doc: u64,
    pub level: u8,
}

impl SegmentStat {
    /// Deleted documents in the segment.
    pub fn deleted(&self) -> u64 {
        self.max_doc.saturating_sub(self.live)
    }

    /// Deleted fraction, `0.0` for an empty segment.
    pub fn deleted_pct(&self) -> f64 {
        if self.max_doc == 0 {
            0.0
        } else {
            self.deleted() as f64 / self.max_doc as f64
        }
    }
}

/// The segments one merge admitted and the level its output gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeSelection {
    pub inputs: Vec<Uuid>,
    /// The level of the new segment (inputs' level + 1).
    pub level: u8,
    /// Whether the selection exists only to expunge deletes.
    pub expunge_only: bool,
    /// Sum of the inputs' live documents.
    pub projected_live: u64,
    /// Sum of the inputs' bytes (the admission estimate).
    pub projected_bytes: u64,
}

/// Statistics for every segment of a generation, with its level.
pub fn segment_stats(set: &SegmentSet) -> Vec<SegmentStat> {
    set.segments
        .iter()
        .map(|reader| {
            let id = reader.segment_id();
            SegmentStat {
                id,
                bytes: reader.metadata(set.level_of(id)).bytes,
                live: set.live_count(id),
                max_doc: u64::from(reader.max_doc()),
                level: set.level_of(id),
            }
        })
        .collect()
}

impl MergePolicy {
    /// Select one merge, if the policy admits any.
    ///
    /// A level is merged when it has at least `segments_per_tier` segments; a
    /// segment with more than `deletes_pct_allowed` deletes is merged even when
    /// its tier is not full. A group is shrunk until its projected output fits
    /// `max_merged_segment`, and a group that cannot fit is not admitted.
    pub fn select(&self, set: &SegmentSet, expunge_only: bool) -> Option<MergeSelection> {
        let mut stats = segment_stats(set);
        stats.retain(|stat| stat.bytes <= self.max_merged_segment);
        if stats.is_empty() {
            return None;
        }
        let mut levels: Vec<u8> = stats.iter().map(|stat| stat.level).collect();
        levels.sort_unstable();
        levels.dedup();
        for level in levels {
            let mut tier: Vec<&SegmentStat> =
                stats.iter().filter(|stat| stat.level == level).collect();
            if expunge_only {
                tier.retain(|stat| stat.deleted_pct() > self.expunge_deletes_allowed);
            }
            let full = tier.len() >= self.segments_per_tier;
            let deleted = tier
                .iter()
                .any(|stat| !expunge_only && stat.deleted_pct() > self.deletes_pct_allowed);
            if expunge_only {
                if tier.is_empty() {
                    continue;
                }
            } else if !full && !deleted {
                continue;
            }
            tier.sort_by(|left, right| left.bytes.cmp(&right.bytes).then(left.id.cmp(&right.id)));
            let mut candidates: Vec<&SegmentStat> =
                tier.into_iter().take(self.max_merge_at_once).collect();
            while candidates.len() >= 2 {
                let projected_bytes: u64 = candidates.iter().map(|stat| stat.bytes).sum();
                if projected_bytes <= self.max_merged_segment {
                    return Some(MergeSelection {
                        inputs: candidates.iter().map(|stat| stat.id).collect(),
                        level: level.saturating_add(1),
                        expunge_only,
                        projected_live: candidates.iter().map(|stat| stat.live).sum(),
                        projected_bytes,
                    });
                }
                candidates.pop();
            }
            // One oversized segment cannot be merged further at this level; a
            // full tier of other segments may still be admitted at a higher one.
        }
        None
    }

    /// Select the next `_forcemerge` step: reduce the generation to at most
    /// `max_num_segments` segments, or expunge deletes only.
    pub fn select_for_forcemerge(
        &self,
        set: &SegmentSet,
        max_num_segments: usize,
        expunge_only: bool,
    ) -> Option<MergeSelection> {
        if expunge_only {
            let mut stats: Vec<SegmentStat> = segment_stats(set)
                .into_iter()
                .filter(|stat| stat.deleted_pct() > self.expunge_deletes_allowed)
                .collect();
            if stats.is_empty() {
                return None;
            }
            stats.sort_by(|left, right| left.level.cmp(&right.level).then(left.bytes.cmp(&right.bytes)));
            let level = stats[0].level;
            let mut candidates: Vec<SegmentStat> =
                stats.into_iter().take(self.max_merge_at_once).collect();
            while candidates.len() >= 2 {
                let projected_bytes: u64 = candidates.iter().map(|stat| stat.bytes).sum();
                if projected_bytes <= self.max_merged_segment {
                    return Some(MergeSelection {
                        inputs: candidates.iter().map(|stat| stat.id).collect(),
                        level: level.saturating_add(1),
                        expunge_only: true,
                        projected_live: candidates.iter().map(|stat| stat.live).sum(),
                        projected_bytes,
                    });
                }
                candidates.pop();
            }
            return None;
        }

        let total = set.len();
        if total <= max_num_segments {
            return None;
        }
        // One merge of `k` inputs reduces the count by `k - 1`; choose the
        // smallest `k` that still moves the generation toward the target.
        let needed = total
            .saturating_sub(max_num_segments)
            .saturating_add(1)
            .min(self.max_merge_at_once)
            .max(2);
        let mut stats: Vec<SegmentStat> = segment_stats(set)
            .into_iter()
            .filter(|stat| stat.bytes <= self.max_merged_segment)
            .collect();
        if stats.len() < 2 {
            return None;
        }
        stats.sort_by(|left, right| {
            left.level
                .cmp(&right.level)
                .then(left.bytes.cmp(&right.bytes))
                .then(left.id.cmp(&right.id))
        });
        let level = stats[0].level;
        let mut candidates: Vec<SegmentStat> = stats.into_iter().take(needed).collect();
        while candidates.len() >= 2 {
            let projected_bytes: u64 = candidates.iter().map(|stat| stat.bytes).sum();
            if projected_bytes <= self.max_merged_segment {
                return Some(MergeSelection {
                    inputs: candidates.iter().map(|stat| stat.id).collect(),
                    level: level.saturating_add(1),
                    expunge_only: false,
                    projected_live: candidates.iter().map(|stat| stat.live).sum(),
                    projected_bytes,
                });
            }
            candidates.pop();
        }
        None
    }
}

/// What one merge did, with real before/after numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeReport {
    /// The generation the merge published.
    pub generation: u64,
    /// The input segments, in the order they were rewritten.
    pub inputs: Vec<Uuid>,
    /// The new segment, `None` when every input doc was deleted.
    pub output: Option<Uuid>,
    /// The merge level of the output.
    pub level: u8,
    pub before_segments: usize,
    pub after_segments: usize,
    /// Bytes of the input `.seg`/`.del` files.
    pub before_bytes: u64,
    /// Bytes of the output `.seg` file (`0` when none was written).
    pub after_bytes: u64,
    /// `before_bytes - after_bytes`.
    pub reclaimed_bytes: u64,
    /// Live docs carried into the output.
    pub live_docs: u64,
    /// Docs dropped by the rewrite (`max_doc - live` over the inputs).
    pub deleted_docs_expunged: u64,
    pub duration_ms: u64,
}

/// Merge `inputs` into one new segment and publish the next generation.
///
/// The caller must hold the shard's write path (the index layer's write lock)
/// so two merges cannot race on the same generation. Every filesystem and
/// segment-build step runs on the blocking pool.
pub async fn merge_segments(
    store: &Arc<ShardStore>,
    inputs: &[Uuid],
    level: u8,
    local_checkpoint: u64,
    primary_term: u64,
) -> Result<MergeReport, StoreError> {
    let started = Instant::now();
    let requested: HashSet<Uuid> = inputs.iter().copied().collect();
    if requested.len() != inputs.len() {
        return Err(StoreError::Store {
            detail: "a merge input is listed twice".into(),
        });
    }
    if inputs.len() < 2 {
        return Err(StoreError::Store {
            detail: format!("a merge needs at least two inputs, got {}", inputs.len()),
        });
    }

    let set = store.pin();
    let mut chosen: Vec<Arc<SegmentReader>> = Vec::with_capacity(inputs.len());
    let mut live: Vec<Vec<u32>> = Vec::with_capacity(inputs.len());
    let mut before_bytes = 0u64;
    let mut deleted_docs_expunged = 0u64;
    for id in inputs {
        let reader = set.reader(*id).ok_or_else(|| StoreError::SegmentMissing {
            segment: id.to_string(),
            path: store.paths().segment_path(*id).display().to_string(),
        })?;
        let docs: Vec<u32> = (0..reader.max_doc())
            .filter(|doc| set.is_live(*id, *doc))
            .collect();
        deleted_docs_expunged = deleted_docs_expunged
            .saturating_add(u64::from(reader.max_doc()).saturating_sub(docs.len() as u64));
        before_bytes = before_bytes.saturating_add(reader.metadata(0).bytes);
        if let Some(delta) = set.delete(*id) {
            before_bytes = before_bytes.saturating_add(delta.encode()?.len() as u64);
        }
        chosen.push(Arc::clone(reader));
        live.push(docs);
    }
    let live_docs: u64 = live.iter().map(|docs| docs.len() as u64).sum();
    let before_segments = set.len();

    let index_uuid = store.index_uuid();
    let shard_id = store.shard_id();
    let paths = store.paths().clone();
    let output_id = Uuid::new_v4();
    let output_path = paths.segment_path(output_id);

    let output = blocking::offload_result(SITE_MERGE_REWRITE, move || {
        let Some((reader, bytes)) = build_merged_segment(
            output_id,
            index_uuid,
            shard_id,
            local_checkpoint,
            &chosen,
            &live,
            &output_path,
        )?
        else {
            return Ok(None);
        };
        Ok::<_, StoreError>(Some((Arc::new(reader), bytes)))
    })
    .await
    .map_err(|error| StoreError::Io {
        site: SITE_MERGE_REWRITE,
        detail: error.to_string(),
    })??;

    let mut next = SegmentSet::new(0);
    for reader in &set.segments {
        let id = reader.segment_id();
        if requested.contains(&id) {
            continue;
        }
        next.push(Arc::clone(reader));
        if let Some(level) = set.levels.get(&id) {
            next.set_level(id, *level);
        }
        if let Some(delta) = set.deletes.get(&id) {
            next.set_delete(id, delta.clone());
        }
    }
    let mut new_segment_bytes = 0u64;
    let mut output_uuid = None;
    if let Some((reader, bytes)) = output {
        new_segment_bytes = bytes;
        output_uuid = Some(reader.segment_id());
        next.push(reader);
        next.set_level(output_id, level);
    }

    let store_for_commit = Arc::clone(store);
    let generation = blocking::offload_result(SITE_MERGE_COMMIT, move || {
        store_for_commit.commit_generation(next, local_checkpoint, primary_term)
    })
    .await
    .map_err(|error| StoreError::Io {
        site: SITE_MERGE_COMMIT,
        detail: error.to_string(),
    })??;

    let inputs_for_delete: Vec<Uuid> = inputs.to_vec();
    let paths_for_delete = paths.clone();
    blocking::offload(SITE_MERGE_DELETE, move || {
        for id in inputs_for_delete {
            blocking::remove_file(SITE_MERGE_DELETE, &paths_for_delete.segment_path(id))?;
            blocking::remove_file(SITE_MERGE_DELETE, &paths_for_delete.delete_path(id))?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .map_err(|error| StoreError::Io {
        site: SITE_MERGE_DELETE,
        detail: error.to_string(),
    })??;

    let marker = SearchMarkerRecord::new(SearchMarker::Merge, generation, local_checkpoint);
    store.marker(&marker, now_stamp()).await?;

    let after_segments = store.pin().len();
    Ok(MergeReport {
        generation,
        inputs: inputs.to_vec(),
        output: output_uuid,
        level,
        before_segments,
        after_segments,
        before_bytes,
        after_bytes: new_segment_bytes,
        reclaimed_bytes: before_bytes.saturating_sub(new_segment_bytes),
        live_docs,
        deleted_docs_expunged,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Build the merged segment image and write it atomically.
///
/// `chosen[i]` is paired with the live docs of that input, in ascending order,
/// which fixes the new doc-id space. Returns `None` when no doc survives (the
/// caller publishes an empty generation).
#[allow(clippy::too_many_arguments)]
fn build_merged_segment(
    output_id: Uuid,
    index_uuid: Uuid,
    shard_id: u32,
    created_lsn: u64,
    chosen: &[Arc<SegmentReader>],
    live: &[Vec<u32>],
    output_path: &std::path::Path,
) -> Result<Option<(SegmentReader, u64)>, StoreError> {
    let new_max: u32 = live
        .iter()
        .map(|docs| docs.len() as u32)
        .fold(0u32, |acc, count| acc.saturating_add(count));
    if new_max == 0 {
        return Ok(None);
    }

    // Per-input old → new doc map.
    let mut remaps: Vec<Vec<Option<u32>>> = Vec::with_capacity(chosen.len());
    let mut next_doc = 0u32;
    for docs in live {
        let max_doc = chosen[remaps.len()].max_doc() as usize;
        let mut map = vec![None; max_doc];
        for doc in docs {
            map[*doc as usize] = Some(next_doc);
            next_doc += 1;
        }
        remaps.push(map);
    }

    let plans = field_plans(chosen)?;
    let mut fields = Vec::with_capacity(plans.len());
    for plan in &plans {
        fields.push(merge_field(plan, chosen, live, &remaps, new_max)?);
    }

    let mut stored = StoredFields::new();
    for (input_index, (reader, docs)) in chosen.iter().zip(live).enumerate() {
        let column = reader.stored()?;
        for old_doc in docs {
            if let Some(bytes) = column.get(*old_doc) {
                let new_doc = remaps[input_index][*old_doc as usize]
                    .expect("live doc has a new id");
                stored.insert(new_doc, bytes.to_vec())?;
            }
        }
    }

    let input = SegmentInput::new(new_max)
        .with_fields(fields)
        .with_stored(stored)
        .with_live(LiveDocs::all_live(new_max));
    let config = SegmentConfig::new(index_uuid, shard_id)
        .with_segment(output_id)
        .with_created_lsn(created_lsn);
    let assembled = crate::seg::assemble_segment(&input, &config).map_err(StoreError::Segment)?;
    blocking::write_atomic(SITE_MERGE_REWRITE, output_path, &assembled.bytes)?;
    let reader = SegmentReader::open(output_path)?;
    Ok(Some((reader, assembled.bytes.len() as u64)))
}

/// One field present in any input.
struct FieldPlan {
    name: String,
    type_id: TypeId,
    flags: FieldFlags,
}

fn field_plans(chosen: &[Arc<SegmentReader>]) -> Result<Vec<FieldPlan>, StoreError> {
    let mut plans: Vec<FieldPlan> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for reader in chosen {
        for field in reader.fields() {
            let FieldEntry {
                type_id, flags, name, ..
            } = field;
            match seen.get(name) {
                Some(index) => {
                    let plan = &mut plans[*index];
                    if plan.type_id != *type_id {
                        return Err(StoreError::Store {
                            detail: format!(
                                "field [{name}] is {:?} in one input and {:?} in another",
                                plan.type_id, type_id
                            ),
                        });
                    }
                    plan.flags = plan.flags | *flags;
                }
                None => {
                    seen.insert(name.clone(), plans.len());
                    plans.push(FieldPlan {
                        name: name.clone(),
                        type_id: *type_id,
                        flags: *flags,
                    });
                }
            }
        }
    }
    Ok(plans)
}

fn merge_field(
    plan: &FieldPlan,
    chosen: &[Arc<SegmentReader>],
    _live: &[Vec<u32>],
    remaps: &[Vec<Option<u32>>],
    new_max: u32,
) -> Result<FieldInput, StoreError> {
    let mut terms: BTreeMap<Vec<u8>, Vec<Posting>> = BTreeMap::new();
    let mut norms: Vec<u32> = vec![0; new_max as usize];
    let mut num_values: Vec<u64> = vec![0; new_max as usize];
    let mut num_present = roaring::RoaringBitmap::new();
    let mut num_width = 0u8;
    let mut sorted_width = 0u8;
    let mut sorted_entries: Vec<SortedEntry> = Vec::new();
    let mut flags = plan.flags;
    let mut has_terms = false;
    let mut has_norms = false;
    let mut has_dv_ord = false;
    let mut has_dv_num = false;
    let mut has_dv_sorted = false;
    let mut vector_dims = 0u32;
    let mut vector_entries: Vec<(u32, Vec<f32>)> = Vec::new();
    // The dictionary-sourced term of each live doc, when the input has DV_ORD.
    let mut ord_terms: Vec<Vec<Option<Vec<u8>>>> = Vec::with_capacity(chosen.len());

    for (reader, map) in chosen.iter().zip(remaps) {
        let Some(fid) = reader.field_id(&plan.name) else {
            ord_terms.push(Vec::new());
            continue;
        };
        let postings = reader.postings(fid)?;
        has_terms |= !postings.is_empty();
        for term in postings.iter() {
            let entry = terms.entry(term.term.clone()).or_default();
            for posting in &term.postings {
                let Some(new_doc) = map.get(posting.doc as usize).copied().flatten() else {
                    continue;
                };
                entry.push(Posting {
                    doc: new_doc,
                    freq: posting.freq,
                    positions: posting.positions.clone(),
                    offsets: posting.offsets.clone(),
                });
            }
        }
        let mut per_doc: Vec<Option<Vec<u8>>> = vec![None; map.len()];
        if let Some(column) = reader.dv_ord(fid)? {
            has_dv_ord = true;
            for (old_doc, new_doc) in map.iter().enumerate() {
                if new_doc.is_none() {
                    continue;
                }
                if let Some(position) = column.position(old_doc as u32) {
                    let term = postings
                        .get(position as usize)
                        .ok_or_else(|| StoreError::Store {
                            detail: format!(
                                "field [{}] DV_ORD position {position} has no dictionary term",
                                plan.name
                            ),
                        })?
                        .term
                        .clone();
                    per_doc[old_doc] = Some(term);
                }
            }
        }
        ord_terms.push(per_doc);
        if let Some(column) = reader.norms(fid)? {
            has_norms = true;
            for (old_doc, new_doc) in map.iter().enumerate() {
                if let Some(new_doc) = *new_doc {
                    norms[new_doc as usize] = column.length(old_doc as u32);
                }
            }
        }
        if let Some(column) = reader.dv_num(fid)? {
            has_dv_num = true;
            if num_width == 0 {
                num_width = column.value_width;
            } else if num_width != column.value_width {
                return Err(StoreError::Store {
                    detail: format!(
                        "field [{}] DV_NUM width {} != {} in another input",
                        plan.name, column.value_width, num_width
                    ),
                });
            }
            for (old_doc, new_doc) in map.iter().enumerate() {
                let Some(new_doc) = *new_doc else { continue };
                if let Some(value) = column.value(old_doc as u32) {
                    num_values[new_doc as usize] = value;
                    num_present.insert(new_doc);
                }
            }
        }
        if let Some(column) = reader.dv_sorted(fid)? {
            has_dv_sorted = true;
            if sorted_width == 0 {
                sorted_width = column.value_width;
            } else if sorted_width != column.value_width {
                return Err(StoreError::Store {
                    detail: format!(
                        "field [{}] DV_SORTED width {} != {} in another input",
                        plan.name, column.value_width, sorted_width
                    ),
                });
            }
            for entry in &column.entries {
                if let Some(new_doc) = map.get(entry.doc as usize).copied().flatten() {
                    sorted_entries.push(SortedEntry {
                        value: entry.value.clone(),
                        doc: new_doc,
                    });
                }
            }
        }
        if let Some(column) = reader.vectors(fid)? {
            if vector_dims == 0 {
                vector_dims = column.dims;
            } else if vector_dims != column.dims {
                return Err(StoreError::Store {
                    detail: format!(
                        "field [{}] VECTOR dims {} != {} in another input",
                        plan.name, column.dims, vector_dims
                    ),
                });
            }
            for (old_doc, new_doc) in map.iter().enumerate() {
                if let Some(new_doc) = *new_doc {
                    if let Some(values) = column.get(old_doc as u32) {
                        vector_entries.push((new_doc, values.to_vec()));
                    }
                }
            }
        }
    }

    let terms: Vec<TermPostings> = terms
        .into_iter()
        .map(|(term, postings)| TermPostings { term, postings })
        .filter(|term| !term.postings.is_empty())
        .collect();

    // Resolve the union dictionary (byte order, same as `terms`) and the new
    // `DV_ORD` ordinals.
    let dv_ord = if has_dv_ord {
        let union: BTreeMap<&[u8], u32> = terms
            .iter()
            .enumerate()
            .map(|(position, term)| (term.term.as_slice(), position as u32))
            .collect();
        let mut ordinals: Vec<Option<u32>> = vec![None; new_max as usize];
        for (input_index, map) in remaps.iter().enumerate() {
            for (old_doc, new_doc) in map.iter().enumerate() {
                let Some(new_doc) = *new_doc else { continue };
                let Some(term) = ord_terms[input_index]
                    .get(old_doc)
                    .and_then(|term| term.as_ref())
                else {
                    continue;
                };
                ordinals[new_doc as usize] =
                    Some(*union.get(term.as_slice()).ok_or_else(|| StoreError::Store {
                        detail: format!(
                            "field [{}] ordinal term is absent from the merged dictionary",
                            plan.name
                        ),
                    })?);
            }
        }
        flags = flags | FieldFlags::DOC_VALUES;
        Some(DvOrd::from_positions(terms.len() as u32, &ordinals)?)
    } else {
        None
    };

    if has_terms {
        flags = flags | FieldFlags::INDEXED;
    }
    if has_norms {
        flags = flags | FieldFlags::NORMS;
    }
    if has_dv_num || has_dv_sorted {
        flags = flags | FieldFlags::DOC_VALUES;
    }

    let dv_num = has_dv_num.then(|| {
        let present = if num_present.len() == u64::from(new_max) {
            None
        } else {
            Some(num_present)
        };
        DvNum::new(num_width, num_values, present)
    });
    let dv_sorted = has_dv_sorted.then(|| {
        sorted_entries.sort_by(|left, right| {
            left.value
                .cmp(&right.value)
                .then_with(|| left.doc.cmp(&right.doc))
        });
        DvSorted {
            value_width: sorted_width,
            entries: sorted_entries,
        }
    });
    let norms = has_norms.then(|| Norms::new(norms));
    let vectors = if vector_entries.is_empty() {
        None
    } else {
        flags = flags | FieldFlags::VECTORS;
        Some(VectorColumn::from_entries(vector_dims, vector_entries)?)
    };

    Ok(FieldInput {
        name: plan.name.clone(),
        type_id: plan.type_id,
        flags,
        terms: has_terms.then_some(terms),
        norms,
        dv_ord,
        dv_num,
        dv_sorted,
        vectors,
    })
}

fn now_stamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::{Posting, SegmentWriter};
    use crate::store::manifest::ShardPaths;
    use crate::store::shard::SegmentSet;
    use crate::store::txn::SearchTxn;
    use spacestorage_storage::SyncMode;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn fixture_fields() -> Vec<FieldInput> {
        let title = vec![
            TermPostings {
                term: b"alpha".to_vec(),
                postings: vec![
                    Posting {
                        doc: 0,
                        freq: 2,
                        positions: vec![0, 1],
                        offsets: vec![(0, 5), (6, 11)],
                    },
                    Posting {
                        doc: 1,
                        freq: 1,
                        positions: vec![0],
                        offsets: vec![(0, 5)],
                    },
                ],
            },
            TermPostings {
                term: b"beta".to_vec(),
                postings: vec![Posting {
                    doc: 2,
                    freq: 1,
                    positions: vec![1],
                    offsets: vec![(6, 10)],
                }],
            },
        ];
        let tag = vec![
            TermPostings {
                term: b"red".to_vec(),
                postings: vec![Posting {
                    doc: 0,
                    freq: 1,
                    ..Posting::default()
                }],
            },
            TermPostings {
                term: b"blue".to_vec(),
                postings: vec![Posting {
                    doc: 2,
                    freq: 1,
                    ..Posting::default()
                }],
            },
        ];
        vec![
            FieldInput::new("title", TypeId::Text)
                .with_terms(title)
                .with_norms(Norms::new(vec![2, 1, 1])),
            FieldInput::new("tag", TypeId::Keyword)
                .with_terms(tag)
                .with_dv_ord(DvOrd::from_positions(2, &[Some(1), None, Some(0)]).unwrap()),
            FieldInput::new("n", TypeId::Long)
                .with_dv_num(DvNum::from_optional(8, &[Some(10), Some(-2), Some(30)]))
                .with_dv_sorted(
                    DvSorted::from_optional(8, &[Some(10), Some(2), Some(30)]).unwrap(),
                ),
        ]
    }

    fn segment_bytes(index: Uuid, shard: u32, id: Uuid) -> Vec<u8> {
        let stored = StoredFields::from_entries([
            (0, br#"{"title":"alpha alpha","tag":"red","n":10}"#.to_vec()),
            (1, br#"{"title":"alpha","n":-2}"#.to_vec()),
            (2, br#"{"title":"beta","tag":"blue","n":30}"#.to_vec()),
        ])
        .unwrap();
        SegmentWriter::new(
            SegmentConfig::new(index, shard)
                .with_segment(id)
                .with_created_lsn(1),
        )
        .max_doc(3)
        .doc_count(3)
        .field(fixture_fields()[0].clone())
        .field(fixture_fields()[1].clone())
        .field(fixture_fields()[2].clone())
        .stored(stored)
        .live(LiveDocs::all_live(3))
        .assemble()
        .unwrap()
        .bytes
    }

    async fn store_with_segments(
        count: usize,
    ) -> (tempfile::TempDir, Arc<ShardStore>, Vec<Uuid>) {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = Arc::new(
            ShardStore::create(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
                .await
                .unwrap(),
        );
        let mut set = SegmentSet::new(0);
        let mut ids = Vec::new();
        for _ in 0..count {
            let id = Uuid::now_v7();
            let bytes = segment_bytes(index, 0, id);
            blocking::write_atomic("segment_write", &paths.segment_path(id), &bytes).unwrap();
            set.push(Arc::new(SegmentReader::open(&paths.segment_path(id)).unwrap()));
            ids.push(id);
        }
        store.commit_generation(set, 1, 1).unwrap();
        (dir, store, ids)
    }

    #[test]
    fn a_full_tier_is_selected_and_an_oversized_group_is_not_admitted() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        // In-memory readers are enough for selection; their bytes are real.
        let mut set = SegmentSet::new(1);
        for _ in 0..8 {
            let id = Uuid::now_v7();
            let bytes = segment_bytes(index, 0, id);
            set.push(Arc::new(SegmentReader::from_bytes(bytes).unwrap()));
        }
        let policy = MergePolicy::default();
        let selection = policy.select(&set, false).expect("a full tier");
        assert_eq!(selection.inputs.len(), 8);
        assert_eq!(selection.level, 1);
        assert!(selection.projected_live > 0);

        // A bound below one segment admits nothing.
        let tiny = MergePolicy {
            max_merged_segment: 1,
            ..MergePolicy::default()
        };
        assert!(tiny.select(&set, false).is_none());

        // A bound that fits exactly two inputs shrinks the group to two.
        let one = set.segments[0].metadata(0).bytes;
        let tight = MergePolicy {
            max_merged_segment: one * 2,
            ..MergePolicy::default()
        };
        let selection = tight.select(&set, false).expect("two inputs fit");
        assert_eq!(selection.inputs.len(), 2);
        assert!(selection.projected_bytes <= one * 2);

        let _ = paths;
    }

    #[test]
    fn deletes_above_the_threshold_trigger_a_merge_below_a_full_tier() {
        let dir = tempdir().unwrap();
        let index = Uuid::now_v7();
        let mut set = SegmentSet::new(1);
        for _ in 0..2 {
            let id = Uuid::now_v7();
            let bytes = segment_bytes(index, 0, id);
            set.push(Arc::new(SegmentReader::from_bytes(bytes).unwrap()));
        }
        let first = set.segments[0].segment_id();
        // Two of three docs deleted (66% > 33%) on `first` triggers a merge.
        set.set_delete(first, crate::seg::DeleteDelta::from_docs([0u32, 1]));
        let selection = MergePolicy::default()
            .select(&set, false)
            .expect("deleted docs trigger a merge");
        assert_eq!(selection.inputs.len(), 2, "the whole tier is merged");
    }

    #[tokio::test]
    async fn a_merge_rewrites_live_docs_only_and_applies_the_delete_delta() {
        let (_dir, store, ids) = store_with_segments(2).await;
        let first = ids[0];
        // Delete doc 1 of the first input; the merged output must not carry it.
        store
            .apply_delete_delta(first, crate::seg::DeleteDelta::from_docs([1u32]), 2, 1)
            .unwrap();
        let before = store.pin();
        let before_bytes: u64 = before
            .segments
            .iter()
            .map(|reader| reader.metadata(0).bytes)
            .sum::<u64>()
            + before
                .deletes
                .values()
                .map(|delta| delta.encode().unwrap().len() as u64)
                .sum::<u64>();

        let report = merge_segments(&store, &ids, 1, 3, 1).await.unwrap();
        assert_eq!(report.before_segments, 2);
        assert_eq!(report.after_segments, 1);
        assert_eq!(report.live_docs, 5);
        assert_eq!(report.deleted_docs_expunged, 1);
        assert_eq!(report.before_bytes, before_bytes);
        assert!(report.after_bytes < report.before_bytes);
        assert_eq!(report.reclaimed_bytes, report.before_bytes - report.after_bytes);

        let set = store.pin();
        assert_eq!(set.len(), 1);
        assert_eq!(set.num_docs(), 5);
        let reader = set.segments[0].clone();
        assert_eq!(set.level_of(reader.segment_id()), 1);
        assert!(reader.live().iter().count() == 5);
        for doc in 0..reader.max_doc() {
            assert!(reader.is_live(doc), "doc {doc} is live after the merge");
        }
        // The delete delta is not carried over: the rewrite baked it in.
        assert!(set.deletes.is_empty());

        // Terms, postings and doc values are remapped, not copied verbatim.
        let title = reader.field_id("title").unwrap();
        let postings = reader.postings(title).unwrap();
        let alpha = postings
            .iter()
            .find(|term| term.term == b"alpha")
            .expect("alpha survives");
        assert_eq!(alpha.postings.len(), 3, "all surviving alpha docs");
        let mut docs: Vec<u32> = alpha.postings.iter().map(|posting| posting.doc).collect();
        docs.sort_unstable();
        assert_eq!(docs, vec![0, 2, 3]);
        assert_eq!(alpha.postings[0].positions, vec![0, 1]);

        let tag = reader.field_id("tag").unwrap();
        let ord = reader.dv_ord(tag).unwrap().unwrap();
        let tag_terms = reader.postings(tag).unwrap();
        assert_eq!(tag_terms[ord.position(0).unwrap() as usize].term, b"red".to_vec());
        assert_eq!(tag_terms[ord.position(4).unwrap() as usize].term, b"blue".to_vec());

        let n = reader.field_id("n").unwrap();
        let num = reader.dv_num(n).unwrap().unwrap();
        assert_eq!(num.value(0), Some(10));
        assert_eq!(num.value(4), Some(30));
        let sorted = reader.dv_sorted(n).unwrap().unwrap();
        assert_eq!(sorted.value_width, 8);
        assert_eq!(sorted.len(), 5);

        let stored = reader.stored().unwrap();
        assert_eq!(stored.len(), 5);
        assert_eq!(
            stored.get(0).unwrap(),
            br#"{"title":"alpha alpha","tag":"red","n":10}"#
        );

        // The manifest carries the merged level and the input files are gone.
        let manifest = store.manifest();
        assert_eq!(manifest.segments.len(), 1);
        assert_eq!(manifest.segments[0].level, 1);
        assert_eq!(manifest.generation, 3);
        for id in &ids {
            assert!(!store.paths().segment_path(*id).exists());
            assert!(!store.paths().delete_path(*id).exists());
        }

        // A refresh-style WAL transaction is not required for a merge; the
        // marker records it.
        let state = crate::store::recovery::read_wal_state(store.paths(), store.index_uuid())
            .unwrap();
        assert!(state
            .markers
            .iter()
            .any(|marker| marker.marker.marker == SearchMarker::Merge));
    }

    #[tokio::test]
    async fn a_fully_deleted_merge_publishes_an_empty_generation() {
        let (_dir, store, ids) = store_with_segments(2).await;
        for id in &ids {
            store
                .apply_delete_delta(*id, crate::seg::DeleteDelta::from_docs([0u32, 1, 2]), 2, 1)
                .unwrap();
        }
        let report = merge_segments(&store, &ids, 1, 3, 1).await.unwrap();
        assert_eq!(report.live_docs, 0);
        assert_eq!(report.deleted_docs_expunged, 6);
        assert!(report.output.is_none());
        assert_eq!(report.after_segments, 0);
        assert_eq!(store.pin().len(), 0);
        assert_eq!(store.pin().num_docs(), 0);
        for id in &ids {
            assert!(!store.paths().segment_path(*id).exists());
        }
    }

    #[tokio::test]
    async fn a_merge_refuses_a_missing_input_and_keeps_the_generation() {
        let (_dir, store, ids) = store_with_segments(2).await;
        let generation = store.generation();
        let error = merge_segments(&store, &[ids[0], Uuid::now_v7()], 1, 3, 1)
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::SegmentMissing { .. }));
        assert_eq!(store.generation(), generation);
        assert_eq!(store.pin().len(), 2);
        let _ = SearchTxn::index("a", 1, 1, b"{}".to_vec());
    }
}
