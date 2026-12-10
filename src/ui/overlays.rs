//! Global UX overlays & popovers:
//! - Toast notifications with optional actions (Undo remove recent, Undo delete signature,
//!   Reveal in Explorer, Open copy in new tab)
//! - Confirmation modals protecting unsaved work (unsaved signatures on tab/window close,
//!   discarding signature drawing)
//! - Keyboard shortcuts cheat-sheet (`F1` / `?`)
//! - In-document text search bar (`Ctrl+F`) backed by background page text extraction
//! - Zoom preset popover, Split pane document picker popover, and right-click context menu.

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, CursorStyle, Entity, FontWeight, MouseButton, SharedString, Window, div,
    prelude::*, px, rgb, rgba,
};

use super::icons;
use super::password;
use super::sign;
use super::text_input::TextInput;
use super::text_select;
use super::theme::{FONT_UI, TITLEBAR_H, TOOLBAR_H, Theme, icon, tooltip};
use super::Viewer;
use crate::app_state::RecentDoc;
use crate::engine::DocState;
use crate::sign::SignatureAsset;
use crate::split::SplitLayout;
use crate::tab::Fit;

const TOAST_TTL: Duration = Duration::from_secs(6);

// ============================================================================
// Toast Notifications
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToastTone {
    Info,
    Good,
    Warning,
    Bad,
}

#[derive(Clone)]
pub enum ToastAction {
    UndoRemoveRecent(RecentDoc),
    UndoDeleteSignature(SignatureAsset),
    RevealInExplorer(String),
    OpenUrl(String),
}

impl ToastAction {
    fn label(&self) -> &'static str {
        match self {
            ToastAction::UndoRemoveRecent(_) | ToastAction::UndoDeleteSignature(_) => "Annulla",
            ToastAction::RevealInExplorer(_) => "Mostra nella cartella",
            ToastAction::OpenUrl(_) => "Apri release",
        }
    }
}

#[derive(Clone)]
pub struct Toast {
    pub id: u64,
    pub message: String,
    pub tone: ToastTone,
    pub action: Option<ToastAction>,
    pub secondary: Option<ToastAction>,
    pub expires_at: Instant,
}

// ============================================================================
// Confirmation Modal
// ============================================================================

#[derive(Clone)]
pub enum ConfirmKind {
    CloseTabUnsaved { tab_id: u64, doc_name: String, count: usize },
    CloseWindowUnsaved { total_count: usize, docs_count: usize },
    DiscardSignatureCreator,
    InstallUpdateUnsaved { tag: String, total_count: usize, docs_count: usize, creator_dirty: bool },
}

// ============================================================================
// Popovers (Zoom menu, Pane document picker, Context menu)
// ============================================================================

#[derive(Clone, Copy, PartialEq)]
pub enum Popover {
    ZoomMenu,
    PanePicker { pane: usize, x: f32, y: f32 },
    ContextMenu { pane: usize, page: Option<usize>, x: f32, y: f32 },
}

// ============================================================================
// In-Document Search (`Ctrl+F`)
// ============================================================================

pub struct SearchHit {
    pub page: usize,
    pub count: usize,
}

struct SearchIndexJob {
    doc_generation: u64,
    rx: mpsc::Receiver<Vec<String>>,
}

pub struct DocSearch {
    pub open: bool,
    pub input: Entity<TextInput>,
    indexed_gen: u64,
    pages_text: Vec<String>,
    job: Option<SearchIndexJob>,
    pub hits: Vec<SearchHit>,
    pub total_occurrences: usize,
    pub cursor: usize,
}

impl DocSearch {
    pub fn new(input: Entity<TextInput>) -> Self {
        Self {
            open: false,
            input,
            indexed_gen: 0,
            pages_text: Vec::new(),
            job: None,
            hits: Vec::new(),
            total_occurrences: 0,
            cursor: 0,
        }
    }

    pub fn is_indexing(&self, doc_gen: u64) -> bool {
        self.job.as_ref().is_some_and(|j| j.doc_generation == doc_gen)
    }

    pub fn ensure_indexed(&mut self, doc: &Arc<DocState>, waker: Option<crate::engine::Waker>) {
        if self.indexed_gen == doc.generation || self.is_indexing(doc.generation) {
            return;
        }
        self.pages_text.clear();
        self.hits.clear();
        self.total_occurrences = 0;
        self.cursor = 0;

        let doc = doc.clone();
        let gen = doc.generation;
        let (tx, rx) = mpsc::channel();
        self.job = Some(SearchIndexJob { doc_generation: gen, rx });
        let _ = std::thread::Builder::new().name("pdf-text-index".into()).spawn(move || {
            let n = doc.page_count();
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    doc.pdf.page_text(i).plain_text().to_lowercase()
                }))
                .unwrap_or_default();
                out.push(text);
            }
            let _ = tx.send(out);
            if let Some(w) = waker {
                w();
            }
        });
    }

    pub fn poll(&mut self, active_gen: u64, query: &str) -> bool {
        let Some(job) = self.job.as_ref() else { return false };
        match job.rx.try_recv() {
            Ok(pages) => {
                let gen = job.doc_generation;
                self.job = None;
                if gen == active_gen {
                    self.indexed_gen = gen;
                    self.pages_text = pages;
                    self.recompute(query);
                    return true;
                }
                false
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.job = None;
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
        }
    }

    pub fn recompute(&mut self, query: &str) {
        self.hits.clear();
        self.total_occurrences = 0;
        self.cursor = 0;
        let q = query.trim().to_lowercase();
        if q.is_empty() || self.pages_text.is_empty() {
            return;
        }
        for (page, text) in self.pages_text.iter().enumerate() {
            let count = text.matches(&q).count();
            if count > 0 {
                self.total_occurrences += count;
                self.hits.push(SearchHit { page, count });
            }
        }
    }

    pub fn step(&mut self, delta: i32) -> Option<usize> {
        if self.hits.is_empty() {
            return None;
        }
        let n = self.hits.len() as i32;
        self.cursor = (self.cursor as i32 + delta).rem_euclid(n) as usize;
        Some(self.hits[self.cursor].page)
    }

    pub fn current_page(&self) -> Option<usize> {
        self.hits.get(self.cursor).map(|h| h.page)
    }
}

// ============================================================================
// Aggregate Overlay State on Viewer
// ============================================================================

pub struct OverlayState {
    pub toast: Option<Toast>,
    next_toast_id: u64,
    pub confirm: Option<ConfirmKind>,
    pub shortcuts_open: bool,
    pub popover: Option<Popover>,
    pub search: DocSearch,
    pub page_error_until: Option<Instant>,
    pub allow_close_once: bool,
}

impl OverlayState {
    pub fn new(search_input: Entity<TextInput>) -> Self {
        Self {
            toast: None,
            next_toast_id: 1,
            confirm: None,
            shortcuts_open: false,
            popover: None,
            search: DocSearch::new(search_input),
            page_error_until: None,
            allow_close_once: false,
        }
    }

    pub fn notify_toast(
        &mut self,
        message: impl Into<String>,
        tone: ToastTone,
        action: Option<ToastAction>,
        secondary: Option<ToastAction>,
    ) {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        self.toast = Some(Toast {
            id,
            message: message.into(),
            tone,
            action,
            secondary,
            expires_at: Instant::now() + TOAST_TTL,
        });
    }

    pub fn poll(&mut self, active_gen: u64, search_query: &str) -> bool {
        let mut changed = false;
        let now = Instant::now();
        if self.toast.as_ref().is_some_and(|t| now >= t.expires_at) {
            self.toast = None;
            changed = true;
        }
        if self.page_error_until.is_some_and(|t| now >= t) {
            self.page_error_until = None;
            changed = true;
        }
        if self.search.poll(active_gen, search_query) {
            changed = true;
        }
        changed
    }
}

// ============================================================================
// Actions
// ============================================================================

pub fn run_toast_action(viewer: &mut Viewer, action: ToastAction, _window: &mut Window, cx: &mut Context<Viewer>) {
    viewer.overlays.toast = None;
    match action {
        ToastAction::UndoRemoveRecent(doc) => {
            viewer.home.store.restore_recent(doc);
            super::home::refresh_covers(viewer);
        }
        ToastAction::UndoDeleteSignature(asset) => {
            sign::restore_asset(viewer, asset);
        }
        ToastAction::RevealInExplorer(path) => {
            cx.reveal_path(std::path::Path::new(&path));
        }
        ToastAction::OpenUrl(url) => {
            cx.open_url(&url);
        }
    }
    cx.notify();
}

pub fn open_doc_search(viewer: &mut Viewer, window: &mut Window, cx: &mut Context<Viewer>) {
    let Some(doc) = viewer.tab().doc.clone() else { return };
    viewer.overlays.popover = None;
    viewer.overlays.search.open = true;
    viewer.overlays.search.ensure_indexed(&doc, viewer.waker.clone());
    viewer.overlays.search.input.update(cx, |inp, cx| inp.select_all_and_focus(window, cx));
    let q = viewer.overlays.search.input.read(cx).text().to_string();
    viewer.overlays.search.recompute(&q);
    cx.notify();
}

pub fn close_doc_search(viewer: &mut Viewer, window: &mut Window, cx: &mut Context<Viewer>) {
    viewer.overlays.search.open = false;
    viewer.focus_root(window);
    cx.notify();
}

pub fn on_doc_search_changed(viewer: &mut Viewer, window: &mut Window, cx: &mut Context<Viewer>) {
    if let Some(doc) = viewer.tab().doc.clone() {
        viewer.overlays.search.ensure_indexed(&doc, viewer.waker.clone());
    }
    let q = viewer.overlays.search.input.read(cx).text().to_string();
    viewer.overlays.search.recompute(&q);
    if let Some(page) = viewer.overlays.search.current_page() {
        viewer.goto_page(page, window, cx);
    } else {
        cx.notify();
    }
}

pub fn step_doc_search(viewer: &mut Viewer, delta: i32, window: &mut Window, cx: &mut Context<Viewer>) {
    if let Some(page) = viewer.overlays.search.step(delta) {
        viewer.goto_page(page, window, cx);
    }
}

// ============================================================================
// Rendering: Toast Banner
// ============================================================================

pub fn render_toast(viewer: &Viewer, theme: &Theme, cx: &mut Context<Viewer>) -> Option<AnyElement> {
    let toast = viewer.overlays.toast.as_ref()?;
    let (accent_col, dot_col) = match toast.tone {
        ToastTone::Info => (theme.accent, theme.accent),
        ToastTone::Good => (theme.good, theme.good),
        ToastTone::Warning => (theme.warning, theme.warning),
        ToastTone::Bad => (theme.danger, theme.danger),
    };

    let mut row = div()
        .id(SharedString::from(format!("toast-{}", toast.id)))
        .max_w(px(560.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(12.0))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(theme.modal_shadow())
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(div().size(px(8.0)).rounded_full().bg(dot_col).flex_shrink_0())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(FONT_UI)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.ink)
                .child(toast.message.clone()),
        );

    if let Some(act) = toast.action.clone() {
        let lbl = act.label();
        row = row.child(
            div()
                .id("toast-action-1")
                .h(px(26.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .bg(theme.accent_soft)
                .hover(|s| s.bg(theme.accent_border))
                .cursor(CursorStyle::PointingHand)
                .flex()
                .items_center()
                .font_family(FONT_UI)
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(accent_col)
                .whitespace_nowrap()
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    run_toast_action(this, act.clone(), window, cx);
                }))
                .child(lbl),
        );
    }

    if let Some(act2) = toast.secondary.clone() {
        let lbl = act2.label();
        row = row.child(
            div()
                .id("toast-action-2")
                .h(px(26.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.border)
                .hover(|s| s.bg(theme.surface_hover))
                .cursor(CursorStyle::PointingHand)
                .flex()
                .items_center()
                .font_family(FONT_UI)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.ink)
                .whitespace_nowrap()
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    run_toast_action(this, act2.clone(), window, cx);
                }))
                .child(lbl),
        );
    }

    row = row.child(
        div()
            .id("toast-dismiss")
            .size(px(22.0))
            .rounded(px(5.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::PointingHand)
            .hover(|s| s.bg(theme.surface_hover))
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.overlays.toast = None;
                cx.notify();
            }))
            .child(icon(icons::X, px(12.0), theme.ink_muted)),
    );

    Some(
        div()
            .absolute()
            .right(px(22.0))
            .bottom(px(22.0))
            .child(row)
            .into_any_element(),
    )
}

// ============================================================================
// Rendering: Confirmation Modal
// ============================================================================

pub fn render_confirm(viewer: &Viewer, theme: &Theme, cx: &mut Context<Viewer>) -> Option<AnyElement> {
    let kind = viewer.overlays.confirm.clone()?;

    let (title, body, primary_lbl, danger_lbl, cancel_lbl) = match &kind {
        ConfirmKind::CloseTabUnsaved { doc_name, count, .. } => {
            let plural = if *count == 1 { "1 firma non salvata".to_string() } else { format!("{count} firme non salvate") };
            (
                format!("Salvare le firme prima di chiudere?"),
                format!("Hai {plural} su \u{201C}{doc_name}\u{201D}. Se chiudi ora senza salvare andranno perse."),
                Some("Salva PDF firmato\u{2026}"),
                "Scarta e chiudi",
                "Annulla",
            )
        }
        ConfirmKind::CloseWindowUnsaved { total_count, docs_count } => {
            let plural = if *total_count == 1 { "1 firma non salvata".to_string() } else { format!("{total_count} firme non salvate") };
            let docs = if *docs_count == 1 { "1 documento".to_string() } else { format!("{docs_count} documenti") };
            (
                "Chiudere senza salvare le firme?".to_string(),
                format!("Hai {plural} in {docs}. Vuoi tornare indietro per salvarle oppure uscire comunque?"),
                None,
                "Chiudi senza salvare",
                "Torna ai documenti",
            )
        }
        ConfirmKind::DiscardSignatureCreator => (
            "Scartare la firma in corso?".to_string(),
            "La firma che stai creando non \u{00E8} ancora stata salvata nella libreria.".to_string(),
            None,
            "Scarta firma",
            "Continua a modificare",
        ),
        ConfirmKind::InstallUpdateUnsaved { tag, total_count, docs_count, creator_dirty } => {
            let body = if *total_count > 0 {
                let plural = if *total_count == 1 { "1 firma non salvata".to_string() } else { format!("{total_count} firme non salvate") };
                let docs = if *docs_count == 1 { "1 documento".to_string() } else { format!("{docs_count} documenti") };
                let extra = if *creator_dirty { " e una firma in creazione" } else { "" };
                format!("Hai {plural} in {docs}{extra}. L\u{2019}aggiornamento a {tag} chiuder\u{00E0} e riavvier\u{00E0} l\u{2019}app: se continui ora le firme non salvate andranno perse.")
            } else {
                format!("Stai creando una firma non ancora salvata nella libreria. L\u{2019}aggiornamento a {tag} chiuder\u{00E0} e riavvier\u{00E0} l\u{2019}app: se continui ora andr\u{00E0} persa.")
            };
            (
                "Salvare le firme prima di aggiornare?".to_string(),
                body,
                None,
                "Aggiorna e chiudi",
                "Annulla",
            )
        }
    };

    let kind_danger = kind.clone();
    let kind_primary = kind.clone();

    let mut actions = div().flex().flex_row().items_center().justify_end().gap(px(8.0)).pt(px(6.0));

    actions = actions.child(
        div()
            .id("confirm-cancel")
            .h(px(34.0))
            .px(px(14.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .cursor(CursorStyle::PointingHand)
            .hover(|s| s.bg(theme.surface_hover))
            .font_family(FONT_UI)
            .text_size(px(13.0))
            .text_color(theme.ink)
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.overlays.confirm = None;
                cx.notify();
            }))
            .child(cancel_lbl),
    );

    actions = actions.child(
        div()
            .id("confirm-danger")
            .h(px(34.0))
            .px(px(14.0))
            .rounded(px(8.0))
            .bg(theme.danger_soft)
            .border_1()
            .border_color(theme.danger)
            .hover(|s| s.bg(theme.danger))
            .flex()
            .items_center()
            .cursor(CursorStyle::PointingHand)
            .font_family(FONT_UI)
            .text_size(px(13.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.danger)
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.overlays.confirm = None;
                match &kind_danger {
                    ConfirmKind::CloseTabUnsaved { tab_id, .. } => {
                        this.force_close_tab_id(*tab_id, window, cx);
                    }
                    ConfirmKind::CloseWindowUnsaved { .. } => {
                        this.overlays.allow_close_once = true;
                        window.remove_window();
                        cx.quit();
                    }
                    ConfirmKind::DiscardSignatureCreator => {
                        sign::force_close_creator(this);
                        cx.notify();
                    }
                    ConfirmKind::InstallUpdateUnsaved { .. } => {
                        this.finish_apply_update(window, cx);
                    }
                }
            }))
            .child(danger_lbl),
    );

    if let Some(plbl) = primary_lbl {
        actions = actions.child(
            div()
                .id("confirm-primary")
                .h(px(34.0))
                .px(px(16.0))
                .rounded(px(8.0))
                .bg(theme.accent)
                .hover(|s| s.bg(theme.accent_hover))
                .flex()
                .items_center()
                .cursor(CursorStyle::PointingHand)
                .font_family(FONT_UI)
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(0xFFFFFF))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.overlays.confirm = None;
                    if let ConfirmKind::CloseTabUnsaved { tab_id, .. } = &kind_primary {
                        this.switch_tab_id(*tab_id, window, cx);
                        this.sign.active = true;
                        sign::trigger_save(this, cx);
                        cx.notify();
                    }
                }))
                .child(plbl),
        );
    }

    let card = div()
        .w(px(460.0))
        .p(px(24.0))
        .rounded(px(16.0))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(theme.modal_shadow())
        .flex()
        .flex_col()
        .gap(px(14.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(
                    div()
                        .size(px(38.0))
                        .rounded(px(10.0))
                        .bg(theme.warning_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(icons::ALERT, px(18.0), theme.warning)),
                )
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(15.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.ink)
                        .child(title),
                ),
        )
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(13.0))
                .text_color(theme.ink_muted)
                .child(body),
        )
        .child(actions);

    Some(
        div()
            .id("confirm-scrim")
            .absolute()
            .inset_0()
            .bg(theme.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.overlays.confirm = None;
                    cx.notify();
                }),
            )
            .child(card)
            .into_any_element(),
    )
}

// ============================================================================
// Rendering: Keyboard Shortcuts Modal (`F1` / `?`)
// ============================================================================

pub fn render_shortcuts(viewer: &Viewer, theme: &Theme, cx: &mut Context<Viewer>) -> Option<AnyElement> {
    if !viewer.overlays.shortcuts_open {
        return None;
    }

    let section = |heading: &'static str, rows: &[(&'static str, &'static str)]| {
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .font_family(FONT_UI)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.accent)
                    .child(heading),
            );
        for (label, key) in rows {
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(12.5))
                            .text_color(theme.ink)
                            .child(*label),
                    )
                    .child(
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(theme.well)
                            .border_1()
                            .border_color(theme.hairline)
                            .font_family(FONT_UI)
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.ink_muted)
                            .whitespace_nowrap()
                            .child(*key),
                    ),
            );
        }
        col
    };

    let card = div()
        .w(px(640.0))
        .p(px(24.0))
        .rounded(px(16.0))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(theme.modal_shadow())
        .flex()
        .flex_col()
        .gap(px(18.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(icon(icons::KEYBOARD, px(18.0), theme.accent))
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(16.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.ink)
                                .child("Scorciatoie da tastiera"),
                        ),
                )
                .child(
                    div()
                        .id("shortcuts-close")
                        .size(px(28.0))
                        .rounded(px(7.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor(CursorStyle::PointingHand)
                        .hover(|s| s.bg(theme.surface_hover))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.overlays.shortcuts_open = false;
                            cx.notify();
                        }))
                        .child(icon(icons::X, px(14.0), theme.ink_muted)),
                ),
        )
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(24.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(16.0))
                        .child(section(
                            "LETTURA E NAVIGAZIONE",
                            &[
                                ("Pagina precedente / successiva", "\u{2190} / \u{2192}"),
                                ("Scorri di una schermata", "Spazio / Maiusc+Spazio"),
                                ("Prima / ultima pagina", "Home / Fine"),
                                ("Vai alla pagina", "Ctrl+G"),
                                ("Cerca nel documento", "Ctrl+F"),
                                ("Copia testo selezionato", "Ctrl+C"),
                                ("Seleziona testo della pagina", "Ctrl+A"),
                                ("Strumento seleziona / mano", "V / H"),
                                ("Barra laterale miniature", "Ctrl+B"),
                            ],
                        ))
                        .child(section(
                            "ZOOM E VISTA",
                            &[
                                ("Ingrandisci / riduci", "+ / \u{2212} oppure Ctrl+Rotella"),
                                ("Dimensioni reali (100%)", "Ctrl+0"),
                                ("Adatta alla larghezza", "W"),
                                ("Adatta alla pagina", "P"),
                                ("Zoom rapido sul punto", "Doppio clic"),
                            ],
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(16.0))
                        .child(section(
                            "SCHEDE E AFFIANCAMENTO",
                            &[
                                ("Apri un PDF", "Ctrl+O"),
                                ("Nuova scheda / Home", "Ctrl+T"),
                                ("Chiudi scheda corrente", "Ctrl+W"),
                                ("Cambia scheda", "Ctrl+Tab / Ctrl+1\u{2013}9"),
                                ("Affianca / Impila", "Ctrl+\\ / Ctrl+Maiusc+\\"),
                                ("Trascina scheda in basso", "Affianca sul lato"),
                            ],
                        ))
                        .child(section(
                            "DOCUMENTI E FIRMA",
                            &[
                                ("Annulla / Ripeti firma", "Ctrl+Z / Ctrl+Y"),
                                ("Elimina firma selezionata", "Canc / Backspace"),
                                ("Stampa documento", "Ctrl+P"),
                                ("Chiudi menu / esci da modalit\u{00E0}", "Esc"),
                                ("Apri queste scorciatoie", "F1"),
                            ],
                        )),
                ),
        );

    Some(
        div()
            .id("shortcuts-scrim")
            .absolute()
            .inset_0()
            .bg(theme.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.overlays.shortcuts_open = false;
                    cx.notify();
                }),
            )
            .child(card)
            .into_any_element(),
    )
}

// ============================================================================
// Rendering: Floating In-Document Search Bar (`Ctrl+F`)
// ============================================================================

pub fn render_doc_search(viewer: &Viewer, theme: &Theme, window: &Window, cx: &mut Context<Viewer>) -> Option<AnyElement> {
    if !viewer.overlays.search.open || viewer.home.is_showing() || viewer.tab().doc.is_none() {
        return None;
    }
    let s = &viewer.overlays.search;
    let query = s.input.read(cx).text().to_string();
    let doc_gen = viewer.tab().generation;
    let indexing = s.is_indexing(doc_gen);

    let status_txt = if query.trim().is_empty() {
        String::new()
    } else if indexing {
        "Indicizzazione\u{2026}".to_string()
    } else if s.hits.is_empty() {
        "0 risultati".to_string()
    } else {
        let hit = &s.hits[s.cursor];
        let cur_page = hit.page + 1;
        if s.total_occurrences > s.hits.len() {
            format!(
                "{} / {} · pag. {} ({} occ.)",
                s.cursor + 1,
                s.hits.len(),
                cur_page,
                hit.count
            )
        } else {
            format!("{} / {} · pag. {}", s.cursor + 1, s.hits.len(), cur_page)
        }
    };

    let focused = s.input.read(cx).is_focused(window);
    let top_y = TITLEBAR_H + TOOLBAR_H + if viewer.sign.active { 56.0 } else { 0.0 } + 10.0;

    Some(
        div()
            .id("doc-search-bar")
            .absolute()
            .top(px(top_y))
            .right(px(24.0))
            .h(px(40.0))
            .px(px(10.0))
            .rounded(px(10.0))
            .bg(theme.surface)
            .border_1()
            .border_color(if focused { theme.accent } else { theme.border })
            .shadow(theme.card_shadow())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(icon(icons::SEARCH, px(14.0), theme.ink_subtle))
            .child(div().w(px(190.0)).h_full().flex().items_center().child(s.input.clone()))
            .when(!status_txt.is_empty(), |el| {
                el.child(
                    div()
                        .px(px(4.0))
                        .font_family(FONT_UI)
                        .text_size(px(11.5))
                        .text_color(if s.hits.is_empty() && !indexing { theme.danger } else { theme.ink_muted })
                        .whitespace_nowrap()
                        .child(status_txt),
                )
            })
            .child(div().w(px(1.0)).h(px(18.0)).bg(theme.hairline))
            .child(
                div()
                    .id("doc-search-prev")
                    .size(px(26.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .hover(|st| st.bg(theme.surface_hover))
                    .tooltip(tooltip("Risultato precedente", Some("Maiusc+Invio")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        step_doc_search(this, -1, window, cx);
                    }))
                    .child(icon(icons::CHEVRON_UP, px(14.0), theme.ink_muted)),
            )
            .child(
                div()
                    .id("doc-search-next")
                    .size(px(26.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .hover(|st| st.bg(theme.surface_hover))
                    .tooltip(tooltip("Risultato successivo", Some("Invio")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        step_doc_search(this, 1, window, cx);
                    }))
                    .child(icon(icons::CHEVRON_DOWN, px(14.0), theme.ink_muted)),
            )
            .child(
                div()
                    .id("doc-search-close")
                    .size(px(26.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .hover(|st| st.bg(theme.surface_hover))
                    .tooltip(tooltip("Chiudi ricerca", Some("Esc")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        close_doc_search(this, window, cx);
                    }))
                    .child(icon(icons::X, px(13.0), theme.ink_muted)),
            )
            .into_any_element(),
    )
}

// ============================================================================
// Rendering: Popover Menus (Zoom, Pane Document Picker, Context Menu)
// ============================================================================

fn menu_item(
    theme: &Theme,
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
    ic: Option<&'static str>,
    active: bool,
    disabled: bool,
    on_press: impl Fn(&mut Viewer, &mut Window, &mut Context<Viewer>) + 'static,
    cx: &mut Context<Viewer>,
) -> impl IntoElement {
    let mut row = div()
        .id(id.into())
        .w_full()
        .h(px(30.0))
        .px(px(10.0))
        .rounded(px(6.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(14.0))
        .bg(if active { theme.accent_soft } else { rgba(0x00000000) });

    if !disabled {
        row = row
            .cursor(CursorStyle::PointingHand)
            .hover(|s| if active { s.bg(theme.accent_soft) } else { s.bg(theme.surface_hover) })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.overlays.popover = None;
                on_press(this, window, cx);
            }));
    }

    let mut left = div().flex().flex_row().items_center().gap(px(8.0)).min_w_0();
    if let Some(icon_path) = ic {
        left = left.child(icon(
            icon_path,
            px(13.5),
            if disabled {
                theme.ink_subtle
            } else if active {
                theme.accent
            } else {
                theme.ink_muted
            },
        ));
    }
    left = left.child(
        div()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .font_family(FONT_UI)
            .text_size(px(12.5))
            .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
            .text_color(if disabled {
                theme.ink_subtle
            } else if active {
                theme.accent
            } else {
                theme.ink
            })
            .child(label.into()),
    );

    row = row.child(left);
    if let Some(sc) = shortcut {
        row = row.child(
            div()
                .font_family(FONT_UI)
                .text_size(px(11.0))
                .text_color(theme.ink_subtle)
                .whitespace_nowrap()
                .child(sc),
        );
    }
    row
}

pub fn render_popover(viewer: &Viewer, theme: &Theme, window: &Window, cx: &mut Context<Viewer>) -> Option<AnyElement> {
    let pop = viewer.overlays.popover?;
    let vp = window.viewport_size();
    let win_w = f32::from(vp.width).max(600.0);
    let win_h = f32::from(vp.height).max(400.0);

    let card: AnyElement = match pop {
        Popover::ZoomMenu => {
            let tab = viewer.tab();
            let mut list = div()
                .w(px(214.0))
                .p(px(5.0))
                .rounded(px(10.0))
                .bg(theme.surface)
                .border_1()
                .border_color(theme.border)
                .shadow(theme.modal_shadow())
                .flex()
                .flex_col()
                .gap(px(2.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

            for pct in [50usize, 75, 100, 125, 150, 200, 300] {
                let target = pct as f32 / 100.0;
                let active = tab.fit == Fit::None && (tab.zoom - target).abs() < 0.02;
                let sc = if pct == 100 { Some("Ctrl+0") } else { None };
                list = list.child(menu_item(
                    theme,
                    format!("zm-{pct}"),
                    format!("{pct}%"),
                    sc,
                    if active { Some(icons::CHECK) } else { None },
                    active,
                    false,
                    move |this, w, cx| this.set_zoom_exact(target, w, cx),
                    cx,
                ));
            }
            list = list
                .child(div().my(px(4.0)).h(px(1.0)).w_full().bg(theme.hairline))
                .child(menu_item(
                    theme,
                    "zm-fit-w",
                    "Adatta alla larghezza",
                    Some("W"),
                    Some(icons::FIT_WIDTH),
                    tab.fit == Fit::Width,
                    false,
                    |this, w, cx| this.set_fit(Fit::Width, w, cx),
                    cx,
                ))
                .child(menu_item(
                    theme,
                    "zm-fit-p",
                    "Adatta alla pagina",
                    Some("P"),
                    Some(icons::FIT_PAGE),
                    tab.fit == Fit::Page,
                    false,
                    |this, w, cx| this.set_fit(Fit::Page, w, cx),
                    cx,
                ));

            let x = (win_w * 0.5 - 88.0).clamp(16.0, win_w - 230.0);
            let y = TITLEBAR_H + TOOLBAR_H + 4.0;
            div().absolute().left(px(x)).top(px(y)).child(list).into_any_element()
        }
        Popover::PanePicker { pane, x, y } => {
            let current_id = viewer.split.panes[pane.min(1)].tab_id;
            let other_id = viewer.split.panes[1 - pane.min(1)].tab_id;
            let other_has_doc = viewer.tabs.get(other_id).is_some_and(|t| t.doc.is_some());

            let mut list = div()
                .w(px(270.0))
                .p(px(5.0))
                .rounded(px(10.0))
                .bg(theme.surface)
                .border_1()
                .border_color(theme.border)
                .shadow(theme.modal_shadow())
                .flex()
                .flex_col()
                .gap(px(2.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .px(px(10.0))
                        .py(px(5.0))
                        .font_family(FONT_UI)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.ink_subtle)
                        .child("MOSTRA IN QUESTO PANNELLO"),
                );

            for t in viewer.tabs.iter().filter(|t| t.doc.is_some() && t.clone_of.is_none()) {
                let tid = t.id;
                let active = tid == current_id;
                let suffix = if tid == other_id { " (altro pannello)" } else { "" };
                list = list.child(menu_item(
                    theme,
                    format!("pp-tab-{tid}"),
                    format!("{}{}", t.title(), suffix),
                    None,
                    Some(if active { icons::CHECK } else { icons::FILE_TEXT }),
                    active,
                    false,
                    move |this, w, cx| this.assign_tab_to_pane(pane, tid, w, cx),
                    cx,
                ));
            }

            list = list.child(div().my(px(4.0)).h(px(1.0)).w_full().bg(theme.hairline));
            if other_has_doc {
                list = list.child(menu_item(
                    theme,
                    "pp-dup-other",
                    "Confronta lo stesso PDF",
                    None,
                    Some(icons::COPY),
                    false,
                    false,
                    move |this, w, cx| this.duplicate_into_pane(pane, other_id, w, cx),
                    cx,
                ));
            }
            list = list.child(menu_item(
                theme,
                "pp-open-file",
                "Apri un altro PDF\u{2026}",
                None,
                Some(icons::FOLDER_OPEN),
                false,
                false,
                move |this, w, cx| this.open_dialog_in(pane, w, cx),
                cx,
            ));

            let px_x = x.clamp(12.0, (win_w - 282.0).max(12.0));
            let px_y = y.clamp(TITLEBAR_H + TOOLBAR_H, (win_h - 260.0).max(TITLEBAR_H + TOOLBAR_H));
            div().absolute().left(px(px_x)).top(px(px_y)).child(list).into_any_element()
        }
        Popover::ContextMenu { pane, page, x, y } => {
            let tab_id = viewer.split.panes[pane.min(1)].tab_id;
            let tab = viewer.tabs.get(tab_id).unwrap_or_else(|| viewer.tab());
            let target_tab_id = tab.id;
            let target_page = page.unwrap_or(tab.current);
            let has_doc = tab.doc.is_some();
            let has_sel = viewer.text_sel.has_selection_for(tab);
            let can_copy = tab.doc.as_ref().is_none_or(|d| text_select::copy_allowed(d));
            let encrypted = sign::doc_encrypted(tab);
            let doc_path = tab.doc.as_ref().map(|d| d.path.clone());
            let mut item_count = 0usize;
            let mut div_count = 0usize;

            let mut list = div()
                .w(px(252.0))
                .p(px(5.0))
                .rounded(px(10.0))
                .bg(theme.surface)
                .border_1()
                .border_color(theme.border)
                .shadow(theme.modal_shadow())
                .flex()
                .flex_col()
                .gap(px(2.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

            if has_sel {
                item_count += 3;
                div_count += 1;
                list = list
                    .child(menu_item(
                        theme,
                        "ctx-copy-sel",
                        if can_copy { "Copia testo" } else { "Copia testo (protetto)" },
                        Some("Ctrl+C"),
                        Some(if can_copy { icons::COPY } else { icons::LOCK }),
                        can_copy,
                        !can_copy,
                        |this, _, cx| {
                            text_select::copy_selection(this, cx);
                        },
                        cx,
                    ))
                    .child(menu_item(
                        theme,
                        "ctx-search-sel",
                        "Cerca testo selezionato",
                        None,
                        Some(icons::SEARCH),
                        false,
                        !can_copy,
                        |this, w, cx| {
                            text_select::search_selection(this, w, cx);
                        },
                        cx,
                    ))
                    .child(menu_item(
                        theme,
                        "ctx-clear-sel",
                        "Deseleziona",
                        Some("Esc"),
                        Some(icons::X),
                        false,
                        false,
                        |this, _, cx| {
                            this.text_sel.clear();
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(div().my(px(4.0)).h(px(1.0)).w_full().bg(theme.hairline));
            }

            item_count += 10 + usize::from(doc_path.is_some());
            div_count += 3;
            list = list
                .child(menu_item(
                    theme,
                    "ctx-select-page",
                    "Seleziona testo della pagina",
                    Some("Ctrl+A"),
                    Some(icons::TEXT_CURSOR),
                    false,
                    !has_doc || viewer.sign.active,
                    move |this, _, cx| text_select::select_page_all_at(this, target_tab_id, target_page, cx),
                    cx,
                ))
                .child(menu_item(
                    theme,
                    "ctx-search",
                    "Cerca nel documento",
                    Some("Ctrl+F"),
                    Some(icons::SEARCH),
                    false,
                    !has_doc,
                    |this, w, cx| open_doc_search(this, w, cx),
                    cx,
                ))
                .child(menu_item(
                    theme,
                    "ctx-goto",
                    "Vai alla pagina\u{2026}",
                    Some("Ctrl+G"),
                    Some(icons::BOOK_OPEN),
                    false,
                    !has_doc,
                    |this, w, cx| {
                        this.page_input.update(cx, |inp, cx| inp.select_all_and_focus(w, cx));
                    },
                    cx,
                ))
                .child(div().my(px(4.0)).h(px(1.0)).w_full().bg(theme.hairline))
                .child(menu_item(
                    theme,
                    "ctx-fit-w",
                    "Adatta alla larghezza",
                    Some("W"),
                    Some(icons::FIT_WIDTH),
                    tab.fit == Fit::Width,
                    !has_doc,
                    |this, w, cx| this.set_fit(Fit::Width, w, cx),
                    cx,
                ))
                .child(menu_item(
                    theme,
                    "ctx-fit-p",
                    "Adatta alla pagina",
                    Some("P"),
                    Some(icons::FIT_PAGE),
                    tab.fit == Fit::Page,
                    !has_doc,
                    |this, w, cx| this.set_fit(Fit::Page, w, cx),
                    cx,
                ))
                .child(menu_item(
                    theme,
                    "ctx-100",
                    "Dimensioni reali (100%)",
                    Some("Ctrl+0"),
                    None,
                    tab.fit == Fit::None && (tab.zoom - 1.0).abs() < 0.02,
                    !has_doc,
                    |this, w, cx| this.zoom_actual(w, cx),
                    cx,
                ))
                .child(div().my(px(4.0)).h(px(1.0)).w_full().bg(theme.hairline))
                .child(menu_item(
                    theme,
                    "ctx-split",
                    if viewer.split.is_split() { "Torna a vista singola" } else { "Affianca vista" },
                    Some("Ctrl+\\"),
                    Some(icons::SPLIT_VERTICAL),
                    false,
                    !has_doc,
                    |this, w, cx| this.toggle_split(SplitLayout::Vertical, w, cx),
                    cx,
                ))
                .child(menu_item(
                    theme,
                    "ctx-sign",
                    if viewer.sign.active { "Esci da Firma" } else { "Firma documento" },
                    None,
                    Some(icons::PEN),
                    viewer.sign.active,
                    !has_doc || encrypted,
                    |this, _, cx| {
                        sign::toggle(this);
                        cx.notify();
                    },
                    cx,
                ))
                .child(menu_item(
                    theme,
                    "ctx-protect",
                    "Proteggi con password\u{2026}",
                    None,
                    Some(icons::LOCK),
                    false,
                    !has_doc,
                    |this, w, cx| password::open_protect(this, w, cx),
                    cx,
                ))
                .child(div().my(px(4.0)).h(px(1.0)).w_full().bg(theme.hairline))
                .child(menu_item(
                    theme,
                    "ctx-print",
                    "Stampa\u{2026}",
                    Some("Ctrl+P"),
                    Some(icons::PRINTER),
                    false,
                    !has_doc,
                    |this, _, cx| this.print_active_doc(cx),
                    cx,
                ));

            if let Some(path) = doc_path {
                list = list.child(menu_item(
                    theme,
                    "ctx-reveal",
                    "Mostra file nella cartella",
                    None,
                    Some(icons::EXTERNAL),
                    false,
                    false,
                    move |_this, _, cx| cx.reveal_path(std::path::Path::new(&path)),
                    cx,
                ));
            }

            // 30px per item + 2px gap + 9px per divider + 16px outer padding/margin
            let menu_h = item_count as f32 * 32.0 + div_count as f32 * 11.0 + 20.0;
            let px_x = x.clamp(8.0, (win_w - 262.0).max(8.0));
            let px_y = y.clamp(TITLEBAR_H, (win_h - menu_h).max(TITLEBAR_H));
            div().absolute().left(px(px_x)).top(px(px_y)).child(list).into_any_element()
        }
    };

    Some(
        div()
            .id("popover-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.overlays.popover = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.overlays.popover = None;
                    cx.notify();
                }),
            )
            .child(card)
            .into_any_element(),
    )
}
