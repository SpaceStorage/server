//! Named time-series errors (021 R23).
//!
//! Every refusal is a distinct variant with a stable name and the offending
//! element in the rendered message. There is no success-shaped variant and no
//! generic catch-all, so an operation can only report success by returning
//! `Ok`, never by returning an error value that reads like one (`021` FR-006).

/// A named time-series refusal. The `Display` prefix is stable and asserted by
/// conformance; callers may match on the variant but should not parse the text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimeseriesError {
    /// A sample timestamp lies outside the container's accepted bounds.
    #[error("timestamp_out_of_range: ts={ts} oldest={oldest} newest={newest}")]
    TimestampOutOfRange { ts: i64, oldest: i64, newest: i64 },
    /// An out-of-order sample was rejected by the container's out-of-order policy.
    #[error("rejected_out_of_order: ts={ts} newest={newest}")]
    RejectedOutOfOrder { ts: i64, newest: i64 },
    /// The dedup rule refused a duplicate `(series, ts)` sample.
    #[error("duplicate_sample: series={series} ts={ts}")]
    DuplicateSample { series: String, ts: i64 },
    /// A label matcher did not parse under the anchored Prometheus grammar.
    #[error("invalid_matcher: matcher={matcher} reason={reason}")]
    InvalidMatcher { matcher: String, reason: String },
    /// The requested window is not one the engine supports.
    #[error("unsupported_window: window={window} supported={supported}")]
    UnsupportedWindow { window: String, supported: String },
    /// A rollup rule's resolution collides with an existing rule or the reserved
    /// label value.
    #[error("rollup_resolution_conflict: label={label} resolution={resolution}")]
    RollupResolutionConflict { label: String, resolution: String },
    /// A user-supplied label is reserved by the engine.
    #[error("reserved_label: label={label}")]
    ReservedLabel { label: String },
    /// The operation is not in the container type's registered operation set.
    #[error("not_supported_by_type: type={ty} op={op}")]
    NotSupportedByType { ty: String, op: String },
    /// The encoding does not cover the field's data kind.
    #[error(
        "encoding_not_applicable: encoding={encoding} data_kind={data_kind} applicable={applicable}"
    )]
    EncodingNotApplicable {
        encoding: String,
        data_kind: String,
        applicable: String,
    },
    /// Two different series produced the same series id.
    #[error("series_id_collision: series_id={series_id}")]
    SeriesIdCollision { series_id: u64 },
    /// A `PromQL` / `MetricsQL` construct outside the pinned fence.
    #[error("unimplemented_construct: dialect={dialect} construct={construct}")]
    UnimplementedConstruct { dialect: String, construct: String },
    /// A malformed query: the lexer/parser could not build an AST. Additive to
    /// the R23 core list like [`Self::InvalidName`]; the offending construct,
    /// the reason and the position are all named (`021` T084).
    #[error(
        "promql_syntax: line={line} column={column} offset={offset} construct={construct} reason={reason}"
    )]
    PromqlSyntax {
        construct: String,
        reason: String,
        offset: usize,
        line: u32,
        column: u32,
    },
    /// A vector-matching violation: a cardinality clash, `bool` combined with
    /// `group_*`, or `group_*` on a set operator. Additive to the R23 core list
    /// like [`Self::InvalidName`]; the operator and offending label set are
    /// named (`021` T065; FR-061).
    #[error("vector_match: op={op} labels={labels} reason={reason}")]
    VectorMatch {
        op: String,
        labels: String,
        reason: String,
    },
    /// A dialect surface has no mapping for an element.
    #[error("dialect_unsupported: dialect={dialect} element={element}")]
    DialectUnsupported { dialect: String, element: String },
    /// More than one container matches a write/query route.
    #[error("ambiguous_route: container={container} candidates={candidates}")]
    AmbiguousRoute {
        container: String,
        candidates: String,
    },
    /// No container matches a write/query route.
    #[error("route_not_found: container={container}")]
    RouteNotFound { container: String },
    /// A peer speaks a wire version this build cannot negotiate.
    #[error("unsupported_wire_version: have={have} need={need}")]
    UnsupportedWireVersion { have: u32, need: u32 },
    /// The principal lacks the admin right an operation requires. Both the
    /// operation and the missing right are named (`021` FR-121;
    /// contracts/prometheus-http §6).
    #[error("admin_right_missing: operation={operation} right={right}")]
    AdminRightMissing { operation: String, right: String },
    /// A written value does not match the value field's declared domain. This is
    /// the `003` FR-043 refusal ("rejected naming the constraint, nothing
    /// stored") for the time-series write path; it is additive to the R23
    /// taxonomy above, exactly as `020` added `VectorDimensionOutOfRange`.
    #[error("value_domain_mismatch: field={field} domain={domain} value_kind={value_kind}")]
    ValueDomainMismatch {
        field: String,
        domain: String,
        value_kind: String,
    },
    /// A sample carries a trace exemplar while the container has not opted into
    /// exemplar storage (`021` US7; the `exemplars` option). The write is refused
    /// rather than silently dropping the exemplar, and nothing is stored.
    #[error("exemplar_storage_disabled: ts={ts}")]
    ExemplarStorageDisabled { ts: i64 },
    /// A metric or label name violates the Prometheus naming rules (`021`
    /// FR-025). Additive to R23 for the same reason as
    /// [`Self::ValueDomainMismatch`]; the offending element is named.
    #[error("invalid_name: element={element} name={name} reason={reason}")]
    InvalidName {
        element: String,
        name: String,
        reason: String,
    },
    /// An `aggregate_window` result would silently drop a group because the
    /// output-series `limit` is too small. Additive to the R23 core list, like
    /// [`Self::InvalidName`]; `limit` is an output cap, never a silent truncation
    /// (`021` contracts §2).
    #[error("limit_exceeded: limit={limit} produced={produced}")]
    LimitExceeded { limit: usize, produced: usize },
    /// A durable artifact could not be read or written: a part file, a footer, a
    /// manifest. Additive to the R23 taxonomy like [`Self::InvalidName`] — a
    /// storage failure is not a semantic refusal of the request, and it always
    /// names the artifact and the reason (`021` T134–T136).
    #[error("storage_error: {detail}")]
    Storage { detail: String },
    /// A partition-scoped write carried a sample outside the partition it targets
    /// (`021` T195). Additive to the R23 taxonomy like [`Self::InvalidName`]; the
    /// partition and the offending timestamp are both named and nothing is
    /// stored, so a shard can never silently absorb a sample it does not own.
    #[error("outside_partition_scope: partition={partition} ts={ts}")]
    OutsidePartitionScope { partition: String, ts: i64 },
    /// A distribution declaration is internally unsatisfiable (`021` T196). The
    /// field and the reason are named; the declaration never reaches placement.
    /// Validation is about the declaration itself (for example a write quorum of
    /// `TWO` on a replication factor of one), not about the cluster, so it cannot
    /// be mistaken for a redefinition of `004` placement.
    #[error("invalid_distribution: field={field} reason={reason}")]
    InvalidDistribution { field: String, reason: String },
    /// A declared read/write quorum was not met, so the operation produced no
    /// acknowledgement and no result (`021` T190/T192). The level, the required
    /// and achieved counts, and the `quorum_domain` are named. The count is never
    /// clamped to the live replica set: a `TWO` declaration stays `TWO`
    /// (`004` FR-006 semantics, reused, not redefined).
    #[error(
        "consistency_unmet: level={level} required={required} achieved={achieved} domain={domain}"
    )]
    ConsistencyUnmet {
        level: String,
        required: u32,
        achieved: u32,
        domain: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_refusals() -> Vec<(TimeseriesError, &'static str, &'static str)> {
        vec![
            (
                TimeseriesError::TimestampOutOfRange {
                    ts: 10,
                    oldest: 100,
                    newest: 200,
                },
                "timestamp_out_of_range",
                "10",
            ),
            (
                TimeseriesError::RejectedOutOfOrder { ts: 5, newest: 9 },
                "rejected_out_of_order",
                "5",
            ),
            (
                TimeseriesError::DuplicateSample {
                    series: "cpu{a=b}".into(),
                    ts: 7,
                },
                "duplicate_sample",
                "cpu{a=b}",
            ),
            (
                TimeseriesError::InvalidMatcher {
                    matcher: "host=~[".into(),
                    reason: "unclosed character class".into(),
                },
                "invalid_matcher",
                "host=~[",
            ),
            (
                TimeseriesError::UnsupportedWindow {
                    window: "7d".into(),
                    supported: "1m,5m,1h".into(),
                },
                "unsupported_window",
                "7d",
            ),
            (
                TimeseriesError::RollupResolutionConflict {
                    label: "resolution".into(),
                    resolution: "5m".into(),
                },
                "rollup_resolution_conflict",
                "5m",
            ),
            (
                TimeseriesError::ReservedLabel {
                    label: "resolution".into(),
                },
                "reserved_label",
                "resolution",
            ),
            (
                TimeseriesError::NotSupportedByType {
                    ty: "timeseries".into(),
                    op: "vacuum".into(),
                },
                "not_supported_by_type",
                "vacuum",
            ),
            (
                TimeseriesError::EncodingNotApplicable {
                    encoding: "delta".into(),
                    data_kind: "float".into(),
                    applicable: "plain,gorilla".into(),
                },
                "encoding_not_applicable",
                "plain,gorilla",
            ),
            (
                TimeseriesError::SeriesIdCollision {
                    series_id: 0xdead_beef,
                },
                "series_id_collision",
                "3735928559",
            ),
            (
                TimeseriesError::UnimplementedConstruct {
                    dialect: "prometheus".into(),
                    construct: "holt_winters".into(),
                },
                "unimplemented_construct",
                "holt_winters",
            ),
            (
                TimeseriesError::DialectUnsupported {
                    dialect: "cassandra".into(),
                    element: "CREATE MATERIALIZED VIEW".into(),
                },
                "dialect_unsupported",
                "CREATE MATERIALIZED VIEW",
            ),
            (
                TimeseriesError::AmbiguousRoute {
                    container: "metrics".into(),
                    candidates: "ts-a,ts-b".into(),
                },
                "ambiguous_route",
                "ts-a,ts-b",
            ),
            (
                TimeseriesError::RouteNotFound {
                    container: "metrics".into(),
                },
                "route_not_found",
                "metrics",
            ),
            (
                TimeseriesError::UnsupportedWireVersion { have: 1, need: 2 },
                "unsupported_wire_version",
                "have=1",
            ),
            (
                TimeseriesError::AdminRightMissing {
                    operation: "delete_series".into(),
                    right: "admin_tsdb".into(),
                },
                "admin_right_missing",
                "delete_series",
            ),
        ]
    }

    #[test]
    fn the_taxonomy_has_sixteen_distinct_named_refusals() {
        let refusals = all_refusals();
        assert_eq!(refusals.len(), 16);

        let mut names: Vec<&'static str> = Vec::new();
        for (error, name, element) in &refusals {
            let rendered = error.to_string();
            assert!(
                rendered.starts_with(name),
                "{name} must render under its stable name, got {rendered}"
            );
            assert!(
                rendered.contains(element),
                "{name} must name the offending element {element}, got {rendered}"
            );
            // Same variant, same text: the message is stable, not formatted noise.
            assert_eq!(rendered, error.to_string());
            names.push(name);
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 16, "every variant owns a distinct name");
    }

    #[test]
    fn no_refusal_can_be_constructed_as_a_success() {
        // A refusal is a `std::error::Error` and never a source-bearing wrapper
        // that a caller could treat as an accepted write.
        fn assert_error<E: std::error::Error + Send + Sync + 'static>(_: &E) {}
        for (error, _, _) in all_refusals() {
            assert_error(&error);
            assert!(std::error::Error::source(&error).is_none());
            assert!(!error.to_string().is_empty());
        }

        // `Result<(), TimeseriesError>` is the only success channel.
        let success: Result<(), TimeseriesError> = Ok(());
        assert!(success.is_ok());
        let refused: Result<(), TimeseriesError> = Err(TimeseriesError::RouteNotFound {
            container: "metrics".into(),
        });
        assert!(refused.is_err());
    }

    #[test]
    fn not_supported_names_both_the_type_and_the_operation() {
        let error = TimeseriesError::NotSupportedByType {
            ty: "timeseries_segment".into(),
            op: "retention_apply".into(),
        };
        let rendered = error.to_string();
        assert!(rendered.contains("timeseries_segment"));
        assert!(rendered.contains("retention_apply"));
    }

    #[test]
    fn additive_write_refusals_name_the_field_and_the_constraint() {
        // `003` FR-043: a value that violates a declared constraint is rejected
        // naming the constraint (additive to the R23 sixteen).
        let mismatch = TimeseriesError::ValueDomainMismatch {
            field: "value".into(),
            domain: "float64".into(),
            value_kind: "str".into(),
        };
        let rendered = mismatch.to_string();
        assert!(rendered.starts_with("value_domain_mismatch"));
        assert!(rendered.contains("field=value"));
        assert!(rendered.contains("domain=float64"));
        assert!(rendered.contains("value_kind=str"));

        // `021` FR-025: an invalid metric/label name is refused naming it.
        let invalid = TimeseriesError::InvalidName {
            element: "label".into(),
            name: "host-name".into(),
            reason: "must match [a-zA-Z_][a-zA-Z0-9_]*".into(),
        };
        let rendered = invalid.to_string();
        assert!(rendered.starts_with("invalid_name"));
        assert!(rendered.contains("name=host-name"));
        assert!(rendered.contains("element=label"));

        // `021` contracts §2: an output `limit` that would drop a group is a
        // named refusal, never a silent truncation.
        let limited = TimeseriesError::LimitExceeded {
            limit: 2,
            produced: 5,
        };
        let rendered = limited.to_string();
        assert!(rendered.starts_with("limit_exceeded"));
        assert!(rendered.contains("limit=2"));
        assert!(rendered.contains("produced=5"));
    }

    /// T195/T196/T190/T192 (`021` US6): the distribution refusals are additive to
    /// the R23 core sixteen and each names its offending element.
    #[test]
    fn additive_distribution_refusals_name_the_partition_and_the_declaration() {
        let outside = TimeseriesError::OutsidePartitionScope {
            partition: "epoch:12".into(),
            ts: 999,
        };
        let rendered = outside.to_string();
        assert!(rendered.starts_with("outside_partition_scope"));
        assert!(rendered.contains("partition=epoch:12"));
        assert!(rendered.contains("ts=999"));

        let invalid = TimeseriesError::InvalidDistribution {
            field: "write_quorum".into(),
            reason: "required acks 2 exceed replication factor 1".into(),
        };
        let rendered = invalid.to_string();
        assert!(rendered.starts_with("invalid_distribution"));
        assert!(rendered.contains("field=write_quorum"));
        assert!(rendered.contains("replication factor 1"));

        let unmet = TimeseriesError::ConsistencyUnmet {
            level: "TWO".into(),
            required: 2,
            achieved: 1,
            domain: "lab".into(),
        };
        let rendered = unmet.to_string();
        assert!(rendered.starts_with("consistency_unmet"));
        assert!(rendered.contains("level=TWO"));
        assert!(rendered.contains("required=2"));
        assert!(rendered.contains("achieved=1"));
        assert!(rendered.contains("domain=lab"));
    }
}
