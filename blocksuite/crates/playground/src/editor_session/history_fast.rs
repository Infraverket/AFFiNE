//! In-place history fast-path eligibility and directory preview sync for [`PlaygroundView`].

use super::*;

impl PlaygroundView {
    /// Return the block ID when a history commit changed only `prop:text` of one
    /// visible Page body block (`Paragraph`, `List`, or `Code`) and no inline overlay
    /// or pending splice requires a full refresh.
    pub(super) fn single_body_text_history_block<'a>(
        &self,
        commit: Option<&'a Commit>,
    ) -> Option<&'a str> {
        if self.mode != crate::PlaygroundMode::Page
            || self.pending_flow_splice.is_some()
            || self.dirty_text.is_none()
            || self.edgeless.authoring.label_editor().is_some()
            || self.table_cell.is_some()
            || self.caption_editor.is_some()
            || self.database_input.is_some()
            || self.database_record_sheet.is_some()
            || self
                .flow
                .database_state
                .states()
                .any(|(_, st)| st.authoring.active_cell.is_some())
        {
            return None;
        }
        let commit = commit?;
        if commit.changed.len() != 1
            || !commit.subdocs_added.is_empty()
            || !commit.subdocs_removed.is_empty()
        {
            return None;
        }
        let change = &commit.changed[0];
        if !change.keys.is_empty() {
            return None;
        }
        let path = change.path.as_ref()?;
        if path.root != "blocks" {
            return None;
        }
        let [
            y_octo::PathSegment::Key(block_id),
            y_octo::PathSegment::Key(prop),
        ] = path.segments.as_slice()
        else {
            return None;
        };
        if prop != "prop:text" {
            return None;
        }
        let (_, layout) = self.layout.as_ref()?;
        if layout.block(block_id).is_none() {
            return None;
        }
        let node = self.snapshot.as_ref()?.block(block_id)?;
        if !matches!(
            node.content,
            BlockContent::Paragraph { .. } | BlockContent::List { .. } | BlockContent::Code { .. }
        ) {
            return None;
        }
        if self.custom_doc_directory.is_none() {
            if self.page_dir_sync.dirty || self.page_dir_sync.last_mode != Some(self.mode) {
                return None;
            }
            let page_id = self.page_id.as_deref()?;
            let entry = self.page_dir_sync.entries.get(page_id)?;
            let pages = self.state.workspace.list_pages_shared().ok()?;
            let page_meta = pages.iter().find(|p| p.id == page_id)?;
            let updated_ms = page_meta
                .updated_date
                .filter(|&d| d > 0)
                .unwrap_or(page_meta.create_date);
            if entry.title != page_meta.title || entry.updated_at_ms != updated_ms {
                return None;
            }
        }
        Some(block_id.as_str())
    }

    pub(super) fn sync_active_page_directory_preview(&mut self) {
        if self.custom_doc_directory.is_some() {
            return;
        }
        let (Some(page_id), Some(snap)) = (self.page_id.as_deref(), self.snapshot.as_deref())
        else {
            return;
        };
        let Ok(pages) = self.state.workspace.list_pages_shared() else {
            return;
        };
        let Some(page_meta) = pages.iter().find(|p| p.id == page_id) else {
            return;
        };
        let updated_at_ms = page_meta
            .updated_date
            .filter(|&d| d > 0)
            .unwrap_or(page_meta.create_date);
        let title = page_meta.title.clone();

        use blocksuite_editor::WorkspaceDocDirectory as _;
        self.default_doc_directory.clear_doc_snapshot(page_id);
        let doc_id = crate::directory::EditorDocId::new(page_id);
        let cached_preview = self.default_doc_directory.doc_preview(&doc_id);
        let prev_snippet = cached_preview.as_ref().map(|prev| prev.snippet.clone());
        let revision = cached_preview.map_or(1, |prev| prev.revision.wrapping_add(1));
        let snippet = crate::layout_cache::extract_page_snippet(snap);
        let snippet_changed = prev_snippet.as_deref() != Some(snippet.as_str());
        self.default_doc_directory.upsert_preview(
            doc_id,
            crate::directory::EditorDocPreview {
                title,
                snippet,
                updated_at_ms,
                revision,
            },
        );
        if snippet_changed
            && self.layout.as_ref().is_some_and(|(_, layout)| {
                layout.blocks.iter().any(|block| {
                    matches!(
                        block.body.kind,
                        crate::block_flow::FlowKind::EmbedLinkedDoc
                            | crate::block_flow::FlowKind::EmbedSyncedDoc
                    )
                })
            })
        {
            self.dirty_text = None;
        }
    }
}
