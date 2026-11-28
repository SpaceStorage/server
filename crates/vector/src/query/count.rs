//! `count` — exact set size for an (optional) filter (020 T039; FR-070).

use crate::model::point::Point;

/// The exact number of points in the (filtered) set (FR-070).
pub fn count(points: &[Point]) -> usize {
    points.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_is_the_exact_set_size() {
        let pts: Vec<Point> = (0..7).map(|i| Point::new(format!("p{i}"))).collect();
        assert_eq!(count(&pts), 7);
    }
}
