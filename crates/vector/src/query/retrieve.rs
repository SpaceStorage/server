//! `retrieve` — points by id (020 T039; FR-070).

use crate::model::point::Point;

/// The points whose id is in `ids`, in the requested order (FR-070).
pub fn retrieve<'a>(points: &'a [Point], ids: &[String]) -> Vec<&'a Point> {
    ids.iter()
        .filter_map(|id| points.iter().find(|p| &p.id == id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retrieve_returns_requested_ids_in_order() {
        let pts: Vec<Point> = (0..5).map(|i| Point::new(format!("p{i}"))).collect();
        let got = retrieve(&pts, &["p3".to_string(), "p0".to_string(), "zz".to_string()]);
        assert_eq!(
            got.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["p3", "p0"]
        );
    }
}
