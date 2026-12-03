//! Score projection (`T134`; `FR-OS-807`).
//!
//! The `020` engine reports the **metric-native** value: Euclid distance
//! (smaller is better), inner product (larger is better, unbounded) and cosine
//! similarity (larger is better, `[-1, 1]`). The dialect reports one
//! larger-is-better `_score` in `[0, 1]`, so this module is the only place that
//! turns one into the other:
//!
//! | `space_type` | native value | `_score` |
//! |---|---|---|
//! | `l2` / `euclid` | distance `d` | `1 / (1 + d)` |
//! | `inner_product` | dot product | `(1 + dot) / 2` |
//! | `cosine` | cosine similarity | `(1 + cos) / 2` |
//!
//! Every formula is strictly monotone in the native value, so the engine's
//! ordering is preserved exactly — the projection never reorders `020` hits.
//! `max_distance`/`radius` compares the **native** metric distance (the value a
//! caller can reason about), which [`radius_distance`] derives from the native
//! score without touching the projection.

use super::field::SpaceType;

/// Project a metric-native score onto the documented `[0, 1]`,
/// larger-is-better `_score`.
pub fn project(space: SpaceType, native: f32) -> f32 {
    let projected = match space {
        // `1/(1+d)` is already in `(0, 1]` for `d >= 0`; a negative distance
        // would be a corrupt metric value, so clamp rather than invert the
        // ordering.
        SpaceType::L2 => 1.0 / (1.0 + native.max(0.0)),
        SpaceType::InnerProduct => (1.0 + native) / 2.0,
        SpaceType::Cosine => (1.0 + native) / 2.0,
    };
    projected.clamp(0.0, 1.0)
}

/// The distance a `max_distance`/`radius` bound compares: `l2` distance,
/// `1 - cosine`, or `1 - dot`. All three are `0` for an identical vector and
/// grow as the vectors diverge.
pub fn radius_distance(space: SpaceType, native: f32) -> f32 {
    match space {
        SpaceType::L2 => native.max(0.0),
        SpaceType::Cosine | SpaceType::InnerProduct => (1.0 - native).max(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_projection_stays_in_the_unit_interval() {
        for space in [SpaceType::L2, SpaceType::InnerProduct, SpaceType::Cosine] {
            for native in [-1000.0, -1.0, -0.5, 0.0, 0.5, 1.0, 2.0, 1000.0] {
                let score = project(space, native);
                assert!(
                    (0.0..=1.0).contains(&score),
                    "{space:?} {native} -> {score}"
                );
            }
        }
    }

    #[test]
    fn l2_projection_is_monotone_decreasing_in_distance() {
        let mut previous = f32::INFINITY;
        for distance in [0.0f32, 0.25, 0.5, 1.0, 2.0, 10.0] {
            let score = project(SpaceType::L2, distance);
            assert!(score <= previous, "{distance} -> {score} > {previous}");
            previous = score;
        }
        assert_eq!(project(SpaceType::L2, 0.0), 1.0);
        assert_eq!(project(SpaceType::L2, 1.0), 0.5);
    }

    #[test]
    fn similarity_projections_are_monotone_increasing() {
        for space in [SpaceType::Cosine, SpaceType::InnerProduct] {
            let mut previous = f32::NEG_INFINITY;
            for native in [-1.0f32, -0.5, 0.0, 0.5, 1.0] {
                let score = project(space, native);
                assert!(score >= previous, "{space:?} {native} -> {score}");
                previous = score;
            }
            assert_eq!(project(space, 0.0), 0.5);
            assert_eq!(project(space, 1.0), 1.0);
            assert_eq!(project(space, -1.0), 0.0);
        }
    }

    #[test]
    fn radius_distance_matches_the_documented_metric() {
        assert_eq!(radius_distance(SpaceType::L2, 0.75), 0.75);
        assert!((radius_distance(SpaceType::Cosine, 0.75) - 0.25).abs() < 1e-6);
        assert!((radius_distance(SpaceType::InnerProduct, -1.0) - 2.0).abs() < 1e-6);
        // Identical vectors are distance 0: `l2` reports 0, the two
        // similarity metrics report 1.
        assert_eq!(radius_distance(SpaceType::L2, 0.0), 0.0);
        for space in [SpaceType::InnerProduct, SpaceType::Cosine] {
            assert!(radius_distance(space, 1.0) <= f32::EPSILON, "{space:?}");
        }
    }
}
