//! Capability descriptors for the six time-series operations (021 FR-005).
//!
//! Answered entirely from metadata: no catalog read, no store access. The four
//! read/rollup ops declare `Ordering::ByTime`; `append` and `retention_apply` do
//! not claim an ordering.

use spacestorage_types::{CostClass, OpKind, OperationSpec, Ordering};

/// The six `timeseries` operations, in declared order.
pub const TIMESERIES_OPERATIONS: &[&str] = &[
    "append",
    "range",
    "aggregate_window",
    "downsample",
    "retention_apply",
    "last",
];

/// Capability descriptors for the six operations (`021` contract §6).
pub const TIMESERIES_OPERATION_SPECS: &[OperationSpec] = &[
    OperationSpec {
        name: "append",
        kind: OpKind::Write,
        inputs: &["timeseries/append_args"],
        outputs: &["ack"],
        native: true,
        ordering: Ordering::None,
        filtering: false,
        cost_class: CostClass::Cheap,
    },
    OperationSpec {
        name: "range",
        kind: OpKind::Read,
        inputs: &["selector"],
        outputs: &["timeseries/range_result"],
        native: true,
        ordering: Ordering::ByTime,
        filtering: true,
        cost_class: CostClass::Log,
    },
    OperationSpec {
        name: "aggregate_window",
        kind: OpKind::Read,
        inputs: &["timeseries/aggregate_args"],
        outputs: &["timeseries/range_result"],
        native: true,
        ordering: Ordering::ByTime,
        filtering: true,
        cost_class: CostClass::Linear,
    },
    OperationSpec {
        name: "downsample",
        kind: OpKind::Write,
        inputs: &["timeseries/downsample_args"],
        outputs: &["timeseries/range_result", "timeseries_segment/segment"],
        native: true,
        ordering: Ordering::ByTime,
        filtering: true,
        cost_class: CostClass::Linear,
    },
    OperationSpec {
        name: "retention_apply",
        kind: OpKind::Admin,
        inputs: &["timeseries/retention_args"],
        outputs: &["ack"],
        native: true,
        ordering: Ordering::None,
        filtering: false,
        cost_class: CostClass::Linear,
    },
    OperationSpec {
        name: "last",
        kind: OpKind::Read,
        inputs: &["timeseries/last_args"],
        outputs: &["timeseries/range_result"],
        native: true,
        ordering: Ordering::ByTime,
        filtering: true,
        cost_class: CostClass::Log,
    },
];

/// Look up an operation's capability descriptor without reading data.
pub fn timeseries_operation_spec(name: &str) -> Option<&'static OperationSpec> {
    TIMESERIES_OPERATION_SPECS
        .iter()
        .find(|spec| spec.name.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::{CostClass, OpKind, Ordering};

    #[test]
    fn six_operation_specs_carry_the_full_descriptor() {
        assert_eq!(TIMESERIES_OPERATIONS.len(), 6);
        assert_eq!(TIMESERIES_OPERATION_SPECS.len(), 6);
        for name in TIMESERIES_OPERATIONS {
            let spec = timeseries_operation_spec(name)
                .unwrap_or_else(|| panic!("{name} capability descriptor"));
            assert_eq!(spec.name, *name);
            assert!(spec.native);
            assert!(!spec.inputs.is_empty(), "{name} inputs");
            assert!(!spec.outputs.is_empty(), "{name} outputs");
            // The enum is exhaustive by construction; assert a real class.
            assert!(matches!(
                spec.cost_class,
                CostClass::Cheap | CostClass::Linear | CostClass::Log
            ));
            assert!(matches!(
                spec.kind,
                OpKind::Read | OpKind::Write | OpKind::Admin
            ));
        }
        assert!(timeseries_operation_spec("nope").is_none());
    }

    #[test]
    fn time_ordered_ops_declare_by_time_and_the_rest_declare_none() {
        for name in ["range", "aggregate_window", "downsample", "last"] {
            assert_eq!(
                timeseries_operation_spec(name).unwrap().ordering,
                Ordering::ByTime,
                "{name} must be time-ordered"
            );
        }
        for name in ["append", "retention_apply"] {
            assert_eq!(
                timeseries_operation_spec(name).unwrap().ordering,
                Ordering::None,
                "{name} must not claim an ordering"
            );
        }
        // Filtering ops accept matchers; the two writes do not.
        for name in ["range", "aggregate_window", "downsample", "last"] {
            assert!(timeseries_operation_spec(name).unwrap().filtering);
        }
        assert!(!timeseries_operation_spec("append").unwrap().filtering);
        assert!(
            !timeseries_operation_spec("retention_apply")
                .unwrap()
                .filtering
        );
        // Kinds are the contract's, not guessed per call site.
        assert_eq!(
            timeseries_operation_spec("append").unwrap().kind,
            OpKind::Write
        );
        assert_eq!(
            timeseries_operation_spec("range").unwrap().kind,
            OpKind::Read
        );
        assert_eq!(
            timeseries_operation_spec("retention_apply").unwrap().kind,
            OpKind::Admin
        );
    }

    #[test]
    fn descriptors_are_answered_without_reading_data() {
        // Every field is `'static` metadata: no I/O, no catalog, no store.
        let spec = timeseries_operation_spec("aggregate_window").unwrap();
        assert_eq!(spec.inputs, &["timeseries/aggregate_args"]);
        assert_eq!(spec.outputs, &["timeseries/range_result"]);
        assert_eq!(spec.cost_class, CostClass::Linear);
    }
}
