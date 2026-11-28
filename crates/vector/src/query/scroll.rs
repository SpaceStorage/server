//! `scroll` — paged points by id, no scoring (020 T039; FR-070).

use crate::model::point::Point;

/// A page of points by id, honouring `offset`/`limit` with no padding when
/// `limit` exceeds the remaining size (FR-070).
pub fn scroll<'a>(points: &'a [Point], offset: usize, limit: usize) -> Vec<&'a Point> {
    points.iter().skip(offset).take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pts() -> Vec<Point> {
        (0..5)
            .map(|i| Point::new(format!("p{i}")))
            .collect()
    }

    #[test]
    fn scroll_pages_by_id_without_padding() {
        let p = pts();
        let page = scroll(&p, 2, 100);
        assert_eq!(page.len(), 3);
        assert_eq!(page[0].id, "p2");
    }
}
