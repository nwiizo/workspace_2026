//! Turn a Herdr tab layout into the order and splits that rebuild it.
//!
//! `herdr pane layout` reports each pane's rectangle and each split's
//! rectangle, direction, and the first child's share. Each split region is
//! divided into its first child (left or top) and second child (right or
//! bottom); creating the second child's top-left pane by splitting the block
//! that holds the region reproduces the tree.
use crate::{
    native::{field, rows},
    plan::{Direction, Split},
};
use anyhow::{Context, Result, bail};
use serde_json::Value;

#[derive(Clone, Copy, PartialEq)]
struct Rect {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
}

impl Rect {
    fn read(v: &Value) -> Result<Self> {
        let n = |k| v[k].as_i64().with_context(|| format!("missing layout {k}"));
        Ok(Self {
            x: n("x")?,
            y: n("y")?,
            w: n("width")?,
            h: n("height")?,
        })
    }

    fn contains(&self, r: &Rect) -> bool {
        r.x >= self.x
            && r.y >= self.y
            && r.x + r.w <= self.x + self.w
            && r.y + r.h <= self.y + self.h
    }
}

struct Layout {
    panes: Vec<(String, Rect)>,
    splits: Vec<(Rect, Direction, f64)>,
}

/// Pane IDs in creation order. The first has no split; each later one names
/// the earlier pane whose block it divides.
pub fn order(layout: &Value) -> Result<Vec<(String, Option<Split>)>> {
    let l = Layout {
        panes: rows(layout, "panes")?
            .iter()
            .map(|p| Ok((field(p, "pane_id")?.to_owned(), Rect::read(&p["rect"])?)))
            .collect::<Result<_>>()?,
        splits: rows(layout, "splits")?
            .iter()
            .map(|s| {
                let direction = match field(s, "direction")? {
                    "right" => Direction::Right,
                    "down" => Direction::Down,
                    other => bail!("unsupported Herdr split direction {other}"),
                };
                let ratio = s["ratio"].as_f64().context("missing split ratio")?;
                Ok((Rect::read(&s["rect"])?, direction, ratio))
            })
            .collect::<Result<_>>()?,
    };
    let area = Rect::read(&layout["area"])?;
    let mut out = vec![(l.top_left(area)?, None)];
    l.place(area, 0, &mut out)?;
    Ok(out)
}

impl Layout {
    /// Divide `region`, held by the block of `out[block]`, as Herdr did.
    fn place(
        &self,
        region: Rect,
        block: usize,
        out: &mut Vec<(String, Option<Split>)>,
    ) -> Result<()> {
        let Some(&(_, direction, ratio)) = self.splits.iter().find(|s| s.0 == region) else {
            return Ok(());
        };
        let (first, second) = self.halves(region, direction)?;
        let percent = ((1.0 - ratio) * 100.0).round().clamp(1.0, 99.0) as u8;
        out.push((
            self.top_left(second)?,
            Some(Split {
                anchor: block,
                direction,
                percent: Some(percent),
            }),
        ));
        let new = out.len() - 1;
        self.place(first, block, out)?;
        self.place(second, new, out)
    }

    /// A child spans the whole region across the split and touches its start
    /// or end. Nested descendants can touch the same edge, so the largest wins.
    fn halves(&self, r: Rect, direction: Direction) -> Result<(Rect, Rect)> {
        let rects: Vec<Rect> = (self.splits.iter().map(|s| s.0))
            .chain(self.panes.iter().map(|p| p.1))
            .collect();
        let spans = |c: &Rect| match direction {
            Direction::Right => c.y == r.y && c.h == r.h && c.w < r.w,
            Direction::Down => c.x == r.x && c.w == r.w && c.h < r.h,
        };
        let at_start = |c: &Rect| c.x == r.x && c.y == r.y;
        let at_end = |c: &Rect| c.x + c.w == r.x + r.w && c.y + c.h == r.y + r.h;
        let largest = |touches: &dyn Fn(&Rect) -> bool| {
            (rects.iter())
                .filter(|c| spans(c) && touches(c))
                .max_by_key(|c| c.w * c.h)
                .copied()
        };
        largest(&at_start)
            .zip(largest(&at_end))
            .context("Herdr layout has a split without matching children")
    }

    fn top_left(&self, region: Rect) -> Result<String> {
        self.panes
            .iter()
            .filter(|(_, r)| region.contains(r))
            .min_by_key(|(_, r)| (r.x, r.y))
            .map(|(id, _)| id.clone())
            .context("Herdr layout has an empty region")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rect(x: i64, y: i64, width: i64, height: i64) -> Value {
        json!({"x": x, "y": y, "width": width, "height": height})
    }

    #[test]
    fn rebuilds_nested_splits_in_creation_order() {
        // ┌──────────┬────┐
        // │ a        │ d  │
        // ├─────┬────┼────┤
        // │ b   │ c  │ e  │
        // └─────┴────┴────┘
        let layout = json!({
            "area": rect(0, 0, 216, 48),
            "panes": [
                {"pane_id": "a", "rect": rect(0, 0, 144, 24)},
                {"pane_id": "b", "rect": rect(0, 24, 72, 24)},
                {"pane_id": "c", "rect": rect(72, 24, 72, 24)},
                {"pane_id": "d", "rect": rect(144, 0, 72, 24)},
                {"pane_id": "e", "rect": rect(144, 24, 72, 24)},
            ],
            "splits": [
                {"direction": "right", "ratio": 0.6666667, "rect": rect(0, 0, 216, 48)},
                {"direction": "down", "ratio": 0.5, "rect": rect(0, 0, 144, 48)},
                {"direction": "right", "ratio": 0.5, "rect": rect(0, 24, 144, 24)},
                {"direction": "down", "ratio": 0.5, "rect": rect(144, 0, 72, 48)},
            ],
        });
        let steps: Vec<_> = order(&layout)
            .unwrap()
            .into_iter()
            .map(|(id, s)| (id, s.map(|s| (s.anchor, s.direction, s.percent))))
            .collect();
        use Direction::{Down, Right};
        assert_eq!(
            steps,
            [
                ("a".into(), None),
                ("d".into(), Some((0, Right, Some(33)))),
                ("b".into(), Some((0, Down, Some(50)))),
                ("c".into(), Some((2, Right, Some(50)))),
                ("e".into(), Some((1, Down, Some(50)))),
            ]
        );
    }

    #[test]
    fn a_single_pane_needs_no_split() {
        let layout = json!({
            "area": rect(0, 0, 80, 24),
            "panes": [{"pane_id": "a", "rect": rect(0, 0, 80, 24)}],
            "splits": [],
        });
        assert_eq!(order(&layout).unwrap().len(), 1);
    }
}
