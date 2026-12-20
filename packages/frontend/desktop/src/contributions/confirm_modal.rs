//! Neutral confirmation modal handle for desktop shell contributions.

use std::{cell::RefCell, rc::Rc};

use affine_store::AccountScope;
use ui::{
    AnyElement, App, Context, FocusHandle, InteractiveElement as _, KeyDownEvent, SharedString,
    WeakEntity, Window, div,
};

use super::{CONTRIBUTED_ID_PREFIX, LivePanes};
use crate::{
    DesktopPalette,
    confirm_modal::{
        ConfirmAction, ConfirmFocus, ConfirmIds, ConfirmKey, ConfirmModal, ConfirmSnapshots,
        OverlayScroll, confirm_key, float_confirm,
    },
    workbench::DesktopShellView,
};

type ConfirmScopeKey = (Option<AccountScope>, String, Option<u64>);

/// Configuration for opening a shell-hosted confirmation modal from a contribution.
pub struct ConfirmDialogSpec {
    /// Contribution identifier; must start with [`CONTRIBUTED_ID_PREFIX`].
    pub id: &'static str,
    pub title: SharedString,
    pub body: SharedString,
    pub confirm_label: SharedString,
    /// Optional custom cancel button label; `None` uses the shell's localized Cancel label.
    pub cancel_label: Option<SharedString>,
    /// `true` styles the confirm button as destructive (error fill); `false` uses primary fill.
    pub destructive: bool,
    /// Invoked once on settlement: `true` if confirmed, `false` if cancelled or preempted.
    pub on_result: Box<dyn FnOnce(bool, &mut App)>,
}

/// Handle for opening a neutral shell-hosted confirmation modal from contributions.
#[derive(Clone)]
pub struct ShellConfirmModal {
    shell: WeakEntity<DesktopShellView>,
    live: Rc<RefCell<LivePanes>>,
}

impl ShellConfirmModal {
    pub(super) fn new(shell: WeakEntity<DesktopShellView>, live: Rc<RefCell<LivePanes>>) -> Self {
        Self { shell, live }
    }

    /// Open a confirmation modal. Returns `false` without invoking `spec.on_result` if called
    /// during render, if `spec.id` does not start with [`CONTRIBUTED_ID_PREFIX`], if the shell
    /// is gone, or if another confirmation or built-in shell modal is already open.
    pub fn open(&self, spec: ConfirmDialogSpec, cx: &mut App) -> bool {
        if self.live.borrow().rendering.get()
            || ui::draw_in_progress()
            || !spec.id.starts_with(CONTRIBUTED_ID_PREFIX)
        {
            return false;
        }
        let Some(entity) = self.shell.upgrade() else {
            return false;
        };
        entity.update(cx, |shell, cx| {
            if shell.contributions.confirm_modal.is_some()
                || shell.has_builtin_modal_excluding_confirm(cx)
            {
                return false;
            }
            shell.contributions.confirm_seq = shell.contributions.confirm_seq.wrapping_add(1);
            let seq = shell.contributions.confirm_seq;
            let scope_key = shell.current_confirm_scope_key();
            shell.contributions.confirm_modal = Some(ContributedConfirm {
                seq,
                spec,
                scope_key,
                focus: ConfirmFocus::new(cx),
                scroll: OverlayScroll::default(),
                needs_focus: true,
                restore_focus: None,
            });
            cx.notify();
            true
        })
    }
}

pub(crate) struct ContributedConfirm {
    pub(crate) seq: u64,
    pub(crate) spec: ConfirmDialogSpec,
    pub(crate) scope_key: ConfirmScopeKey,
    pub(crate) focus: ConfirmFocus,
    pub(crate) scroll: OverlayScroll,
    pub(crate) needs_focus: bool,
    pub(crate) restore_focus: Option<FocusHandle>,
}

impl DesktopShellView {
    pub(crate) fn current_confirm_scope_key(&self) -> ConfirmScopeKey {
        let (account, workspace_id) = self.active_workspace_scope_parts();
        let epoch = account.and_then(|a| self.cloud.session_epochs.get(a).copied());
        (account.cloned(), workspace_id.to_owned(), epoch)
    }

    pub(crate) fn has_contributed_confirm(&self) -> bool {
        self.contributions.confirm_modal.is_some()
    }

    pub(crate) fn has_builtin_modal_excluding_confirm(&self, cx: &mut Context<Self>) -> bool {
        self.has_panel_blocking_overlay()
            || crate::views_extra::has_active_trash_confirm(self, cx)
            || crate::views_extra::has_active_explorer_modal(self, cx)
            || self.page_header_overlay.is_some()
    }

    pub(crate) fn reconcile_contributed_confirm(&mut self, cx: &mut Context<Self>) {
        let should_cancel = self.contributions.confirm_modal.as_ref().is_some_and(|c| {
            c.scope_key != self.current_confirm_scope_key()
                || self.has_builtin_modal_excluding_confirm(cx)
        });
        if should_cancel {
            self.settle_contributed_confirm(None, false, None, cx);
        }
    }

    pub(crate) fn release_contributed_confirm(&mut self, cx: &mut App) {
        let Some(confirm) = self.contributions.confirm_modal.take() else {
            return;
        };
        let on_result = confirm.spec.on_result;
        cx.defer(move |cx| on_result(false, cx));
    }

    pub(crate) fn settle_contributed_confirm(
        &mut self,
        expected_seq: Option<u64>,
        confirmed: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(seq) = expected_seq
            && !self
                .contributions
                .confirm_modal
                .as_ref()
                .is_some_and(|c| c.seq == seq)
        {
            return;
        }
        let Some(confirm) = self.contributions.confirm_modal.take() else {
            return;
        };
        let still_valid = confirm.scope_key == self.current_confirm_scope_key()
            && !self.has_builtin_modal_excluding_confirm(cx);
        let outcome = confirmed && still_valid;
        if !confirmed
            && still_valid
            && let Some(window) = window
            && let Some(prev) = confirm.restore_focus
        {
            window.focus(&prev, cx);
        }
        let on_result = confirm.spec.on_result;
        cx.defer(move |cx| on_result(outcome, cx));
    }

    pub(crate) fn capture_contributed_confirm_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(confirm) = self.contributions.confirm_modal.as_ref() else {
            return false;
        };
        let seq = confirm.seq;
        match confirm_key(&confirm.focus, true, event, window, cx) {
            Some(ConfirmKey::Dismiss) => {
                self.settle_contributed_confirm(Some(seq), false, Some(window), cx);
                cx.notify();
            }
            Some(ConfirmKey::Confirm) => {
                self.settle_contributed_confirm(Some(seq), true, Some(window), cx);
                cx.notify();
            }
            None => {}
        }
        true
    }

    pub(crate) fn render_contributed_confirm(
        &mut self,
        viewport: (f32, f32),
        palette: DesktopPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let confirm = self.contributions.confirm_modal.as_mut()?;
        if confirm.needs_focus {
            confirm.restore_focus = window.focused(cx);
            window.focus(confirm.focus.initial(true), cx);
            confirm.needs_focus = false;
        }
        let seq = confirm.seq;
        let id = confirm.spec.id;
        let title = confirm.spec.title.clone();
        let body = confirm.spec.body.clone();
        let confirm_label = confirm.spec.confirm_label.clone();
        let cancel_label = confirm.spec.cancel_label.clone();
        let destructive = confirm.spec.destructive;
        let focus = confirm.focus.clone();
        let scroll = &confirm.scroll;

        let shell_dismiss = cx.weak_entity();
        let dismiss: ConfirmAction = Rc::new(move |window, cx| {
            if let Some(entity) = shell_dismiss.upgrade() {
                entity.update(cx, |shell, cx| {
                    shell.settle_contributed_confirm(Some(seq), false, Some(window), cx);
                    cx.notify();
                });
            }
        });
        let shell_confirm = cx.weak_entity();
        let accept: ConfirmAction = Rc::new(move |window, cx| {
            if let Some(entity) = shell_confirm.upgrade() {
                entity.update(cx, |shell, cx| {
                    shell.settle_contributed_confirm(Some(seq), true, Some(window), cx);
                    cx.notify();
                });
            }
        });

        let ids = ConfirmIds {
            dialog: id,
            close: "desktop.contrib.confirm.close",
            cancel: "desktop.contrib.confirm.cancel",
            confirm: "desktop.contrib.confirm.confirm",
            close_icon: ui::snap_id!("{id}.close_icon"),
            title: ui::snap_id!("{id}.title"),
            body: ui::snap_id!("{id}.body"),
            description: ui::snap_id!("{id}.description"),
        };
        let snaps = ConfirmSnapshots {
            dialog: ui::snap_id!("{id}"),
            close: ui::snap_id!("{id}.close"),
            cancel: ui::snap_id!("{id}.cancel"),
            confirm: ui::snap_id!("{id}.confirm"),
        };

        let card = ConfirmModal {
            ids,
            title,
            description: body,
            confirm_label,
            language: self.state.locale().code(),
            writable: true,
            focus: &focus,
            scroll,
            entity: cx.entity_id(),
            viewport,
            theme: self.state.theme,
            palette,
            dismiss: Rc::clone(&dismiss),
            confirm: accept,
        }
        .render_styled(destructive, cancel_label, Some(snaps), Some(window));

        let layer = div()
            .id("desktop.contrib.confirm.layer")
            .on_key_down(cx.listener(move |shell, event: &KeyDownEvent, window, cx| {
                let _ = shell.capture_contributed_confirm_key(event, window, cx);
            }));

        Some(float_confirm(
            layer,
            "desktop.contrib.confirm.backdrop",
            card,
            (palette, window.viewport_size()),
            (&dismiss, false),
        ))
    }
}
