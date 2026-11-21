//! Atomic cross-`doc_rev` in-place `A + B + C` scene patch for a single committed Shape move.
//!
//! Avoids full `BlockFlow` note relayout, `SurfaceLayout` structure rebuild, `Layers::merge`,
//! and `SpatialItemInfo` slice cloning when a single unrotated, ungrouped, non-mindmap Shape
//! commits a pure `xywh` translation.

use std::rc::Rc;

use blocksuite_playground_doc::read::{BlockContent, BlockNode};
use ui::Window;

use crate::surface::SurfaceShapeCommitPatch;

use super::{
    EdgelessCanvasState, EdgelessRenderInput, PaintItem, PreparedEdgelessScene, SpatialItemKind,
    WorldRect,
    scene_headers::CachedSpatialSceneKey,
    scene_surfaces::{empty_painted_items, resolve_group_order},
    world_rect,
};

/// One-shot single-step proof token for a committed single-Shape `xywh` translation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSurfaceGeomPatch {
    pub from_doc_rev: u64,
    pub to_doc_rev: u64,
    pub surface_id: String,
    pub element_id: String,
}

impl EdgelessCanvasState {
    /// Returns `true` when both the prepared scene and surface caches currently hold `doc_rev`.
    pub fn has_rendered_doc_rev(&self, doc_rev: u64) -> bool {
        self.prepared_scene
            .as_ref()
            .is_some_and(|c| c.key.doc_rev == doc_rev)
            && self.surfaces.as_ref().is_some_and(|s| s.key.0 == doc_rev)
    }
}

pub(super) fn subtree_has_surface_ref(node: &BlockNode) -> bool {
    node.walk()
        .any(|n| matches!(n.content, BlockContent::SurfaceRef { .. }))
}

fn same_except_doc_rev_and_root_sig(a: &CachedSpatialSceneKey, b: &CachedSpatialSceneKey) -> bool {
    CachedSpatialSceneKey {
        doc_rev: b.doc_rev,
        snapshot_root_sig: b.snapshot_root_sig,
        ..*a
    } == *b
}

/// Attempt atomic `A + B + C` in-place patch for `patch`.
///
/// Releases all `Rc`/`Weak` aliases before in-place mutation so `Rc::get_mut` performs zero
/// copy on both `CleanBase::base_items` and `CachedSurfaces::painted_items`. Falls back to
/// full scene rebuild on any invariant mismatch.
pub(super) fn try_patch_cached_scene_surface_geom(
    state: &mut EdgelessCanvasState,
    input: &EdgelessRenderInput<'_>,
    window: &Window,
    key: CachedSpatialSceneKey,
    selection_sig: u64,
    patch: &PendingSurfaceGeomPatch,
) -> Option<PreparedEdgelessScene> {
    if patch.to_doc_rev != input.doc_rev || patch.from_doc_rev == patch.to_doc_rev {
        return None;
    }
    let root = input.snapshot.root.as_ref()?;

    // Pre-validate cached scene & surfaces before taking ownership or dropping aliases.
    let expected_index = {
        let cached_scene = state.prepared_scene.as_ref()?;
        let cached_surfaces = state.surfaces.as_ref()?;
        if cached_scene.has_surface_ref
            || cached_scene.key.doc_rev != patch.from_doc_rev
            || !same_except_doc_rev_and_root_sig(&cached_scene.key, &key)
            || cached_surfaces.key != (patch.from_doc_rev, input.theme, input.env_rev)
            || cached_surfaces.doc_id != input.snapshot.doc_id
            || cached_surfaces.layouts.len() != 1
            || cached_surfaces.slot_sources.len() != cached_surfaces.painted_items.len()
            || !Rc::ptr_eq(&cached_scene.surfaces, &cached_surfaces.layouts)
            || !Rc::ptr_eq(&cached_scene.painted_items, &cached_surfaces.painted_items)
            || !Rc::ptr_eq(
                &cached_scene.painted_index_by_id,
                &cached_surfaces.painted_index_by_id,
            )
        {
            return None;
        }
        let &slot = cached_surfaces.painted_index_by_id.get(&patch.element_id)?;
        let item = cached_surfaces.painted_items.get(slot)?;
        if item.id != patch.element_id
            || item.kind != SpatialItemKind::Shape
            || item.in_mindmap
            || item.parent_group_id.is_some()
            || item.rotate_deg != 0.0
        {
            return None;
        }
        if !matches!(
            cached_surfaces.slot_sources.get(slot),
            Some(PaintItem::Surface(0, _))
        ) {
            return None;
        }
        item.index.clone()
    };

    // Locate the single Surface block in the new snapshot.
    let mut surface_elements = None;
    let mut surface_count = 0usize;
    for child in &root.children {
        if let BlockContent::Surface { elements, .. } = &child.content {
            surface_count += 1;
            if child.id == patch.surface_id {
                surface_elements = Some(elements.as_slice());
            }
        }
    }
    if surface_count != 1 {
        return None;
    }
    let elements = surface_elements?;

    let mut cached_scene = state.prepared_scene.take()?;
    let Some(cached_surfaces) = state.surfaces.as_mut() else {
        state.prepared_scene = Some(cached_scene);
        return None;
    };

    // Release all `Rc`/`Weak` aliases on `layouts` and `painted_items` to guarantee 0-copy.
    cached_scene.surfaces = Rc::from([]);
    cached_scene.painted_items = empty_painted_items();
    cached_surfaces.live_painted_items = None;
    cached_surfaces.live_dirty_slots.clear();
    state.authoring.painted_items = empty_painted_items();
    state.authoring.painted_index_owner = None;
    let saved_aabbs = state
        .authoring
        .take_polyline_aabbs_if_owner(&cached_surfaces.painted_items);

    let layouts_exclusive = Rc::strong_count(&cached_surfaces.layouts) == 1
        && Rc::weak_count(&cached_surfaces.layouts) == 0;
    let painted_exclusive = Rc::strong_count(&cached_surfaces.painted_items) == 1
        && Rc::weak_count(&cached_surfaces.painted_items) == 0;
    if !layouts_exclusive || !painted_exclusive {
        cached_scene.surfaces = Rc::clone(&cached_surfaces.layouts);
        cached_scene.painted_items = Rc::clone(&cached_surfaces.painted_items);
        if let Some(aabbs) = saved_aabbs {
            state
                .authoring
                .restore_polyline_aabbs(&cached_surfaces.painted_items, aabbs);
        }
        state.authoring.set_painted_items(
            Rc::clone(&cached_surfaces.painted_items),
            Rc::clone(&cached_surfaces.painted_index_by_id),
        );
        state.prepared_scene = Some(cached_scene);
        return None;
    }

    // B layer: in-place committed Shape + bound Connectors patch on `SurfaceLayout`.
    let patch_req = SurfaceShapeCommitPatch {
        doc_id: &input.snapshot.doc_id,
        surface_id: &patch.surface_id,
        from_doc_rev: patch.from_doc_rev,
        to_doc_rev: input.doc_rev,
        doc_root_present: true,
        elements,
        external_bounds: &cached_surfaces.external,
        theme: input.theme,
        window,
        element_id: &patch.element_id,
        expected_index: &expected_index,
    };
    let Some(layouts_mut) = Rc::get_mut(&mut cached_surfaces.layouts) else {
        cached_scene.surfaces = Rc::clone(&cached_surfaces.layouts);
        cached_scene.painted_items = Rc::clone(&cached_surfaces.painted_items);
        if let Some(aabbs) = saved_aabbs {
            state
                .authoring
                .restore_polyline_aabbs(&cached_surfaces.painted_items, aabbs);
        }
        state.authoring.set_painted_items(
            Rc::clone(&cached_surfaces.painted_items),
            Rc::clone(&cached_surfaces.painted_index_by_id),
        );
        state.prepared_scene = Some(cached_scene);
        return None;
    };
    let Some(affected_slots) = layouts_mut[0].try_patch_committed_shape(&patch_req) else {
        cached_scene.surfaces = Rc::clone(&cached_surfaces.layouts);
        cached_scene.painted_items = Rc::clone(&cached_surfaces.painted_items);
        if let Some(aabbs) = saved_aabbs {
            state
                .authoring
                .restore_polyline_aabbs(&cached_surfaces.painted_items, aabbs);
        }
        state.authoring.set_painted_items(
            Rc::clone(&cached_surfaces.painted_items),
            Rc::clone(&cached_surfaces.painted_index_by_id),
        );
        state.prepared_scene = Some(cached_scene);
        return None;
    };

    // C layer: in-place patch of the `1 + K` affected `SpatialItemInfo` slots (0-copy).
    let layout = &cached_surfaces.layouts[0];
    let Some(painted_mut) = Rc::get_mut(&mut cached_surfaces.painted_items) else {
        state.surfaces = None;
        state.prepared_scene = None;
        return None;
    };
    let mut polyline_changed = false;
    for &(item_idx, is_connector) in &affected_slots {
        let id = layout.item_id(item_idx);
        let Some(&slot) = cached_surfaces.painted_index_by_id.get(id) else {
            state.surfaces = None;
            state.prepared_scene = None;
            return None;
        };
        if cached_surfaces.slot_sources.get(slot) != Some(&PaintItem::Surface(0, item_idx)) {
            state.surfaces = None;
            state.prepared_scene = None;
            return None;
        }
        let Some(info) = painted_mut.get_mut(slot) else {
            state.surfaces = None;
            state.prepared_scene = None;
            return None;
        };
        if info.id != id {
            state.surfaces = None;
            state.prepared_scene = None;
            return None;
        }
        if is_connector {
            info.rect = world_rect(layout.item_bounds(item_idx));
            info.stroke_width = layout.item_stroke_width(item_idx);
            let pts = layout.item_polyline(item_idx);
            if info.polyline.as_slice() != pts {
                info.polyline.clear();
                info.polyline.extend_from_slice(pts);
                polyline_changed = true;
            }
        } else {
            let [lx, ly, lw, lh] = layout.item_local_xywh(item_idx);
            info.rect = WorldRect::new(lx as f32, ly as f32, lw as f32, lh as f32);
            info.rotate_deg = 0.0;
        }
    }
    if !polyline_changed && let Some(aabbs) = saved_aabbs {
        state
            .authoring
            .restore_polyline_aabbs(&cached_surfaces.painted_items, aabbs);
    }
    state.authoring.set_painted_items(
        Rc::clone(&cached_surfaces.painted_items),
        Rc::clone(&cached_surfaces.painted_index_by_id),
    );
    cached_surfaces.key.0 = input.doc_rev;

    // A layer: promote cached scene and per-block caches to `input.doc_rev`.
    cached_scene.surfaces = Rc::clone(&cached_surfaces.layouts);
    cached_scene.painted_items = Rc::clone(&cached_surfaces.painted_items);
    cached_scene.key.doc_rev = input.doc_rev;
    cached_scene.key.snapshot_root_sig = key.snapshot_root_sig;
    cached_scene.was_live = false;

    for flow in state.note_flows.values_mut() {
        if flow.key.doc_rev == patch.from_doc_rev {
            flow.key.doc_rev = input.doc_rev;
        }
    }
    for flow in state.text_flows.values_mut() {
        if flow.key.doc_rev == patch.from_doc_rev {
            flow.key.doc_rev = input.doc_rev;
        }
    }
    for flow in state.surface_block_flows.values_mut() {
        if flow.key.doc_rev == patch.from_doc_rev {
            flow.key.doc_rev = input.doc_rev;
        }
    }
    for hdr in state.frame_headers.values_mut() {
        hdr.advance_doc_rev(patch.from_doc_rev, input.doc_rev);
    }
    state
        .note_headers
        .advance_doc_rev_if_detached(patch.from_doc_rev, input.doc_rev);

    let order = resolve_group_order(
        state,
        &cached_scene.surfaces,
        &cached_scene.base_order,
        cached_scene.has_groups,
        selection_sig,
    );
    let scene = PreparedEdgelessScene {
        frames: cached_scene.frames.clone(),
        notes: cached_scene.notes.clone(),
        texts: cached_scene.texts.clone(),
        surface_blocks: cached_scene.surface_blocks.clone(),
        surfaces: Rc::clone(&cached_scene.surfaces),
        order,
    };
    state.prepared_scene = Some(cached_scene);
    Some(scene)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        rc::Rc,
        sync::Arc,
    };

    use blocksuite_playground_doc::{
        read::{BlockContent, PageSnapshot},
        schema::{
            BlockSpec, ConnectorEndpointSpec, MindmapNodeSpec, ParagraphType, SurfaceElementSpec,
        },
        session::PageDocSession,
    };
    use ui::{AppContext as _, Application, HeadlessPlatform, IntoElement, Window, div};
    use y_octo::{Any, SessionValue};

    use crate::{
        FormFactor, PlaygroundTheme,
        edgeless::{
            DragItemInitial, EdgelessCanvasState, EdgelessGesture, EdgelessRenderInput,
            PendingSurfaceGeomPatch, PreparedEdgelessScene, SpatialItemKind, WorldRect,
            prepare_edgeless_scene,
        },
    };

    struct EmptyView;
    impl ui::Render for EmptyView {
        fn render(&mut self, _: &mut Window, _: &mut ui::Context<Self>) -> impl IntoElement {
            div()
        }
    }

    fn make_input<'a>(
        snapshot: &'a PageSnapshot,
        doc_rev: u64,
        palette: &'a crate::theme::Palette,
        page_titles: &'a BTreeMap<String, String>,
        images: &'a HashMap<String, crate::block_flow::ImageSlot>,
    ) -> EdgelessRenderInput<'a> {
        EdgelessRenderInput {
            snapshot,
            doc_rev,
            env_rev: 1,
            preview_rev: 0,
            preedit_nonce: 0,
            theme: PlaygroundTheme::Light,
            palette,
            page_titles,
            images,
            pdf_previews: None,
            audio_paints: None,
            doc_directory: None,
            viewport_width: 1280.0,
            viewport_height: 800.0,
            direction: ui::Direction::Ltr,
            locale: ui_i18n::Locale::En,
            form_factor: FormFactor::Desktop,
            utc_offset_minutes: 0,
            utc_offset_at: None,
            editing_selection: None,
            local_collapsed: None,
            default_code_line_numbers: None,
        }
    }

    fn render(
        state: &mut EdgelessCanvasState,
        snapshot: &PageSnapshot,
        doc_rev: u64,
        window: &Window,
    ) -> PreparedEdgelessScene {
        let palette = PlaygroundTheme::Light.palette();
        let page_titles = BTreeMap::new();
        let images = HashMap::new();
        let input = make_input(snapshot, doc_rev, &palette, &page_titles, &images);
        prepare_edgeless_scene(state, &input, window)
    }

    fn assert_matches_cold(
        state: &EdgelessCanvasState,
        scene: &PreparedEdgelessScene,
        snapshot: &PageSnapshot,
        doc_rev: u64,
        window: &Window,
    ) {
        let mut cold_state = EdgelessCanvasState::new();
        cold_state.authoring.selection = state.authoring.selection.clone();
        let cold_scene = render(&mut cold_state, snapshot, doc_rev, window);
        assert_eq!(&*scene.order, &*cold_scene.order, "z-order mismatch");
        let actual = &state.authoring.painted_items;
        let expected = &cold_state.authoring.painted_items;
        assert_eq!(actual.len(), expected.len(), "painted item count mismatch");
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert_eq!(a.id, e.id);
            assert_eq!(a.kind, e.kind);
            assert_eq!(a.rect, e.rect, "rect mismatch for {}", a.id);
            assert_eq!(a.rotate_deg, e.rotate_deg, "rotate mismatch for {}", a.id);
            assert_eq!(
                a.stroke_width, e.stroke_width,
                "stroke_width mismatch for {}",
                a.id
            );
            assert_eq!(a.polyline, e.polyline, "polyline mismatch for {}", a.id);
            assert_eq!(a.index, e.index, "index mismatch for {}", a.id);
        }
        assert_eq!(scene.surfaces.len(), cold_scene.surfaces.len());
        for (a, e) in scene.surfaces.iter().zip(cold_scene.surfaces.iter()) {
            let a_ids: Vec<_> = a.item_ids().collect();
            let e_ids: Vec<_> = e.item_ids().collect();
            assert_eq!(a_ids, e_ids);
            for i in 0..a_ids.len() {
                assert_eq!(a.item_bounds(i), e.item_bounds(i), "bounds {}", a_ids[i]);
                assert_eq!(
                    a.item_local_xywh(i),
                    e.item_local_xywh(i),
                    "xywh {}",
                    a_ids[i]
                );
                assert_eq!(
                    a.item_polyline(i),
                    e.item_polyline(i),
                    "surface polyline {}",
                    a_ids[i]
                );
            }
        }
    }

    fn build_doc(
        doc_id: &str,
        bound_conns: usize,
        with_mixed: bool,
        with_surface_ref: bool,
        with_group: bool,
        with_mindmap: bool,
        rotate_s1: f64,
    ) -> PageDocSession {
        let mut page = PageDocSession::new(doc_id, 7).unwrap();
        page.add_block(
            "page",
            BlockSpec::Page {
                title: "Patch Test".into(),
            },
            None,
            None,
            1,
        )
        .unwrap();
        page.add_block(
            "note-0",
            BlockSpec::Note {
                xywh: Some("[600,40,300,140]".into()),
            },
            Some("page"),
            None,
            2,
        )
        .unwrap();
        page.add_block(
            "note-0-p",
            BlockSpec::Paragraph {
                paragraph_type: ParagraphType::Text,
                text: "Note body".into(),
            },
            Some("note-0"),
            None,
            3,
        )
        .unwrap();
        if with_surface_ref {
            page.add_block(
                "note-0-sref",
                BlockSpec::SurfaceRef {
                    reference: "frame-0".into(),
                    ref_flavour: "affine:frame".into(),
                    caption: String::new(),
                },
                Some("note-0"),
                None,
                4,
            )
            .unwrap();
        }
        if with_mixed || with_surface_ref {
            let frame_xywh = if with_surface_ref {
                "[20,20,520,360]"
            } else {
                "[-500,20,420,360]"
            };
            page.add_block(
                "frame-0",
                BlockSpec::Frame {
                    title: "Frame 0".into(),
                    xywh: Some(frame_xywh.into()),
                    presentation_index: Some("a0".into()),
                },
                Some("page"),
                None,
                5,
            )
            .unwrap();
        }
        if with_mixed {
            page.add_block(
                "et-0",
                BlockSpec::EdgelessText {
                    xywh: Some("[600,240,220,48]".into()),
                },
                Some("page"),
                None,
                6,
            )
            .unwrap();
            page.add_block(
                "et-0-p",
                BlockSpec::Paragraph {
                    paragraph_type: ParagraphType::Text,
                    text: "Label".into(),
                },
                Some("et-0"),
                None,
                7,
            )
            .unwrap();
        }
        page.structural_edit(10, |p| {
            let sid = p.ensure_surface_block(10)?;
            for (id, idx, xywh) in [
                ("s0", "a1", "[40,100,100,60]"),
                ("s1", "a2", "[220,100,100,60]"),
                ("s2", "a3", "[400,100,100,60]"),
            ] {
                p.add_surface_element(
                    &sid,
                    id.to_string(),
                    idx,
                    SurfaceElementSpec::Shape {
                        shape_type: "rect".into(),
                        xywh: xywh.into(),
                        seed: 11,
                        filled: true,
                        text: None,
                    },
                    10,
                )?;
            }
            if rotate_s1 != 0.0 {
                p.set_surface_element_field_undo_step(
                    &sid,
                    "s1",
                    "rotate",
                    SessionValue::Any(Any::Float64(rotate_s1.into())),
                    10,
                )?;
            }
            if bound_conns >= 1 {
                p.add_surface_element(
                    &sid,
                    "c0".to_string(),
                    "a4",
                    SurfaceElementSpec::Connector {
                        mode: 1,
                        source: ConnectorEndpointSpec {
                            id: Some("s0".into()),
                            position: Some([1.0, 0.5]),
                        },
                        target: ConnectorEndpointSpec {
                            id: Some("s1".into()),
                            position: Some([0.0, 0.5]),
                        },
                        seed: 12,
                        text: None,
                        label_xywh: None,
                    },
                    10,
                )?;
            }
            if bound_conns >= 2 {
                p.add_surface_element(
                    &sid,
                    "c1".to_string(),
                    "a5",
                    SurfaceElementSpec::Connector {
                        mode: 1,
                        source: ConnectorEndpointSpec {
                            id: Some("s1".into()),
                            position: Some([1.0, 0.5]),
                        },
                        target: ConnectorEndpointSpec {
                            id: Some("s2".into()),
                            position: Some([0.0, 0.5]),
                        },
                        seed: 13,
                        text: None,
                        label_xywh: None,
                    },
                    10,
                )?;
            }
            if with_group {
                p.add_surface_element(
                    &sid,
                    "g0".to_string(),
                    "a6",
                    SurfaceElementSpec::Group {
                        title: "G".into(),
                        children: vec!["s1".into()],
                        seed: 14,
                    },
                    10,
                )?;
            }
            if with_mindmap {
                p.add_surface_element(
                    &sid,
                    "mm0".to_string(),
                    "a7",
                    SurfaceElementSpec::Mindmap {
                        layout_type: 0,
                        style: 1,
                        seed: 15,
                        children: vec![
                            (
                                "s0".into(),
                                MindmapNodeSpec {
                                    index: "a0".into(),
                                    parent: None,
                                    collapsed: false,
                                },
                            ),
                            (
                                "s1".into(),
                                MindmapNodeSpec {
                                    index: "a1".into(),
                                    parent: Some("s0".into()),
                                    collapsed: false,
                                },
                            ),
                        ],
                    },
                    10,
                )?;
            }
            Ok(())
        })
        .unwrap();
        page
    }

    fn surface_id_of(snap: &PageSnapshot) -> String {
        snap.root
            .as_ref()
            .unwrap()
            .children
            .iter()
            .find(|n| matches!(n.content, BlockContent::Surface { .. }))
            .unwrap()
            .id
            .clone()
    }

    #[test]
    fn in_place_commit_patch_zero_cow_and_matches_cold_across_bound_and_mixed_scenes() {
        let app = Application::with_platform(HeadlessPlatform::new(1280, 800, 1.0))
            .run_embedded(|cx| crate::register_bundled_fonts(cx).unwrap());
        app.update(|cx| {
            cx.open_window(ui::WindowOptions::default(), |window, cx| {
                for (bound_conns, with_mixed) in
                    [(0, false), (1, false), (2, false), (0, true), (2, true)]
                {
                    let mut page = build_doc(
                        "doc:patch",
                        bound_conns,
                        with_mixed,
                        false,
                        false,
                        false,
                        0.0,
                    );
                    let snap1 = page.read_page_snapshot_arc().unwrap();
                    let sid = surface_id_of(&snap1);
                    let mut state = EdgelessCanvasState::new();
                    state.authoring.selection.insert("s1".into());
                    let scene1 = render(&mut state, &snap1, 1, window);
                    drop(scene1);

                    // Prime polyline AABB cache via hit-test before drag.
                    let _ = state.authoring.hit_test_world(270.0, 130.0, 1.0);
                    let painted_ptr_before =
                        Rc::as_ptr(&state.surfaces.as_ref().unwrap().painted_items);
                    let surface_items_ptr_before =
                        state.surfaces.as_ref().unwrap().layouts[0].items_ptr();
                    let note_ptr_before = Rc::as_ptr(&state.note_flows["note-0"].layout);

                    // Simulate live drag frame (`DRAG_MID`).
                    state.authoring.gesture = Some(EdgelessGesture::DragSelection {
                        start_world: (270.0, 130.0),
                        current_world: (310.0, 220.0),
                        initial: vec![DragItemInitial {
                            id: "s1".into(),
                            kind: SpatialItemKind::Shape,
                            surface_id: Some(sid.clone()),
                            rect: WorldRect::new(220.0, 100.0, 100.0, 60.0),
                            rotate_deg: 0.0,
                            connector_source: None,
                            connector_target: None,
                            connector_label_xywh: None,
                        }],
                        shift: false,
                        alt_clone: false,
                        pending_dblclick: None,
                    });
                    let drag_scene = render(&mut state, &snap1, 1, window);
                    drop(drag_scene);

                    // Commit `xywh` move (+40, +90) and emit single-step proof token.
                    state.authoring.gesture = None;
                    page.set_surface_element_field_undo_step(
                        &sid,
                        "s1",
                        "xywh",
                        SessionValue::Any(Any::String("[260,190,100,60]".into())),
                        20,
                    )
                    .unwrap();
                    drop(snap1);
                    let snap2 = page.read_page_snapshot_arc().unwrap();
                    state.pending_surface_geom_patch = Some(PendingSurfaceGeomPatch {
                        from_doc_rev: 1,
                        to_doc_rev: 2,
                        surface_id: sid.clone(),
                        element_id: "s1".into(),
                    });
                    let scene2 = render(&mut state, &snap2, 2, window);

                    // P0 invariant: zero CoW copy of painted_items & SurfaceLayout base_items, zero Note relayout.
                    assert_eq!(
                        Rc::as_ptr(&state.authoring.painted_items),
                        painted_ptr_before,
                        "painted_items must be patched in place with 0 CoW (conns={bound_conns}, mixed={with_mixed})"
                    );
                    assert_eq!(
                        state.surfaces.as_ref().unwrap().layouts[0].items_ptr(),
                        surface_items_ptr_before,
                        "SurfaceLayout base_items must be patched in place with 0 CoW (conns={bound_conns}, mixed={with_mixed})"
                    );
                    assert_eq!(
                        Rc::as_ptr(&state.note_flows["note-0"].layout),
                        note_ptr_before,
                        "note layout must be reused across surface geom patch"
                    );
                    assert_eq!(state.last_frame_relayouts, 0);
                    assert_matches_cold(&state, &scene2, &snap2, 2, window);
                    drop(scene2);

                    // Hit-test old position misses s1, new position hits s1.
                    assert_ne!(
                        state
                            .authoring
                            .hit_test_world(235.0, 115.0, 1.0)
                            .map(|h| h.id.as_str()),
                        Some("s1")
                    );
                    assert_eq!(
                        state
                            .authoring
                            .hit_test_world(300.0, 210.0, 1.0)
                            .map(|h| h.id.as_str()),
                        Some("s1")
                    );
                    // Hit-test rerouted connector polyline (verifies polyline AABB invalidation).
                    if bound_conns >= 1 {
                        let c0 = state
                            .authoring
                            .painted_items
                            .iter()
                            .find(|i| i.id == "c0")
                            .unwrap();
                        let mid = c0.polyline[c0.polyline.len() / 2];
                        assert_eq!(
                            state
                                .authoring
                                .hit_test_world(mid.0, mid.1, 1.0)
                                .map(|h| h.id.as_str()),
                            Some("c0"),
                            "rerouted connector c0 must hit at new polyline midpoint"
                        );
                    }

                    // Steady next frame at doc_rev = 2 reuses exact same painted_items Rc.
                    let steady = render(&mut state, &snap2, 2, window);
                    assert_eq!(
                        Rc::as_ptr(&state.authoring.painted_items),
                        painted_ptr_before
                    );
                    assert_matches_cold(&state, &steady, &snap2, 2, window);
                    drop(steady);

                    // Re-drag & cancel returns cleanly to committed geometry.
                    state.authoring.gesture = Some(EdgelessGesture::DragSelection {
                        start_world: (300.0, 210.0),
                        current_world: (350.0, 250.0),
                        initial: vec![DragItemInitial {
                            id: "s1".into(),
                            kind: SpatialItemKind::Shape,
                            surface_id: Some(sid.clone()),
                            rect: WorldRect::new(260.0, 190.0, 100.0, 60.0),
                            rotate_deg: 0.0,
                            connector_source: None,
                            connector_target: None,
                            connector_label_xywh: None,
                        }],
                        shift: false,
                        alt_clone: false,
                        pending_dblclick: None,
                    });
                    let live2 = render(&mut state, &snap2, 2, window);
                    drop(live2);
                    state.authoring.gesture = None;
                    let canceled = render(&mut state, &snap2, 2, window);
                    assert_matches_cold(&state, &canceled, &snap2, 2, window);
                    drop(canceled);
                }
                cx.new(|_| EmptyView)
            })
            .unwrap();
        });
    }

    #[test]
    fn in_place_commit_patch_falls_back_on_excluded_scenarios() {
        #[derive(Clone, Copy, Debug)]
        enum Case {
            SurfaceRefInNote,
            InGroup,
            InMindmap,
            RotatedShape,
            SkippedRev,
            PageSwitch,
            UndoWithoutToken,
        }
        let app = Application::with_platform(HeadlessPlatform::new(1280, 800, 1.0))
            .run_embedded(|cx| crate::register_bundled_fonts(cx).unwrap());
        app.update(|cx| {
            cx.open_window(ui::WindowOptions::default(), |window, cx| {
                for case in [
                    Case::SurfaceRefInNote,
                    Case::InGroup,
                    Case::InMindmap,
                    Case::RotatedShape,
                    Case::SkippedRev,
                    Case::PageSwitch,
                    Case::UndoWithoutToken,
                ] {
                    let mut page = build_doc(
                        "doc:fallback",
                        1,
                        false,
                        matches!(case, Case::SurfaceRefInNote),
                        matches!(case, Case::InGroup),
                        matches!(case, Case::InMindmap),
                        if matches!(case, Case::RotatedShape) {
                            15.0
                        } else {
                            0.0
                        },
                    );
                    let snap1 = page.read_page_snapshot_arc().unwrap();
                    let sid = surface_id_of(&snap1);
                    let mut state = EdgelessCanvasState::new();
                    state.authoring.selection.insert("s1".into());
                    let s1 = render(&mut state, &snap1, 1, window);
                    drop(s1);
                    let ptr_before = Rc::as_ptr(&state.surfaces.as_ref().unwrap().painted_items);

                    page.set_surface_element_field_undo_step(
                        &sid,
                        "s1",
                        "xywh",
                        SessionValue::Any(Any::String("[260,180,100,60]".into())),
                        20,
                    )
                    .unwrap();
                    let (snap2, next_rev, token) = match case {
                        Case::SkippedRev => (
                            page.read_page_snapshot_arc().unwrap(),
                            3,
                            Some(PendingSurfaceGeomPatch {
                                from_doc_rev: 1,
                                to_doc_rev: 2,
                                surface_id: sid.clone(),
                                element_id: "s1".into(),
                            }),
                        ),
                        Case::PageSwitch => {
                            let other = build_doc("doc:other", 1, false, false, false, false, 0.0);
                            (
                                other.read_page_snapshot_arc().unwrap(),
                                2,
                                Some(PendingSurfaceGeomPatch {
                                    from_doc_rev: 1,
                                    to_doc_rev: 2,
                                    surface_id: sid.clone(),
                                    element_id: "s1".into(),
                                }),
                            )
                        }
                        Case::UndoWithoutToken => {
                            page.undo().unwrap();
                            (page.read_page_snapshot_arc().unwrap(), 2, None)
                        }
                        _ => (
                            page.read_page_snapshot_arc().unwrap(),
                            2,
                            Some(PendingSurfaceGeomPatch {
                                from_doc_rev: 1,
                                to_doc_rev: 2,
                                surface_id: sid.clone(),
                                element_id: "s1".into(),
                            }),
                        ),
                    };
                    state.pending_surface_geom_patch = token;
                    let scene2 = render(&mut state, &snap2, next_rev, window);
                    assert_ne!(
                        Rc::as_ptr(&state.authoring.painted_items),
                        ptr_before,
                        "{case:?} must fall back to full rebuild"
                    );
                    assert!(state.pending_surface_geom_patch.is_none());
                    assert_matches_cold(&state, &scene2, &snap2, next_rev, window);
                    drop(scene2);
                }
                cx.new(|_| EmptyView)
            })
            .unwrap();
        });
    }

    #[test]
    fn note_header_index_cache_reattaches_after_detach_and_rebuilds_on_ptr_change() {
        let page = build_doc("doc:nh", 0, false, false, false, false, 0.0);
        let mut snap = Arc::new(page.read_page_snapshot().unwrap());
        let mut cache = crate::edgeless::canvas::NoteHeaderIndexCache::default();
        cache.sync(1, "page", 1, &snap);
        assert!(cache.note("note-0").is_some());
        assert_eq!(Arc::weak_count(&snap), 1);

        // Dropping only the Weak allows Arc::get_mut exclusivity while preserving the index.
        cache.drop_snapshot_weak();
        assert_eq!(Arc::weak_count(&snap), 0);
        assert!(Arc::get_mut(&mut snap).is_some());
        cache.advance_doc_rev_if_detached(1, 2);
        cache.sync(1, "page", 2, &snap);
        assert!(cache.note("note-0").is_some());

        // Distinct Arc at the same doc_rev without detach must rebuild (preedit safety).
        let mut modified = (*snap).clone();
        modified
            .root
            .as_mut()
            .unwrap()
            .children
            .retain(|n| n.id != "note-0");
        let snap_other = Arc::new(modified);
        cache.sync(1, "page", 2, &snap_other);
        assert!(cache.note("note-0").is_none());
    }

    #[test]
    fn surface_block_with_surface_ref_child_falls_back_and_rebuilds_thumbnail_layout() {
        let app = Application::with_platform(HeadlessPlatform::new(1280, 800, 1.0))
            .run_embedded(|cx| crate::register_bundled_fonts(cx).unwrap());
        app.update(|cx| {
            cx.open_window(ui::WindowOptions::default(), |window, cx| {
                let mut page = build_doc("doc:sb-sref", 0, false, false, false, false, 0.0);
                let sid = surface_id_of(&page.read_page_snapshot().unwrap());
                page.structural_edit(15, |p| {
                    p.add_block(
                        "frame-0",
                        BlockSpec::Frame {
                            title: "F".into(),
                            xywh: Some("[20,20,520,360]".into()),
                            presentation_index: Some("a0".into()),
                        },
                        Some("page"),
                        None,
                        15,
                    )?;
                    p.set_frame_child_element_ids("frame-0", &["s1".into()], 15)?;
                    p.add_block(
                        "bm-0",
                        BlockSpec::Bookmark {
                            url: "https://example.com".into(),
                            title: Some("Card".into()),
                            description: None,
                        },
                        Some(&sid),
                        None,
                        15,
                    )?;
                    p.set_block_xywh("bm-0", [700.0, 260.0, 320.0, 120.0], 15)?;
                    p.add_block(
                        "bm-0-sref",
                        BlockSpec::SurfaceRef {
                            reference: "frame-0".into(),
                            ref_flavour: "affine:frame".into(),
                            caption: String::new(),
                        },
                        Some("bm-0"),
                        None,
                        15,
                    )?;
                    Ok(())
                })
                .unwrap();

                let snap1 = page.read_page_snapshot_arc().unwrap();
                let mut state = EdgelessCanvasState::new();
                state.authoring.selection.insert("s1".into());
                let scene1 = render(&mut state, &snap1, 1, window);
                drop(scene1);
                let ptr_before = Rc::as_ptr(&state.surfaces.as_ref().unwrap().painted_items);
                let sb_layout_before = Rc::clone(&state.surface_block_flows["bm-0"].layout);
                assert!(
                    sb_layout_before.block("bm-0-sref").is_some(),
                    "surface block must lay out its SurfaceRef child"
                );

                // Move shape s1 inside frame-0 (frame membership unchanged).
                page.set_surface_element_field_undo_step(
                    &sid,
                    "s1",
                    "xywh",
                    SessionValue::Any(Any::String("[260,150,100,60]".into())),
                    25,
                )
                .unwrap();
                let snap2 = page.read_page_snapshot_arc().unwrap();
                state.pending_surface_geom_patch = Some(PendingSurfaceGeomPatch {
                    from_doc_rev: 1,
                    to_doc_rev: 2,
                    surface_id: sid.clone(),
                    element_id: "s1".into(),
                });
                let scene2 = render(&mut state, &snap2, 2, window);

                assert_ne!(
                    Rc::as_ptr(&state.authoring.painted_items),
                    ptr_before,
                    "surface block containing SurfaceRef must fall back to full rebuild"
                );
                let sb_layout_after = Rc::clone(&state.surface_block_flows["bm-0"].layout);
                assert!(
                    !Rc::ptr_eq(&sb_layout_before, &sb_layout_after),
                    "surface_block_flows layout must not be reused when SurfaceRef child exists"
                );
                assert_matches_cold(&state, &scene2, &snap2, 2, window);

                // Compare laid-out SurfaceRef block inside the surface block against cold build.
                let mut cold_state = EdgelessCanvasState::new();
                cold_state.authoring.selection = state.authoring.selection.clone();
                let _cold_scene = render(&mut cold_state, &snap2, 2, window);
                let cold_sb = &cold_state.surface_block_flows["bm-0"].layout;
                assert_eq!(sb_layout_after.width, cold_sb.width);
                assert_eq!(sb_layout_after.height, cold_sb.height);
                assert_eq!(sb_layout_after.blocks.len(), cold_sb.blocks.len());
                for (a, e) in sb_layout_after.blocks.iter().zip(cold_sb.blocks.iter()) {
                    assert_eq!(a.block_id, e.block_id);
                    assert_eq!(
                        (a.x, a.y, a.body.width, a.body.height),
                        (e.x, e.y, e.body.width, e.body.height)
                    );
                }
                drop(scene2);
                cx.new(|_| EmptyView)
            })
            .unwrap();
        });
    }
}
