//! Hybrid score normalization and combination (`T197`; `FR-OS-1502`,
//! `FR-OS-810`).
//!
//! Two independently scored result sets (a lexical phase and a k-NN phase) only
//! become one ranking after each phase is normalized to a common range and the
//! per-document values are combined. The formulas are the documented ones:
//!
//! * `min_max`: `(s - min) / (max - min)`, and `1.0` for every member when
//!   `max == min` (all scores are already equal).
//! * `l2`: `s / sqrt(sum(s^2))`, and `0.0` when the norm is zero.
//! * `arithmetic_mean`: `sum(w_i * s_i) / sum(w_i)`.
//! * `geometric_mean`: `exp(sum(w_i * ln s_i) / sum(w_i))`.
//! * `harmonic_mean`: `sum(w_i) / sum(w_i / s_i)`.
//!
//! A document a phase did not score contributes `0.0` to that phase. The
//! combination uses an epsilon clamp (`1e-12`) so a zero never becomes an
//! infinity or a `NaN`.

use serde_json::Value;

use crate::error::SearchError;

/// The epsilon a zero score is clamped to before a geometric/harmonic combine.
pub const SCORE_EPSILON: f64 = 1e-12;

/// Per-phase normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizationTechnique {
    MinMax,
    L2,
}

impl NormalizationTechnique {
    pub const ALL: [Self; 2] = [Self::MinMax, Self::L2];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MinMax => "min_max",
            Self::L2 => "l2",
        }
    }

    /// Parse the documented technique name (`min-max` is accepted as the same
    /// technique because the OpenSearch body also spells it with a hyphen).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "min_max" | "min-max" => Some(Self::MinMax),
            "l2" => Some(Self::L2),
            _ => None,
        }
    }
}

/// How normalized phase scores become one score.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CombinationTechnique {
    ArithmeticMean,
    GeometricMean,
    HarmonicMean,
}

impl CombinationTechnique {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ArithmeticMean => "arithmetic_mean",
            Self::GeometricMean => "geometric_mean",
            Self::HarmonicMean => "harmonic_mean",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "arithmetic_mean" | "arithmetic" => Some(Self::ArithmeticMean),
            "geometric_mean" | "geometric" => Some(Self::GeometricMean),
            "harmonic_mean" | "harmonic" => Some(Self::HarmonicMean),
            _ => None,
        }
    }
}

/// One `normalization-processor`: how each phase is normalized and how the
/// phases are combined.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizationPlan {
    pub normalization: NormalizationTechnique,
    pub combination: CombinationTechnique,
    /// One weight per phase, in phase order (`[lexical, knn]`); when empty the
    /// combination is the unweighted mean.
    pub weights: Vec<f64>,
}

impl Default for NormalizationPlan {
    fn default() -> Self {
        Self {
            normalization: NormalizationTechnique::MinMax,
            combination: CombinationTechnique::ArithmeticMean,
            weights: Vec::new(),
        }
    }
}

impl NormalizationPlan {
    /// Parse the processor body:
    ///
    /// ```json
    /// {
    ///   "normalization": {"technique": "min_max"},
    ///   "combination": {"technique": "arithmetic_mean",
    ///                   "parameters": {"weights": [0.7, 0.3]}}
    /// }
    /// ```
    pub fn from_json(value: &Value) -> Result<Self, SearchError> {
        let object = value.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: "[normalization-processor] body must be an object".into(),
        })?;
        let mut plan = Self::default();
        if let Some(normalization) = object.get("normalization") {
            let body = normalization.as_object().ok_or_else(|| {
                SearchError::IllegalArgument {
                    reason: "[normalization-processor.normalization] must be an object".into(),
                }
            })?;
            if let Some(technique) = body.get("technique") {
                let name = technique.as_str().ok_or_else(|| SearchError::IllegalArgument {
                    reason: "[normalization.technique] must be a string".into(),
                })?;
                plan.normalization = NormalizationTechnique::parse(name).ok_or_else(|| {
                    SearchError::IllegalArgument {
                        reason: format!(
                            "[normalization_technique] [{name}] is not one of {}",
                            NormalizationTechnique::ALL
                                .iter()
                                .map(|technique| technique.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    }
                })?;
            }
        }
        if let Some(combination) = object.get("combination") {
            let body = combination.as_object().ok_or_else(|| SearchError::IllegalArgument {
                reason: "[normalization-processor.combination] must be an object".into(),
            })?;
            if let Some(technique) = body.get("technique") {
                let name = technique.as_str().ok_or_else(|| SearchError::IllegalArgument {
                    reason: "[combination.technique] must be a string".into(),
                })?;
                plan.combination = CombinationTechnique::parse(name).ok_or_else(|| {
                    SearchError::IllegalArgument {
                        reason: format!(
                            "[combination_technique] [{name}] is not one of \
                             arithmetic_mean, geometric_mean, harmonic_mean"
                        ),
                    }
                })?;
            }
            if let Some(parameters) = body.get("parameters") {
                let parameters = parameters.as_object().ok_or_else(|| {
                    SearchError::IllegalArgument {
                        reason: "[combination.parameters] must be an object".into(),
                    }
                })?;
                if let Some(weights) = parameters.get("weights") {
                    plan.weights = parse_weights(weights)?;
                }
            }
        }
        Ok(plan)
    }

    pub fn to_json(&self) -> Value {
        let mut combination = serde_json::json!({
            "technique": self.combination.as_str(),
        });
        if !self.weights.is_empty() {
            combination
                .as_object_mut()
                .expect("object")
                .insert("parameters".into(), serde_json::json!({"weights": self.weights}));
        }
        serde_json::json!({
            "normalization": {"technique": self.normalization.as_str()},
            "combination": combination,
        })
    }

    /// The weight of the phase at `position`, defaulting to `1.0`.
    pub fn weight(&self, position: usize) -> f64 {
        self.weights.get(position).copied().unwrap_or(1.0)
    }
}

fn parse_weights(value: &Value) -> Result<Vec<f64>, SearchError> {
    let list = value.as_array().ok_or_else(|| SearchError::IllegalArgument {
        reason: "[combination.parameters.weights] must be an array of numbers".into(),
    })?;
    let mut weights = Vec::with_capacity(list.len());
    for entry in list {
        let weight = entry.as_f64().ok_or_else(|| SearchError::IllegalArgument {
            reason: "[combination.parameters.weights] entries must be numbers".into(),
        })?;
        if weight < 0.0 || !weight.is_finite() {
            return Err(SearchError::IllegalArgument {
                reason: "[combination.parameters.weights] entries must be finite and \
                         non-negative"
                    .into(),
            });
        }
        weights.push(weight);
    }
    Ok(weights)
}

/// Normalize one phase's scores in place.
pub fn normalize(values: &mut [f64], technique: NormalizationTechnique) {
    match technique {
        NormalizationTechnique::MinMax => {
            let mut minimum = f64::INFINITY;
            let mut maximum = f64::NEG_INFINITY;
            for value in values.iter() {
                minimum = minimum.min(*value);
                maximum = maximum.max(*value);
            }
            if minimum == f64::INFINITY {
                return;
            }
            let span = maximum - minimum;
            if span.abs() <= f64::EPSILON {
                // Every score is already equal: all normalize to 1.0.
                for value in values.iter_mut() {
                    *value = 1.0;
                }
                return;
            }
            for value in values.iter_mut() {
                *value = (*value - minimum) / span;
            }
        }
        NormalizationTechnique::L2 => {
            let norm = values.iter().map(|value| value * value).sum::<f64>().sqrt();
            if norm <= f64::EPSILON {
                for value in values.iter_mut() {
                    *value = 0.0;
                }
                return;
            }
            for value in values.iter_mut() {
                *value /= norm;
            }
        }
    }
}

/// Combine one document's normalized phase scores into one score.
pub fn combine(
    values: &[f64],
    weights: &[f64],
    technique: CombinationTechnique,
) -> f64 {
    let weight_of = |position: usize| weights.get(position).copied().unwrap_or(1.0);
    match technique {
        CombinationTechnique::ArithmeticMean => {
            let total: f64 = values.iter().enumerate().map(|(i, v)| weight_of(i) * v).sum();
            let divisor: f64 = (0..values.len()).map(weight_of).sum();
            if divisor <= 0.0 {
                0.0
            } else {
                total / divisor
            }
        }
        CombinationTechnique::GeometricMean => {
            let total: f64 = values
                .iter()
                .enumerate()
                .map(|(i, v)| weight_of(i) * v.max(SCORE_EPSILON).ln())
                .sum();
            let divisor: f64 = (0..values.len()).map(weight_of).sum();
            if divisor <= 0.0 {
                0.0
            } else {
                (total / divisor).exp()
            }
        }
        CombinationTechnique::HarmonicMean => {
            let numerator: f64 = (0..values.len()).map(weight_of).sum();
            let denominator: f64 = values
                .iter()
                .enumerate()
                .map(|(i, v)| weight_of(i) / v.max(SCORE_EPSILON))
                .sum();
            if denominator <= 0.0 {
                0.0
            } else {
                numerator / denominator
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(left: f64, right: f64) {
        assert!(
            (left - right).abs() < 1e-9,
            "expected {right}, got {left}"
        );
    }

    #[test]
    fn min_max_maps_the_range_and_equal_scores_to_one() {
        let mut values = vec![2.0, 4.0, 6.0];
        normalize(&mut values, NormalizationTechnique::MinMax);
        assert_eq!(values, vec![0.0, 0.5, 1.0]);

        let mut equal = vec![3.0, 3.0];
        normalize(&mut equal, NormalizationTechnique::MinMax);
        assert_eq!(equal, vec![1.0, 1.0]);
    }

    #[test]
    fn l2_divides_by_the_euclidean_norm() {
        let mut values = vec![3.0, 4.0];
        normalize(&mut values, NormalizationTechnique::L2);
        approx(values[0], 0.6);
        approx(values[1], 0.8);

        let mut zero = vec![0.0, 0.0];
        normalize(&mut zero, NormalizationTechnique::L2);
        assert_eq!(zero, vec![0.0, 0.0]);
    }

    #[test]
    fn combination_formulas_match_the_documented_means() {
        let values = [4.0, 9.0];
        let weights = [1.0, 1.0];
        approx(combine(&values, &weights, CombinationTechnique::ArithmeticMean), 6.5);
        approx(combine(&values, &weights, CombinationTechnique::GeometricMean), 6.0);
        approx(
            combine(&values, &weights, CombinationTechnique::HarmonicMean),
            72.0 / 13.0,
        );

        // Weighted arithmetic is sum(w*s)/sum(w), not a plain mean.
        approx(
            combine(&values, &[3.0, 1.0], CombinationTechnique::ArithmeticMean),
            4.0 * 3.0 / 4.0 + 9.0 / 4.0,
        );
    }

    #[test]
    fn a_missing_phase_contributes_zero_and_never_a_nan() {
        let values = [0.0, 1.0];
        for technique in [
            CombinationTechnique::ArithmeticMean,
            CombinationTechnique::GeometricMean,
            CombinationTechnique::HarmonicMean,
        ] {
            let score = combine(&values, &[1.0, 1.0], technique);
            assert!(score.is_finite(), "{technique:?} produced {score}");
        }
        approx(
            combine(&values, &[1.0, 1.0], CombinationTechnique::ArithmeticMean),
            0.5,
        );
    }

    #[test]
    fn plan_parses_techniques_and_weights() {
        let plan = NormalizationPlan::from_json(&serde_json::json!({
            "normalization": {"technique": "l2"},
            "combination": {
                "technique": "geometric_mean",
                "parameters": {"weights": [0.7, 0.3]}
            }
        }))
        .expect("plan parses");
        assert_eq!(plan.normalization, NormalizationTechnique::L2);
        assert_eq!(plan.combination, CombinationTechnique::GeometricMean);
        assert_eq!(plan.weights, vec![0.7, 0.3]);
        approx(plan.weight(0), 0.7);
        approx(plan.weight(9), 1.0);

        let refused = NormalizationPlan::from_json(&serde_json::json!({
            "normalization": {"technique": "z_score"}
        }))
        .expect_err("unknown technique is refused");
        assert!(refused.to_string().contains("z_score"));
    }
}
