//! Hit testing and painting a node with many paint children (a table's cells, a long list's rows)
//! without visiting every child: children laid out top to bottom are found by binary search.

use std::sync::atomic::Ordering;

use blitz_traits::node_id::NodeId;

use super::{Node, NodeData};
use crate::NodeTree;

/// Nodes with fewer paint children are hit tested by visiting each.
const MIN_INDEXED_CHILDREN: usize = 32;

/// Children in more runs (see [`Runs`]) than this are hit tested by visiting each.
const MAX_RUNS: usize = 16;

/// Added to each child's extent: the extent and `hit_inner`'s own tests do their arithmetic in
/// different orders, so may round differently.
const SLACK: f32 = 1.0;

/// A node's paint children's vertical hit extents, for the geometry generation it was built in.
pub(crate) struct ChildHitIndex {
    generation: u64,
    /// The number of paint children it was built for.
    len: usize,
    /// `None` when the children can't be indexed: in too many runs, or one isn't laid out yet.
    runs: Option<Runs>,
}

/// The paint children in runs laid out top to bottom. Paint order breaks a run where a child
/// starts above the one before it (positioned children paint after in-flow ones), and a child
/// with no known extent (positioned out of flow, or transformed) is a run of its own.
struct Runs {
    /// For each paint child, in paint order: the top of the band it can be hit in, and the lowest
    /// bottom of that band among it and the children before it in its run.
    extents: Vec<(f32, f32)>,
    /// Where each run starts in `extents`.
    starts: Vec<usize>,
}

/// The paint children a point can hit, topmost (last painted) first, for [`Node::hit_inner`].
pub(crate) enum HitCandidates {
    All(std::iter::Rev<std::ops::Range<usize>>),
    Some(std::vec::IntoIter<usize>),
}

impl Iterator for HitCandidates {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        match self {
            Self::All(indices) => indices.next(),
            Self::Some(indices) => indices.next(),
        }
    }
}

impl Runs {
    /// The children whose band can meet `top..=bottom`, topmost (last painted) first: in each
    /// run, last first, those starting above `bottom`, back to the last that reaches down to
    /// `top`.
    fn in_band(&self, top: f32, bottom: f32) -> Vec<usize> {
        let mut candidates = Vec::new();
        let ends = self.starts[1..].iter().copied().chain([self.extents.len()]);
        let runs: Vec<_> = self.starts.iter().copied().zip(ends).collect();
        for &(start, end) in runs.iter().rev() {
            let run = &self.extents[start..end];
            let above = start + run.partition_point(|&(child_top, _)| child_top <= bottom);
            for index in (start..above).rev() {
                if self.extents[index].1 < top {
                    break;
                }
                candidates.push(index);
            }
        }
        candidates
    }
}

impl Node {
    /// Which of `children` (this node's paint children) a point `y` down its scrolled content
    /// (the coordinates `hit_inner` passes its children) can hit.
    pub(crate) fn hit_candidates(&self, children: &[NodeId], y: f32, scale: f64) -> HitCandidates {
        let all = HitCandidates::All((0..children.len()).rev());
        if children.len() < MIN_INDEXED_CHILDREN {
            return all;
        }
        #[cfg(test)]
        if tests::UNINDEXED.get() {
            return all;
        }
        match self.with_child_runs(children, scale, |runs| runs.in_band(y, y)) {
            Some(candidates) => HitCandidates::Some(candidates.into_iter()),
            None => all,
        }
    }

    /// The paint children (indices into [`Node::paint_children`], in paint order) that can be
    /// visible in the band `top..=bottom` of this node, in CSS pixels where its children's
    /// layout locations are (its border box's coordinates, scrolled by its scroll offset): with
    /// many children laid out top to bottom, those around the band, found by binary search
    /// instead of visiting each. Each covers its box and scrollable overflow, so a painter
    /// culling on those keeps the same children. `None` when the node doesn't index its
    /// children (fewer than 32, or not in order enough): any of them can be.
    pub fn paint_children_in_band(&self, top: f32, bottom: f32, scale: f64) -> Option<Vec<usize>> {
        let paint_children = self.paint_children.borrow();
        let children = paint_children.as_deref()?;
        if children.len() < MIN_INDEXED_CHILDREN {
            return None;
        }
        let mut in_band =
            self.with_child_runs(children, scale, |runs| runs.in_band(top, bottom))?;
        in_band.reverse();
        Some(in_band)
    }

    /// `f` with this node's index of `children` (its paint children), built if it's for an
    /// earlier geometry generation; `None` if the children can't be indexed.
    fn with_child_runs<T>(
        &self,
        children: &[NodeId],
        scale: f64,
        f: impl FnOnce(&Runs) -> T,
    ) -> Option<T> {
        let generation = self.tree().geometry_generation();
        let mut index = self.hit_index.borrow_mut();
        if !index
            .as_ref()
            .is_some_and(|index| index.generation == generation && index.len == children.len())
        {
            *index = Some(ChildHitIndex {
                generation,
                len: children.len(),
                runs: runs(self.tree(), children, scale),
            });
        }
        index.as_ref()?.runs.as_ref().map(f)
    }

    /// The band of `y`, in the parent's scrolled content coordinates, where `hit_inner` can hit
    /// this node or its descendants: its box, content, scrollable overflow and hoisted content,
    /// read from layout only. Unbounded for a node it can't bound so (positioned out of flow,
    /// or transformed).
    fn vertical_hit_extent(&self, scale: f64) -> (f32, f32) {
        if self.out_of_flow.load(Ordering::Relaxed) || self.transform().is_some() {
            return (f32::NEG_INFINITY, f32::INFINITY);
        }
        let layout = self.final_layout();
        // `hit_inner` tests `y - location + scroll offset` against its regions.
        let box_top = layout.location.y;
        let origin = box_top - self.scroll_offset().y as f32;
        let mut top = box_top;
        let mut bottom = box_top + layout.size.height;
        let content = layout.scrollable_overflow_rect;
        top = top.min(origin + content.top() + layout.border.top);
        bottom = bottom
            .max(origin + content.bottom() + layout.border.top + layout.scrollbar_size.height);
        // Scrolled (where `hit_inner` tests it) and unscrolled (where a painter culls on it).
        let overflow = *self.scrollable_overflow();
        for origin in [origin, box_top] {
            top = top.min(origin + (overflow.y0 / scale) as f32);
            bottom = bottom.max(origin + (overflow.y1 / scale) as f32);
        }
        if let Some(sc) = &self.stacking_context {
            let hoisted = sc.hoisted_content_bbox(self.tree(), self.id, scale);
            top = top.min(origin + hoisted.top);
            bottom = bottom.max(origin + hoisted.bottom);
        }
        (top - SLACK, bottom + SLACK)
    }
}

/// See [`Runs`]. `None` if there are too many, or a child isn't an element (laid out) yet.
fn runs(tree: &NodeTree, children: &[NodeId], scale: f64) -> Option<Runs> {
    let mut runs = Runs {
        extents: Vec::with_capacity(children.len()),
        starts: Vec::new(),
    };
    let mut reach = f32::NEG_INFINITY;
    let mut unbounded_before = false;
    for &child_id in children {
        let child = tree.get(child_id)?;
        if !matches!(
            child.data,
            NodeData::Element(_) | NodeData::AnonymousBlock(_)
        ) {
            return None;
        }
        let (top, bottom) = child.vertical_hit_extent(scale);
        let unbounded = top == f32::NEG_INFINITY;
        let in_order = runs
            .extents
            .last()
            .is_some_and(|&(last_top, _)| top >= last_top);
        if !in_order || unbounded || unbounded_before {
            if runs.starts.len() == MAX_RUNS {
                return None;
            }
            runs.starts.push(runs.extents.len());
            reach = f32::NEG_INFINITY;
        }
        unbounded_before = unbounded;
        reach = reach.max(bottom);
        runs.extents.push((top, reach));
    }
    Some(runs)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use blitz_traits::shell::{ColorScheme, Viewport};
    use markup5ever::QualName;

    use crate::{Attribute, BaseDocument, DocumentConfig, qual_name};

    use super::*;

    thread_local! {
        /// Hit tests visit every child, as without the index.
        pub(super) static UNINDEXED: Cell<bool> = const { Cell::new(false) };
    }

    /// `<html><body style="margin:0">` + whatever `build` appends to the body, resolved.
    fn document(build: impl FnOnce(&mut crate::DocumentMutator<'_>, NodeId)) -> BaseDocument {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(600, 500, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html"), vec![]);
        let body = mutator.create_element(qual_name!("body"), vec![attr("style", "margin:0")]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        build(&mut mutator, body);
        drop(mutator);
        doc.resolve(0.0);
        doc
    }

    fn attr(name: &str, value: &str) -> Attribute {
        Attribute {
            name: QualName::new(None, markup5ever::ns!(), name.into()),
            value: value.to_string(),
        }
    }

    /// Appends `<tag attrs>` to `parent`.
    fn add(
        mutator: &mut crate::DocumentMutator<'_>,
        parent: NodeId,
        tag: &str,
        attrs: &[(&str, &str)],
    ) -> NodeId {
        let name = QualName::new(None, markup5ever::ns!(html), tag.into());
        let attrs = attrs
            .iter()
            .map(|(name, value)| attr(name, value))
            .collect();
        let id = mutator.create_element(name, attrs);
        mutator.append_children(parent, &[id]);
        id
    }

    /// Hit results over a grid of points, with the index and without.
    fn assert_same_hits(doc: &BaseDocument) {
        let hits = |unindexed: bool| {
            UNINDEXED.set(unindexed);
            let mut hits = Vec::new();
            for y in (0..500).step_by(3) {
                for x in (0..600).step_by(7) {
                    let hit = doc.hit(x as f32, y as f32);
                    hits.push(hit.map(|hit| (hit.node_id, hit.is_text, hit.x, hit.y)));
                }
            }
            UNINDEXED.set(false);
            hits
        };
        assert_eq!(hits(false), hits(true));
    }

    /// Over bands down the page: `paint_children_in_band` keeps every child of `parent` that a
    /// painter culling on box and scrollable overflow would paint there, in paint order.
    fn assert_bands_cover(doc: &BaseDocument, parent: NodeId) {
        let node = &doc.nodes[parent];
        let children = node.paint_children.borrow().clone().unwrap().to_vec();
        let scroll = node.scroll_offset().y as f32;
        for top in (-50..600).step_by(17) {
            let (top, bottom) = (top as f32 + scroll, top as f32 + scroll + 40.0);
            let in_band = node
                .paint_children_in_band(top, bottom, 1.0)
                .expect("not indexed");
            assert!(in_band.is_sorted(), "not in paint order: {in_band:?}");
            for (index, &child) in children.iter().enumerate() {
                let child = &doc.nodes[child];
                let layout = child.final_layout();
                let overflow = *child.scrollable_overflow();
                let child_top = layout.location.y + (overflow.y0 as f32).min(0.0);
                let child_bottom = layout.location.y + (overflow.y1 as f32).max(layout.size.height);
                let paints = child.transform().is_some()
                    || child.out_of_flow.load(Ordering::Relaxed)
                    || (child_top <= bottom && child_bottom >= top);
                assert!(
                    !paints || in_band.contains(&index),
                    "child {index} ({child_top}..{child_bottom}) left out of {top}..{bottom}"
                );
            }
        }
    }

    /// The node `id` was hit tested through an index (the test isn't vacuous).
    fn indexed(doc: &BaseDocument, id: NodeId) -> bool {
        doc.nodes[id]
            .hit_index
            .borrow()
            .as_ref()
            .is_some_and(|index| index.runs.is_some())
    }

    #[test]
    fn a_scrolled_table_hits_the_same_cells() {
        let mut table = NodeId::default();
        let mut scroller = NodeId::default();
        let mut doc = document(|m, body| {
            scroller = add(
                m,
                body,
                "div",
                &[("style", "height:400px;overflow:auto;margin-top:20px")],
            );
            table = add(
                m,
                scroller,
                "table",
                &[("style", "border-collapse:collapse;width:500px")],
            );
            let tbody = add(m, table, "tbody", &[]);
            for row in 0..60 {
                let tr = add(m, tbody, "tr", &[]);
                for column in 0..3 {
                    if row == 10 && column == 0 {
                        add(m, tr, "td", &[("rowspan", "4"), ("style", "height:20px")]);
                    } else if (11..14).contains(&row) && column == 0 {
                        continue;
                    } else {
                        let height = format!("height:{}px", 10 + (row * 7 + column) % 25);
                        add(m, tr, "td", &[("style", &height)]);
                    }
                }
            }
        });
        assert_same_hits(&doc);
        assert!(indexed(&doc, table), "the table's cells weren't indexed");
        assert_bands_cover(&doc, table);
        // Scrolled: the index is rebuilt for the new geometry.
        *doc.nodes[scroller].scroll_offset_mut() = crate::Point { x: 0.0, y: 333.0 };
        doc.nodes.bump_geometry_generation();
        assert_same_hits(&doc);
        assert_bands_cover(&doc, table);
    }

    #[test]
    fn a_list_with_overflow_and_overlap_hits_the_same_items() {
        let doc = document(|m, body| {
            let list = add(m, body, "div", &[]);
            for item in 0..80 {
                let style = match item % 9 {
                    // Content taller than the item.
                    1 => "height:4px".to_string(),
                    // Over the item before.
                    4 => "height:12px;margin-top:-8px;background:red".to_string(),
                    // Moved by its offsets, still in flow.
                    7 => "height:10px;position:relative;top:-15px".to_string(),
                    n => format!("height:{}px", 3 + n * 2),
                };
                let div = add(m, list, "div", &[("style", &style)]);
                if item % 9 == 1 {
                    add(m, div, "div", &[("style", "height:30px;width:50%")]);
                }
            }
        });
        assert_same_hits(&doc);
    }

    #[test]
    fn a_list_with_overflowing_items_hits_the_same() {
        let mut list = NodeId::default();
        let doc = document(|m, body| {
            list = add(m, body, "div", &[]);
            for item in 0..80 {
                let div = add(m, list, "div", &[("style", "height:5px")]);
                // Content reaching over the next several items.
                if item % 6 == 0 {
                    add(m, div, "div", &[("style", "height:40px;width:30%")]);
                }
            }
        });
        assert_same_hits(&doc);
        assert!(indexed(&doc, list), "the items weren't indexed");
        assert_bands_cover(&doc, list);
    }

    #[test]
    fn wrapped_flex_items_hit_the_same() {
        let mut flex = NodeId::default();
        let doc = document(|m, body| {
            flex = add(
                m,
                body,
                "div",
                &[(
                    "style",
                    "display:flex;flex-wrap:wrap;align-items:flex-start",
                )],
            );
            for item in 0..150 {
                let style = format!("width:37px;height:{}px", 5 + item % 13);
                add(m, flex, "div", &[("style", &style)]);
            }
        });
        assert_same_hits(&doc);
        assert!(indexed(&doc, flex), "the flex items weren't indexed");
        assert_bands_cover(&doc, flex);
    }

    #[test]
    fn transformed_or_positioned_children_are_still_hit() {
        for special in [
            "transform:translateY(300px)",
            "position:absolute;top:350px;left:10px",
            "position:relative;top:200px",
        ] {
            let mut list = NodeId::default();
            let doc = document(|m, body| {
                list = add(m, body, "div", &[]);
                for item in 0..40 {
                    let style = if item % 13 == 3 {
                        format!("height:10px;width:100px;{special}")
                    } else {
                        "height:10px".to_string()
                    };
                    add(m, list, "div", &[("style", &style)]);
                }
            });
            assert_same_hits(&doc);
            assert!(indexed(&doc, list), "{special}: the list wasn't indexed");
            assert_bands_cover(&doc, list);
        }
    }

    /// Positioned (sticky) header cells paint after the body's cells.
    #[test]
    fn a_table_with_a_sticky_header_hits_the_same_cells() {
        let mut table = NodeId::default();
        let mut scroller = NodeId::default();
        let mut doc = document(|m, body| {
            scroller = add(m, body, "div", &[("style", "height:300px;overflow:auto")]);
            table = add(m, scroller, "table", &[("style", "width:400px")]);
            let thead = add(m, table, "thead", &[]);
            let tr = add(m, thead, "tr", &[]);
            for _ in 0..4 {
                add(
                    m,
                    tr,
                    "th",
                    &[("style", "position:sticky;top:0;height:20px;background:gray")],
                );
            }
            let tbody = add(m, table, "tbody", &[]);
            for _ in 0..50 {
                let tr = add(m, tbody, "tr", &[]);
                for _ in 0..4 {
                    add(m, tr, "td", &[("style", "height:15px")]);
                }
            }
        });
        assert_same_hits(&doc);
        assert!(indexed(&doc, table), "the table's cells weren't indexed");
        assert_bands_cover(&doc, table);
        *doc.nodes[scroller].scroll_offset_mut() = crate::Point { x: 0.0, y: 200.0 };
        doc.nodes.bump_geometry_generation();
        assert_same_hits(&doc);
        assert_bands_cover(&doc, table);
    }
}
