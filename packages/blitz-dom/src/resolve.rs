//! Resolve style and layout

use blitz_traits::node_id::NodeId;
use std::cell::RefCell;

use debug_timer::debug_timer;
use kurbo::{Affine, Rect};
use parley::LayoutContext;
use selectors::Element as _;
use style::dom::TDocument;
use style::selector_parser::RestyleDamage;

#[cfg(feature = "parallel-construct")]
use rayon::prelude::*;

// FIXME: static thread_local FontCtx isn't necessarily correct in multi-document context.
// Should use thread_local crate with ThreadLocal value store in the Document.
thread_local! {
    pub(crate) static LAYOUT_CTX: RefCell<Option<Box<LayoutContext<TextBrush>>>> = const { RefCell::new(None) };
}

use taffy::AvailableSpace;

use crate::{
    BaseDocument,
    layout::{
        LayoutPassState,
        construct::{
            ConstructionTask, ConstructionTaskData, ConstructionTaskResult,
            ConstructionTaskResultData, LayoutChildren, collect_layout_children,
        },
        damage::{ALL_DAMAGE, CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC},
        inline::build_inline_layout_into,
    },
    node::TextBrush,
};

impl BaseDocument {
    /// Restyle the tree and then relayout it
    pub fn resolve(&mut self, current_time_for_animations: f64) {
        if TDocument::as_node(&self.root_node())
            .first_element_child()
            .is_none()
        {
            #[cfg(feature = "tracing")]
            tracing::warn!("No DOM - not resolving");
            return;
        }

        // Changes made since the previous resolve are about to be processed.
        self.changed_nodes.clear();

        // Process messages that have been sent to our message channel (e.g. loaded resource)
        self.handle_messages();

        // While render-blocking resources (e.g. stylesheets linked from the `<head>`) are
        // still loading, don't resolve styles or layout (matching how browsers block
        // rendering). Resolving styles before the document's stylesheets have loaded would
        // give elements computed styles based on an incomplete cascade, and a later restyle
        // (once the stylesheet loads) would treat those as genuine "before-change styles",
        // spuriously starting CSS transitions from unstyled values. See issue #689.
        //
        // `handle_messages` above must still run so that loaded resources are ingested and
        // this state can clear.
        if self.has_pending_critical_resources() {
            return;
        }

        self.resolve_scroll_animation();

        // Drop scrollbar-activity entries whose fade-out has finished (also
        // sheds entries for removed nodes).
        {
            use crate::node::scrollbar::{FADE_DELAY, FADE_DURATION};
            self.scrollbar_activity
                .retain(|_, last| last.elapsed() < FADE_DELAY + FADE_DURATION);
        }

        let root_node_id = self.root_element().id;
        debug_timer!(timer, feature = "log-phase-times");

        // Apply any device changes (viewport resize, zoom, color-scheme, etc)
        // accumulated since the last resolve as a single device rebuild.
        self.flush_pending_device_changes();

        // we need to resolve stylist first since it will need to drive our layout bits
        self.resolve_stylist(current_time_for_animations);
        timer.record_time("style");

        // Non-incremental mode is "every node is damaged every frame": mark the
        // whole tree and let the same damage pipeline reconstruct and relayout
        // everything.
        if !self.incremental_layout {
            self.mark_all_damaged();
            timer.record_time("mark_all");
        }

        // Propagate damage flags (from mutation and restyles) up and down the tree
        let damage = self.propagate_damage_flags(root_node_id);
        timer.record_time("damage");

        // Fix up tree for layout (insert anonymous blocks as necessary, etc)
        self.resolve_layout_children();
        #[cfg(debug_assertions)]
        self.assert_layout_parents_consistent();
        timer.record_time("construct");

        self.resolve_deferred_tasks();
        // Flush background/mask images from style to dedicated storage on the
        // nodes whose style changed (queued by the style traversal and by
        // pseudo-element box construction), fetching any not-yet-loaded images.
        self.flush_pending_style_images();
        timer.record_time("pconstruct");

        // Next we resolve layout with the data resolved by stlist
        let layout_changed = self.resolve_layout();
        if layout_changed {
            self.clamp_scroll_offsets();
        }
        timer.record_time("layout");
        // What's cached per geometry generation (hit testing's child extents, hoisted content's
        // positions) depends on layout, overflow, transforms and paint order: damage beyond a
        // repaint, or a layout pass that changed something. A repaint alone (a hover's colour)
        // keeps it.
        // (Compared as bits: Blitz's own damage flags are past the ones `RestyleDamage` defines.)
        if layout_changed || damage.bits() & !RestyleDamage::REPAINT.bits() != 0 {
            self.nodes.bump_geometry_generation();
        }

        // Resolve transforms
        self.resolve_transforms(root_node_id);
        timer.record_time("transform");

        // Build paint children / stacking contexts for damaged subtrees. Runs
        // after layout and transforms so that stacking-context roots created by
        // this frame's transforms are picked up, and before damage is cleared.
        self.build_paint_tree(root_node_id);
        timer.record_time("paint_tree");

        // Clear all damage and dirty flags, walking only subtrees which are
        // marked as (potentially) containing damage.
        let doc_node_id = self.root_node().id;
        self.clear_damage_and_dirty_flags(doc_node_id);
        timer.record_time("c_damage");

        // Re-resolve the hover node from the pointer position against the fresh
        // layout. This must run *after* the damage/dirty flags are cleared
        // above, so that the restyle hint and ancestor `dirty_descendants`
        // flags set by any resulting hover change survive into the next resolve
        // pass (the clearing loop would otherwise wipe them). Any resulting
        // restyle is picked up on the next resolve pass; a redraw is requested
        // if the hovered node actually changes.
        self.refresh_hover();

        let mut subdoc_is_animating = false;
        for &node_id in &self.sub_document_nodes {
            let node = &mut self.nodes[node_id];
            let size = node.final_layout().size;
            if let Some(mut sub_doc) = node.subdoc_mut().map(|doc| doc.inner_mut()) {
                // Set viewport
                // viewport_mut handles change detection. So we just unconditionally set the values;
                let mut sub_viewport = sub_doc.viewport_mut();
                sub_viewport.hidpi_scale = self.viewport.hidpi_scale;
                sub_viewport.zoom = self.viewport.zoom;
                sub_viewport.color_scheme = self.viewport.color_scheme;

                let viewport_scale = self.viewport.scale();
                sub_viewport.window_size = (
                    (size.width * viewport_scale) as u32,
                    (size.height * viewport_scale) as u32,
                );
                drop(sub_viewport);

                sub_doc.resolve(current_time_for_animations);

                subdoc_is_animating |= sub_doc.is_animating();
            }
        }
        self.subdoc_is_animating = subdoc_is_animating;
        timer.record_time("subdocs");

        timer.print_times(&format!("Resolve({}): ", self.id()));
    }

    fn resolve_transforms(&mut self, node_id: NodeId) -> Rect {
        if !self.nodes.contains_key(node_id) {
            return Rect::ZERO;
        }

        let scale = self.viewport.scale_f64();

        if !self.nodes[node_id]
            .damage()
            .map(|d| d.contains(style::selector_parser::RestyleDamage::RECALCULATE_OVERFLOW))
            .unwrap_or(false)
        {
            let node = &self.nodes[node_id];
            let location = node.final_layout().location.map(|v| v as f64 * scale);

            let mut transform = Affine::translate((location.x, location.y));
            if let Some(t) = node.transform().as_deref() {
                transform *= *t
            }

            let overflow = *node.scrollable_overflow();
            return transform.transform_rect_bbox(overflow);
        }

        let transform = self.nodes[node_id].set_transform(scale as f32);

        let w = self.nodes[node_id].final_layout().size.width as f64 * scale;
        let h = self.nodes[node_id].final_layout().size.height as f64 * scale;
        let mut overflow = Rect::new(0.0, 0.0, w, h);

        let layout_children = std::mem::take(self.nodes[node_id].layout_children.get_mut());

        if let Some(ref children) = layout_children {
            for &child_id in children {
                // Out-of-flow children are laid out relative to their containing
                // block, not their DOM parent: they are visited (and their overflow
                // accounted for) via the containing block's hoisted list below.
                if self.nodes[child_id].is_out_of_flow() {
                    continue;
                }
                let child_rect_in_self = self.resolve_transforms(child_id);
                overflow = overflow.union(child_rect_in_self);
            }
        }
        let hoisted_children =
            std::mem::take(&mut *self.nodes[node_id].hoisted_children.borrow_mut());
        for &child_id in &hoisted_children {
            if !self.nodes.contains_key(child_id) {
                continue;
            }
            let child_rect_in_self = self.resolve_transforms(child_id);
            overflow = overflow.union(child_rect_in_self);
        }
        *self.nodes[node_id].hoisted_children.borrow_mut() = hoisted_children;
        for pseudo in [self.nodes[node_id].before(), self.nodes[node_id].after()] {
            let Some(pseudo) = pseudo else { continue };
            if self.nodes[pseudo].is_out_of_flow() {
                continue;
            }
            let child_rect_in_self = self.resolve_transforms(pseudo);
            overflow = overflow.union(child_rect_in_self);
        }

        *self.nodes[node_id].scrollable_overflow_mut() = overflow;
        *self.nodes[node_id].layout_children.get_mut() = layout_children;

        let scaled_x = self.nodes[node_id].final_layout().location.x as f64 * scale;
        let scaled_y = self.nodes[node_id].final_layout().location.y as f64 * scale;

        let full = if let Some(t) = transform {
            Affine::translate((scaled_x, scaled_y)) * t
        } else {
            Affine::translate((scaled_x, scaled_y))
        };

        full.transform_rect_bbox(overflow)
    }

    /// Ensure that the layout_children field is populated for all nodes
    pub fn resolve_layout_children(&mut self) {
        resolve_layout_children_recursive(self, self.root_node().id);

        fn resolve_layout_children_recursive(doc: &mut BaseDocument, node_id: NodeId) {
            // Anonymous blocks and pseudo-elements can be removed from the slab
            // between render passes. Bail out rather than panicking on a stale key.
            if doc.nodes.get(node_id).is_none() {
                return;
            }

            let mut damage = doc.nodes[node_id].damage().unwrap_or(ALL_DAMAGE);
            let _flags = doc.nodes[node_id].flags;

            // Nothing to construct in a subtree with no damage (`propagate_damage_flags` stores
            // the union of a node's and its descendants' damage on it, and skips the same
            // subtrees). Anonymous boxes are never skipped: damage marking walks the DOM parent
            // chain, which bypasses them.
            {
                let node = &doc.nodes[node_id];
                if damage.is_empty() && !node.has_damaged_descendants() && !node.is_anonymous() {
                    return;
                }
            }

            if damage.intersects(CONSTRUCT_FC | CONSTRUCT_BOX) {
                //} || flags.contains(NodeFlags::IS_INLINE_ROOT) {

                // Deallocate the anonymous blocks created for this node in the
                // previous construction round. They live only in the slab, so
                // reconstructing without freeing them would leak a slab entry per
                // anonymous block per reconstruction.
                let old_anonymous_blocks = std::mem::take(&mut doc.nodes[node_id].anonymous_blocks);
                for anon_id in old_anonymous_blocks {
                    doc.deallocate_anonymous_block(anon_id);
                }

                let mut collected = LayoutChildren::default();
                collect_layout_children(doc, node_id, &mut collected);
                let layout_children = collected.children;
                doc.nodes[node_id].anonymous_blocks = collected.anonymous_blocks;

                // Recurse into newly collected layout children
                for child_id in layout_children.iter().copied() {
                    resolve_layout_children_recursive(doc, child_id);
                    doc.nodes[child_id].layout_parent.set(Some(node_id));
                    if let Some(mut data) = doc.nodes[child_id]
                        .try_stylo_element_data_mut()
                        .and_then(|s| s.get_mut())
                    {
                        data.damage
                            .remove(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                }

                *doc.nodes[node_id].layout_children.borrow_mut() = Some(layout_children.clone());
                // *doc.nodes[node_id].paint_children.borrow_mut() = Some(layout_children);

                damage.remove(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                // damage.insert(RestyleDamage::RELAYOUT | RestyleDamage::REPAINT);
            } else {
                //if damage.contains(CONSTRUCT_DESCENDENT) {
                let layout_children = doc.nodes[node_id].layout_children.borrow_mut().take();
                if let Some(layout_children) = layout_children {
                    for child_id in layout_children.iter().copied() {
                        // Anonymous blocks and pseudo-elements can be removed from the
                        // slab between render passes; skip stale IDs.
                        if !doc.nodes.contains_key(child_id) {
                            continue;
                        }
                        resolve_layout_children_recursive(doc, child_id);
                        doc.nodes[child_id].layout_parent.set(Some(node_id));
                    }

                    *doc.nodes[node_id].layout_children.borrow_mut() = Some(layout_children);
                }

                // damage.remove(CONSTRUCT_DESCENDENT);
                // damage.insert(RestyleDamage::RELAYOUT | RestyleDamage::REPAINT);
            }

            doc.nodes[node_id].set_damage(damage);
        }
    }

    /// Every layout child must point back at its container via
    /// `layout_parent`, which `propagate_damage_flags` relies on to reach
    /// anonymous boxes.
    #[cfg(debug_assertions)]
    fn assert_layout_parents_consistent(&self) {
        use crate::node::NodeFlags;

        for (parent_id, node) in self.nodes.iter() {
            if !node.flags.contains(NodeFlags::IS_IN_DOCUMENT) {
                continue;
            }
            let Some(children) = node.layout_children.borrow().clone() else {
                continue;
            };
            for child_id in children {
                let Some(child) = self.nodes.get(child_id) else {
                    panic!("layout child {child_id:?} of {parent_id:?} is not in the slab");
                };
                debug_assert_eq!(
                    child.layout_parent.get(),
                    Some(parent_id),
                    "layout_parent of {child_id:?} does not point at its layout container {parent_id:?}"
                );
            }
        }
    }

    pub fn resolve_deferred_tasks(&mut self) {
        let mut deferred_construction_nodes = std::mem::take(&mut self.deferred_construction_nodes);

        // Deduplicate deferred tasks by node_id to avoid redundant work
        deferred_construction_nodes.sort_unstable_by_key(|task| task.node_id);
        deferred_construction_nodes.dedup_by_key(|task| task.node_id);

        #[cfg(feature = "parallel-construct")]
        let iter = deferred_construction_nodes.into_par_iter();
        #[cfg(not(feature = "parallel-construct"))]
        let iter = deferred_construction_nodes.into_iter();

        let results: Vec<ConstructionTaskResult> = iter
            .map(|task: ConstructionTask| match task.data {
                ConstructionTaskData::InlineLayout(mut layout) => {
                    #[cfg(feature = "parallel-construct")]
                    let mut layout_ctx = LAYOUT_CTX
                        .take()
                        .unwrap_or_else(|| Box::new(LayoutContext::new()));
                    #[cfg(feature = "parallel-construct")]
                    let layout_ctx_mut = &mut layout_ctx;

                    #[cfg(feature = "parallel-construct")]
                    let mut font_ctx = self
                        .thread_font_contexts
                        .get_or(|| RefCell::new(Box::new(self.font_ctx.lock().unwrap().clone())))
                        .borrow_mut();
                    #[cfg(feature = "parallel-construct")]
                    let font_ctx_mut = &mut *font_ctx;

                    #[cfg(not(feature = "parallel-construct"))]
                    let layout_ctx_mut = &mut self.layout_ctx;
                    #[cfg(not(feature = "parallel-construct"))]
                    let font_ctx_mut = &mut *self.font_ctx.lock().unwrap();

                    layout.content_widths = None;
                    build_inline_layout_into(
                        &self.nodes,
                        layout_ctx_mut,
                        font_ctx_mut,
                        &mut layout,
                        self.viewport.scale(),
                        task.node_id,
                    );

                    #[cfg(feature = "parallel-construct")]
                    {
                        LAYOUT_CTX.set(Some(layout_ctx));
                    }

                    // If layout doesn't contain any inline boxes, then it is safe to populate the content_widths
                    // cache during this parallelized stage.
                    // if layout.layout.inline_boxes().is_empty() {
                    //     layout.content_widths();
                    // }

                    ConstructionTaskResult {
                        node_id: task.node_id,
                        data: ConstructionTaskResultData::InlineLayout(layout),
                    }
                }
            })
            .collect();

        for result in results {
            match result.data {
                ConstructionTaskResultData::InlineLayout(layout) => {
                    self.nodes[result.node_id].clear_layout_cache();
                    self.nodes[result.node_id]
                        .element_data_mut()
                        .unwrap()
                        .inline_layout_data = Some(layout);
                }
            }
        }

        self.deferred_construction_nodes.clear();
    }

    /// Walk the nodes now that they're properly styled and transfer their styles to the taffy style system
    ///
    /// TODO: update taffy to use an associated type instead of slab key
    /// TODO: update taffy to support traited styles so we don't even need to rely on taffy for storage
    /// Returns whether any box's layout may have changed: when no layout algorithm ran and no
    /// unrounded layout changed, rounding (a walk of the whole tree) is skipped too.
    pub fn resolve_layout(&mut self) -> bool {
        let size = self.stylist.device().au_viewport_size();

        let available_space = taffy::Size {
            width: AvailableSpace::Definite(size.width.to_f32_px()),
            height: AvailableSpace::Definite(size.height.to_f32_px()),
        };

        let root_element_id = crate::taffy_node_id(self.root_element().id);

        // println!("\n\nRESOLVE LAYOUT\n===========\n");

        let mut state = LayoutPassState::new(self);
        #[cfg(feature = "writing-mode")]
        let available_space = {
            state.layout_wm = state.layout_wm_of(crate::dom_node_id(root_element_id));
            if state.layout_wm.is_vertical() {
                available_space.transpose()
            } else {
                available_space
            }
        };
        taffy::compute_root_layout(&mut state, root_element_id, available_space);
        if !state.layout_changed {
            return false;
        }
        #[cfg(feature = "writing-mode")]
        state.physicalise_and_round_layout(root_element_id);
        #[cfg(not(feature = "writing-mode"))]
        taffy::round_layout(&mut state, root_element_id);
        true

        // println!("\n\n");
        // taffy::print_tree(self, root_node_id)
    }
}

#[cfg(test)]
mod tests {
    use blitz_traits::shell::{ColorScheme, Viewport};
    use markup5ever::{QualName, local_name, ns};

    use crate::{Attribute, BaseDocument, DocumentConfig, qual_name};

    fn style(value: &str) -> Attribute {
        Attribute {
            name: qual_name!("style"),
            value: value.to_string(),
        }
    }

    /// A body of 100 rows, resolved; returns the document and the fifth row.
    fn rows() -> (BaseDocument, blitz_traits::node_id::NodeId) {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(qual_name!("body", html), vec![style("margin:0")]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        let rows: Vec<_> = (0..100)
            .map(|_| mutator.create_element(qual_name!("div", html), vec![style("height:10px")]))
            .collect();
        mutator.append_children(body, &rows);
        drop(mutator);
        doc.resolve(0.0);
        (doc, rows[4])
    }

    fn set_style(doc: &mut BaseDocument, node: blitz_traits::node_id::NodeId, value: &str) {
        let name = QualName::new(None, ns!(), local_name!("style"));
        doc.mutate().set_attribute(node, name, value);
    }

    fn lines(doc: &BaseDocument, node: blitz_traits::node_id::NodeId) -> usize {
        doc.nodes[node]
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
            .map_or(0, |text| text.layout.len())
    }

    #[test]
    fn shrinking_content_pulls_its_scroll_back_in_range() {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(qual_name!("body", html), vec![style("margin:0")]);
        let panel = mutator.create_element(
            qual_name!("div", html),
            vec![style("height:100px;overflow-y:auto")],
        );
        let content = mutator.create_element(qual_name!("div", html), vec![style("height:1000px")]);
        mutator.append_children(panel, &[content]);
        mutator.append_children(body, &[panel]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        doc.resolve(0.0);

        doc.scroll_to(panel, 0.0, 800.0, crate::ScrollBehavior::Instant);
        assert_eq!(doc.scroll_offset_of(panel).y, 800.0);
        set_style(&mut doc, content, "height:300px");
        doc.resolve(0.0);
        assert_eq!(doc.scroll_offset_of(panel).y, 200.0, "to the new end");
        set_style(&mut doc, content, "height:50px");
        doc.resolve(0.0);
        assert_eq!(doc.scroll_offset_of(panel).y, 0.0, "nothing left to scroll");
    }

    /// Undoing a change to the button lays the column out again without its text: the cached
    /// layouts must not keep the lines a min-content measurement broke them into.
    #[test]
    fn relayouts_keep_centered_text_on_its_lines() {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(832, 554, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(
            qual_name!("body", html),
            vec![style(
                "margin:0;display:flex;flex-direction:column;height:554px",
            )],
        );
        let frame = mutator.create_element(
            qual_name!("div", html),
            vec![style(
                "flex:1 1 auto;display:flex;min-height:0;padding:12px",
            )],
        );
        let page = mutator.create_element(
            qual_name!("div", html),
            vec![style(
                "flex:1 1 auto;display:flex;flex-direction:column;min-width:0;min-height:0",
            )],
        );
        let inspect = mutator.create_element(
            qual_name!("div", html),
            vec![style(
                "position:relative;flex:1 1 auto;display:flex;min-width:0;min-height:0",
            )],
        );
        let column = mutator.create_element(
            qual_name!("div", html),
            vec![style(
                "flex:1 1 auto;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:10px;padding:24px",
            )],
        );
        let icon = mutator.create_element(qual_name!("span", html), vec![style("font-size:40px")]);
        let icon_text = mutator.create_text_node("folder_open");
        mutator.append_children(icon, &[icon_text]);
        let title = mutator.create_element(
            qual_name!("span", html),
            vec![style("font-size:18px;font-weight:600")],
        );
        let title_text = mutator.create_text_node("Open files");
        mutator.append_children(title, &[title_text]);
        let note = mutator.create_element(
            qual_name!("span", html),
            vec![style("margin-bottom:6px;font-size:13px")],
        );
        let note_text = mutator.create_text_node(
            "NEXRAD Level 2 or Level 3, GOES ABI, or NWS alert text. Drop them here or browse.",
        );
        mutator.append_children(note, &[note_text]);
        let button = mutator.create_element(
            qual_name!("button", html),
            vec![style(
                "display:inline-flex;flex:none;align-items:center;gap:4px;padding:7px 11px",
            )],
        );
        let button_text = mutator.create_text_node("Browse files");
        mutator.append_children(button, &[button_text]);
        mutator.append_children(column, &[icon, title, note, button]);
        mutator.append_children(inspect, &[column]);
        mutator.append_children(page, &[inspect]);
        mutator.append_children(frame, &[page]);
        mutator.append_children(body, &[frame]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        doc.resolve(0.0);
        assert_eq!((lines(&doc, title), lines(&doc, note)), (1, 1), "at first");

        let changes = [
            (
                button,
                "display:inline-flex;flex:none;align-items:center;gap:4px;padding:7px 12px",
            ),
            (
                button,
                "display:inline-flex;flex:none;align-items:center;gap:4px;padding:7px 11px",
            ),
            (
                column,
                "flex:1 1 auto;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:11px;padding:24px",
            ),
            (
                inspect,
                "position:relative;flex:1 1 auto;display:flex;min-width:0;min-height:0;padding:1px",
            ),
            (
                page,
                "flex:1 1 auto;display:flex;flex-direction:column;min-width:0;min-height:0;padding:1px",
            ),
            (
                frame,
                "flex:1 1 auto;display:flex;min-height:0;padding:13px",
            ),
        ];
        for (index, (node, value)) in changes.into_iter().enumerate() {
            set_style(&mut doc, node, value);
            doc.resolve(0.0);
            assert_eq!(
                (lines(&doc, title), lines(&doc, note)),
                (1, 1),
                "after change {index}"
            );
        }
    }

    #[test]
    fn a_repaint_keeps_the_geometry_generation() {
        let (mut doc, row) = rows();
        let generation = doc.nodes.geometry_generation();
        set_style(&mut doc, row, "height:10px;background:red");
        doc.resolve(0.0);
        assert_eq!(doc.nodes.geometry_generation(), generation);
        // Nothing changed at all: the same.
        doc.resolve(0.0);
        assert_eq!(doc.nodes.geometry_generation(), generation);
    }

    #[test]
    fn a_size_change_is_laid_out_in_a_new_geometry_generation() {
        let (mut doc, row) = rows();
        assert_eq!(
            doc.nodes[row].final_layout().size.height,
            10.0,
            "before the change"
        );
        let generation = doc.nodes.geometry_generation();
        let next = doc.nodes[row].final_layout().location.y + 10.0;
        set_style(&mut doc, row, "height:25px");
        doc.resolve(0.0);
        assert_ne!(doc.nodes.geometry_generation(), generation);
        assert_eq!(doc.nodes[row].final_layout().size.height, 25.0);
        // The rows after it moved down.
        let following = doc.nodes[row]
            .parent
            .map(|body| doc.nodes[body].children[5])
            .unwrap();
        assert_eq!(doc.nodes[following].final_layout().location.y, next + 15.0);
    }
}
