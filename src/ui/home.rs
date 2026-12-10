//! Everyday-user Home screen ("Documenti recenti") and 3-step editorial welcome tour.
//!
//! Designed around physical paper covers on a calm architectural shelf: the document's first
//! page is the hero, with quiet metadata underneath and zero developer clutter.

use std::collections::HashMap;
use std::path::PathBuf;

use gpui::{
    Context, CursorStyle, Entity, FontWeight, KeyDownEvent, MouseButton, ObjectFit, SharedString,
    Window, div, img, prelude::*, px, rgb,
};

use super::icons;
use super::overlays::{ToastAction, ToastTone};
use super::text_input::TextInput;
use super::theme::{FONT_SERIF, FONT_UI, TITLEBAR_H, Theme, icon, tooltip};
use super::Viewer;
use crate::app_state::{
    Cover, CoverResult, RecentDoc, Store, ThumbLoader, file_name, format_size, is_protected_error,
    load_cover, local_utc_offset, pages_label, parent_folder, path_hash, path_key, relative_time,
    resolve_stored_path, unix_now,
};
use crate::gfx::GpuImage;

const TOUR_STEPS: usize = 3;
/// Fixed timestamp for deterministic snapshot scenes (2026-12-04 15:30 UTC).
const SCENE_NOW: u64 = 1_796_398_200;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    Document,
    Home,
    Tour(usize),
}

struct Art {
    image: GpuImage,
    w: u32,
    h: u32,
}

impl Art {
    fn new(c: Cover) -> Art {
        Art {
            w: c.width,
            h: c.height,
            image: GpuImage::from_rgba(c.width, c.height, c.rgba),
        }
    }
}

enum CoverSlot {
    Loading,
    Ready(Art),
    Missing(Option<Art>),
    Protected,
    Unreadable,
}

enum NoticeKind {
    Missing,
    Unreadable(String),
}

struct Notice {
    path: String,
    kind: NoticeKind,
}

struct Opening {
    path: String,
    generation: u64,
    resume: Option<usize>,
}

pub struct Home {
    pub store: Store,
    pub screen: Screen,
    pub search_input: Entity<TextInput>,
    covers: HashMap<String, CoverSlot>,
    loader: Option<ThumbLoader>,
    started: bool,
    notice: Option<Notice>,
    opening: Option<Opening>,
    confirm_clear: bool,
    seen_generation: u64,
    recorded: u64,
    tracked_page: usize,
    now: u64,
    utc_offset: i64,
    frozen_clock: bool,
}

impl Home {
    pub fn new(ephemeral: bool, search_input: Entity<TextInput>) -> Home {
        let store = if ephemeral { Store::ephemeral() } else { Store::open_default() };
        let loader = (!ephemeral).then(|| ThumbLoader::spawn(store.thumbs_dir()));
        Home {
            store,
            screen: Screen::Document,
            search_input,
            covers: HashMap::new(),
            loader,
            started: false,
            notice: None,
            opening: None,
            confirm_clear: false,
            seen_generation: 0,
            recorded: 0,
            tracked_page: 0,
            now: if ephemeral { SCENE_NOW } else { unix_now() },
            utc_offset: if ephemeral { 0 } else { local_utc_offset() },
            frozen_clock: ephemeral,
        }
    }

    pub fn is_showing(&self) -> bool {
        self.screen != Screen::Document
    }

    pub fn is_tour(&self) -> bool {
        matches!(self.screen, Screen::Tour(_))
    }

    fn apply_cover(&mut self, path: &str, result: CoverResult) {
        let slot = match result {
            CoverResult::Ready(c) => CoverSlot::Ready(Art::new(c)),
            CoverResult::Missing(c) => CoverSlot::Missing(c.map(Art::new)),
            CoverResult::Protected => CoverSlot::Protected,
            CoverResult::Unreadable(_) => CoverSlot::Unreadable,
        };
        if let Some(notice) = self.notice.as_mut().filter(|n| path_key(&n.path) == path_key(path)) {
            if matches!(slot, CoverSlot::Missing(_)) {
                notice.kind = NoticeKind::Missing;
            }
        }
        self.covers.insert(path_key(path), slot);
    }

    fn request_covers(&mut self) {
        let wanted: Vec<String> = self.store.state().recent.iter().map(|r| r.path.clone()).collect();
        for path in wanted {
            let key = path_key(&path);
            match self.covers.get(&key) {
                None => {
                    self.covers.insert(key, CoverSlot::Loading);
                }
                Some(CoverSlot::Missing(_)) => {}
                Some(_) => continue,
            }
            match &self.loader {
                Some(loader) => loader.request(&path),
                None => {
                    let result = load_cover(None, &path);
                    self.apply_cover(&path, result);
                }
            }
        }
    }

    fn record(&mut self, path: &str, pages: usize, file_size: u64) -> String {
        let abs = resolve_stored_path(path);
        if self.frozen_clock {
            let now = self.now;
            self.store.update(|st| st.record_open_at(&abs, pages, file_size, now));
        } else {
            self.store.record_open(&abs, pages, file_size);
        }
        abs
    }

    fn refresh_clock(&mut self) -> bool {
        if self.frozen_clock {
            return false;
        }
        let now = unix_now();
        if now / 30 == self.now / 30 {
            return false;
        }
        self.now = now;
        self.utc_offset = local_utc_offset();
        true
    }
}

pub fn launch(s: &mut Viewer) {
    if s.home.store.state().needs_onboarding() {
        s.home.seen_generation = s.tab().generation;
        s.home.screen = Screen::Tour(0);
    } else {
        show(s);
    }
}

pub fn show(s: &mut Viewer) {
    let gen = s.tab().generation;
    let h = &mut s.home;
    h.seen_generation = gen;
    h.screen = Screen::Home;
    h.confirm_clear = false;
    h.refresh_clock();
    h.request_covers();
}

pub fn refresh_covers(s: &mut Viewer) {
    s.home.request_covers();
}

pub fn show_document(s: &mut Viewer) {
    s.home.screen = Screen::Document;
    s.home.notice = None;
    s.tabs.active_mut().dirty = true;
}

pub fn start_tour(s: &mut Viewer) {
    s.home.seen_generation = s.tab().generation;
    s.home.screen = Screen::Tour(0);
}

fn finish_tour(s: &mut Viewer, pick_file: bool, cx: &mut Context<Viewer>) {
    s.home.store.complete_onboarding();
    show(s);
    if pick_file {
        s.open_dialog(cx);
    }
}

fn tour_step(s: &mut Viewer, delta: i32) {
    if let Screen::Tour(step) = s.home.screen {
        let next = (step as i32 + delta).clamp(0, TOUR_STEPS as i32 - 1) as usize;
        s.home.screen = Screen::Tour(next);
    }
}

pub fn on_document_installed(s: &mut Viewer, tab_id: u64) {
    let Some(doc) = s.tabs.get(tab_id).and_then(|t| t.doc.clone()) else { return };
    let abs = s.home.record(&doc.path, doc.page_count(), doc.pdf.file_size as u64);
    if !matches!(s.home.covers.get(&path_key(&abs)), Some(CoverSlot::Ready(_))) {
        s.home.covers.remove(&path_key(&abs));
    }
    if tab_id == s.tab().id {
        s.home.recorded = doc.generation;
        let mut resumed = None;
        if let Some(op) = s.home.opening.take() {
            if path_key(&resolve_stored_path(&op.path)) == path_key(&abs) {
                if let Some(page) = op.resume.filter(|p| *p < doc.page_count()) {
                    let pane = s.pane();
                    s.tabs.active_mut().goto_page(&pane, page);
                    resumed = Some(page);
                }
            }
        }
        s.home.tracked_page = resumed.unwrap_or(s.tab().current);
    }
}

fn open_listed(s: &mut Viewer, path: &str, window: &mut Window, cx: &mut Context<Viewer>) {
    let key = path_key(path);
    if matches!(s.home.covers.get(&key), Some(CoverSlot::Missing(_))) {
        s.home.notice = Some(Notice {
            path: path.to_string(),
            kind: NoticeKind::Missing,
        });
        cx.notify();
        return;
    }
    s.home.notice = None;
    if let Some((idx, doc)) = s.tabs.iter().enumerate().find_map(|(i, t)| {
        t.loading
            .is_none()
            .then(|| t.doc.as_ref().filter(|d| path_key(&d.path) == key).cloned())
            .flatten()
            .map(|d| (i, d))
    }) {
        s.switch_tab(idx, window, cx);
        s.home.record(&doc.path, doc.page_count(), doc.pdf.file_size as u64);
        show_document(s);
        cx.notify();
        return;
    }
    let resume = s.home.store.state().find(path).map(|r| r.last_page).filter(|p| *p > 0);
    s.home.opening = Some(Opening {
        path: path.to_string(),
        generation: 0,
        resume,
    });
    s.open_path(path, window, cx);
    let gen = s.tab().generation;
    if let Some(op) = s.home.opening.as_mut() {
        op.generation = gen;
    }
}

fn remove_listed(s: &mut Viewer, path: &str) {
    let saved = s.home.store.state().find(path).cloned();
    let h = &mut s.home;
    h.store.remove_recent(path);
    h.covers.remove(&path_key(path));
    if let Some(loader) = &h.loader {
        loader.forget(path);
    }
    if h.notice.as_ref().is_some_and(|n| path_key(&n.path) == path_key(path)) {
        h.notice = None;
    }
    if let Some(doc) = saved {
        let name = doc.name.clone();
        s.overlays.notify_toast(
            format!("\u{201C}{name}\u{201D} rimosso dai recenti"),
            ToastTone::Info,
            Some(ToastAction::UndoRemoveRecent(doc)),
            None,
        );
    }
}

fn clear_listed(s: &mut Viewer) {
    let h = &mut s.home;
    h.store.clear_recent();
    h.confirm_clear = false;
    h.notice = None;
    h.covers.clear();
    if let Some(loader) = &h.loader {
        loader.prune(Vec::new());
    }
}

pub fn poll(s: &mut Viewer) -> bool {
    let mut changed = false;

    if !s.home.started {
        s.home.started = true;
        if let (Some(loader), Some(waker)) = (&s.home.loader, &s.waker) {
            loader.set_waker(waker.clone());
            let keep = s.home.store.state().recent.iter().map(|r| r.path.clone()).collect();
            loader.prune(keep);
        }
    }

    let active_gen = s.tab().generation;
    if active_gen != s.home.seen_generation {
        s.home.seen_generation = active_gen;
        if s.home.screen != Screen::Document {
            show_document(s);
            changed = true;
        }
    }

    if let Some(op) = &s.home.opening {
        if op.generation != active_gen {
            s.home.opening = None;
        } else if s.tab().loading.is_none() && s.tab().error.is_some() && !s.pw.is_open() {
            let err = s.tabs.active_mut().error.take().unwrap_or_default();
            let path = op.path.clone();
            s.home.opening = None;
            s.home.covers.remove(&path_key(&path));
            s.home.notice = Some(Notice {
                path,
                kind: NoticeKind::Unreadable(err),
            });
            show(s);
            s.tabs.active_mut().dirty = true;
            changed = true;
        }
    }

    if let Some(doc) = s.tab().doc.clone() {
        if s.home.recorded != doc.generation {
            s.home.recorded = doc.generation;
            s.home.tracked_page = s.tab().current;
            let abs = s.home.record(&doc.path, doc.page_count(), doc.pdf.file_size as u64);
            if !matches!(s.home.covers.get(&path_key(&abs)), Some(CoverSlot::Ready(_))) {
                s.home.covers.remove(&path_key(&abs));
            }
            if let Some(op) = s.home.opening.take() {
                if path_key(&resolve_stored_path(&op.path)) == path_key(&abs) {
                    if let Some(page) = op.resume.filter(|p| *p < doc.page_count()) {
                        let pane = s.pane();
                        s.tabs.active_mut().goto_page(&pane, page);
                        changed = true;
                    }
                }
            }
        } else if s.home.screen == Screen::Document && s.tab().loading.is_none() && s.tab().current != s.home.tracked_page {
            let cur = s.tab().current;
            s.home.tracked_page = cur;
            let abs = resolve_stored_path(&doc.path);
            s.home.store.update_last_page(&abs, cur);
        }
    }

    let done = s.home.loader.as_ref().map(|l| l.drain()).unwrap_or_default();
    for msg in done {
        s.home.apply_cover(&msg.path, msg.result);
        changed |= s.home.screen == Screen::Home;
    }

    if s.home.screen == Screen::Home {
        changed |= s.home.refresh_clock();
    }
    changed
}

pub fn on_key(s: &mut Viewer, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Viewer>) -> Option<bool> {
    let ks = &event.keystroke;
    let ctrl = ks.modifiers.control || ks.modifiers.platform;
    match s.home.screen {
        Screen::Document => {
            if ks.key == "home" && ks.modifiers.alt {
                show(s);
                cx.notify();
                return Some(true);
            }
            None
        }
        Screen::Home => {
            let search_focused = s.home.search_input.read(cx).is_focused(window);
            match ks.key.as_str() {
                "o" if ctrl => {
                    s.open_dialog(cx);
                    Some(true)
                }
                "f" if ctrl && !s.home.store.state().recent.is_empty() => {
                    s.home.search_input.update(cx, |inp, cx| inp.select_all_and_focus(window, cx));
                    Some(true)
                }
                "/" if !search_focused && !ctrl && !ks.modifiers.alt && !s.home.store.state().recent.is_empty() => {
                    s.home.search_input.update(cx, |inp, cx| inp.select_all_and_focus(window, cx));
                    Some(true)
                }
                "escape" => {
                    let has_q = !s.home.search_input.read(cx).is_empty();
                    if has_q {
                        s.home.search_input.update(cx, |inp, cx| inp.clear(cx));
                    } else if search_focused {
                        s.focus_root(window);
                    } else if s.home.notice.is_some() || s.home.confirm_clear {
                        s.home.notice = None;
                        s.home.confirm_clear = false;
                    } else if let Some(idx) = s.tabs.iter().position(|t| t.doc.is_some()) {
                        if s.tab().doc.is_none() {
                            s.switch_tab(idx, window, cx);
                        }
                        show_document(s);
                    }
                    cx.notify();
                    Some(true)
                }
                // Let global tab shortcuts (Ctrl+Tab, Ctrl+1..9, Ctrl+W, F1) work seamlessly from Home!
                _ => None,
            }
        }
        Screen::Tour(step) => Some(match ks.key.as_str() {
            "right" | "pagedown" | "enter" if step + 1 < TOUR_STEPS => {
                tour_step(s, 1);
                cx.notify();
                true
            }
            "enter" => {
                finish_tour(s, true, cx);
                cx.notify();
                true
            }
            "left" | "pageup" => {
                tour_step(s, -1);
                cx.notify();
                true
            }
            "escape" => {
                finish_tour(s, false, cx);
                cx.notify();
                true
            }
            "o" if ctrl => {
                finish_tour(s, true, cx);
                cx.notify();
                true
            }
            _ => false,
        }),
    }
}

fn matches_query(r: &RecentDoc, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let (name, path) = (r.name.to_lowercase(), r.path.to_lowercase());
    query.split_whitespace().all(|word| name.contains(word) || path.contains(word))
}

fn fit(w: f32, h: f32, max_w: f32, max_h: f32) -> (f32, f32) {
    let aspect = (w / h.max(1.0)).max(0.05);
    if max_w / max_h > aspect {
        ((max_h * aspect).round().max(1.0), max_h.round())
    } else {
        (max_w.round(), (max_w / aspect).round().max(1.0))
    }
}

/// Renders the Home screen or the Onboarding tour when active.
pub fn render(viewer: &Viewer, theme: &Theme, window: &mut Window, cx: &mut Context<Viewer>) -> Option<gpui::AnyElement> {
    match viewer.home.screen {
        Screen::Document => None,
        Screen::Home => Some(render_home(viewer, theme, window, cx).into_any_element()),
        Screen::Tour(step) => Some(render_tour(viewer, theme, step, window, cx).into_any_element()),
    }
}

fn render_home(viewer: &Viewer, theme: &Theme, window: &mut Window, cx: &mut Context<Viewer>) -> impl IntoElement {
    let h = &viewer.home;
    let query_raw = h.search_input.read(cx).text().to_string();
    let query = query_raw.trim().to_lowercase();
    let recent = &h.store.state().recent;
    let shown: Vec<&RecentDoc> = recent.iter().filter(|r| matches_query(r, &query)).collect();

    let has_recent = !recent.is_empty();
    let mut top_actions = div().flex().flex_row().items_center().gap(px(10.0));

    // Only show Search and top-bar "Apri PDF" when there are recent documents (avoid duplicate CTAs on empty Home)
    if has_recent {
        let mut search_box = div()
            .id("home-search-box")
            .h(px(34.0))
            .w(px(260.0))
            .px(px(10.0))
            .rounded(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .bg(theme.well)
            .border_1()
            .border_color(if h.search_input.read(cx).is_focused(window) { theme.accent } else { theme.hairline })
            .child(icon(icons::SEARCH, px(14.0), theme.ink_subtle))
            .child(div().flex_1().h_full().min_w_0().child(h.search_input.clone()));

        if !query_raw.is_empty() {
            search_box = search_box.child(
                div()
                    .id("home-search-clear")
                    .size(px(20.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .hover(|s| s.bg(theme.surface_hover))
                    .tooltip(tooltip("Cancella ricerca", Some("Esc")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.home.search_input.update(cx, |inp, cx| inp.clear(cx));
                        cx.notify();
                    }))
                    .child(icon(icons::X, px(12.0), theme.ink_muted)),
            );
        }
        top_actions = top_actions.child(search_box);
    }

    top_actions = top_actions
        .child(
            div()
                .id("home-guide")
                .h(px(34.0))
                .px(px(11.0))
                .rounded(px(8.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .cursor(CursorStyle::PointingHand)
                .hover(|s| s.bg(theme.surface_hover))
                .tooltip(tooltip("Rivedi la guida rapida", None))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    start_tour(this);
                    cx.notify();
                }))
                .child(icon(icons::HELP, px(15.0), theme.ink_muted))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.ink_muted)
                        .child("Guida"),
                ),
        )
        .child(
            div()
                .id("home-theme")
                .size(px(34.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor(CursorStyle::PointingHand)
                .hover(|s| s.bg(theme.surface_hover))
                .tooltip(tooltip(
                    match theme.mode {
                        super::theme::ThemeMode::Light => "Passa al tema scuro",
                        super::theme::ThemeMode::Dark => "Passa al tema chiaro",
                    },
                    None,
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_theme(cx);
                }))
                .child(icon(
                    match theme.mode {
                        super::theme::ThemeMode::Light => icons::MOON,
                        super::theme::ThemeMode::Dark => icons::SUN,
                    },
                    px(15.0),
                    theme.ink_muted,
                )),
        );

    if has_recent {
        top_actions = top_actions.child(
            div()
                .id("home-open-btn")
                .h(px(34.0))
                .px(px(15.0))
                .rounded(px(8.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .cursor(CursorStyle::PointingHand)
                .bg(theme.accent)
                .hover(|s| s.bg(theme.accent_hover))
                .tooltip(tooltip("Apri un file PDF dal computer", Some("Ctrl+O")))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_dialog(cx);
                }))
                .child(icon(icons::FOLDER_OPEN, px(15.0), rgb(0xFFFFFF)))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xFFFFFF))
                        .child("Apri PDF"),
                ),
        );
    }

    let header = div()
        .w_full()
        .h(px(68.0))
        .bg(theme.toolbar)
        .border_b_1()
        .border_color(theme.hairline)
        .flex()
        .items_center()
        .justify_center()
        .px(px(32.0))
        .child(
            div()
                .w_full()
                .max_w(px(1140.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(16.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child({
                            let brand = div()
                                .size(px(38.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0();
                            if let Some(app_icon) = icons::app_icon_render_image(cx) {
                                brand.child(img(app_icon).size(px(38.0)).object_fit(ObjectFit::Contain))
                            } else {
                                brand
                                    .rounded(px(10.0))
                                    .bg(theme.accent)
                                    .child(icon(icons::BOOK_OPEN, px(18.0), rgb(0xFFFFFF)))
                            }
                        })
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .font_family(FONT_SERIF)
                                        .text_size(px(19.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(theme.ink)
                                        .child("fpdf"),
                                )
                                .child(
                                    div()
                                        .font_family(FONT_UI)
                                        .text_size(px(11.5))
                                        .text_color(theme.ink_muted)
                                        .child("Leggi, affianca e firma i tuoi documenti"),
                                ),
                        ),
                )
                .child(top_actions),
        );

    // Main editorial content
    let mut main_col = div()
        .w_full()
        .max_w(px(1140.0))
        .flex()
        .flex_col()
        .gap(px(24.0))
        .py(px(32.0));

    if let Some(notice) = &h.notice {
        main_col = main_col.child(render_notice(theme, notice, cx));
    }

    if recent.is_empty() {
        main_col = main_col.child(render_empty_drop_zone(theme, cx));
    } else {
        // Section header
        let count_text = if query.is_empty() {
            if recent.len() == 1 {
                "1 documento".to_string()
            } else {
                format!("{} documenti", recent.len())
            }
        } else if shown.len() == 1 {
            "1 risultato".to_string()
        } else {
            format!("{} risultati", shown.len())
        };

        let mut sec_head = div()
            .w_full()
            .flex()
            .flex_row()
            .items_end()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .gap(px(12.0))
                    .child(
                        div()
                            .font_family(FONT_SERIF)
                            .text_size(px(24.0))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(theme.ink)
                            .child("Documenti recenti"),
                    )
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(12.5))
                            .text_color(theme.ink_muted)
                            .child(count_text),
                    ),
            );

        if h.confirm_clear {
            sec_head = sec_head.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(12.0))
                            .text_color(theme.ink_muted)
                            .child("Svuotare l\u{2019}elenco?"),
                    )
                    .child(
                        div()
                            .id("clear-cancel")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .cursor(CursorStyle::PointingHand)
                            .hover(|s| s.bg(theme.surface_hover))
                            .font_family(FONT_UI)
                            .text_size(px(12.0))
                            .text_color(theme.ink_muted)
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.home.confirm_clear = false;
                                cx.notify();
                            }))
                            .child("Annulla"),
                    )
                    .child(
                        div()
                            .id("clear-confirm")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .cursor(CursorStyle::PointingHand)
                            .bg(theme.danger_soft)
                            .hover(|s| s.bg(theme.danger))
                            .font_family(FONT_UI)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.danger)
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                clear_listed(this);
                                cx.notify();
                            }))
                            .child("Svuota"),
                    ),
            );
        } else if query.is_empty() {
            sec_head = sec_head.child(
                div()
                    .id("clear-recent")
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .cursor(CursorStyle::PointingHand)
                    .hover(|s| s.bg(theme.surface_hover))
                    .font_family(FONT_UI)
                    .text_size(px(12.0))
                    .text_color(theme.ink_subtle)
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.home.confirm_clear = true;
                        cx.notify();
                    }))
                    .child("Svuota elenco"),
            );
        }

        main_col = main_col.child(sec_head);

        if shown.is_empty() {
            main_col = main_col.child(
                div()
                    .w_full()
                    .py(px(52.0))
                    .rounded(px(14.0))
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.hairline)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.0))
                    .child(icon(icons::SEARCH, px(24.0), theme.ink_subtle))
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(14.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.ink)
                            .child(format!("Nessun documento per \u{201C}{}\u{201D}", query_raw.trim())),
                    )
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(12.5))
                            .text_color(theme.ink_muted)
                            .child("Prova a cercare un\u{2019}altra parte del nome o della cartella."),
                    )
                    .child(
                        div()
                            .id("clear-search-empty")
                            .mt(px(4.0))
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded(px(7.0))
                            .cursor(CursorStyle::PointingHand)
                            .bg(theme.accent_soft)
                            .font_family(FONT_UI)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.accent)
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.home.search_input.update(cx, |inp, cx| inp.clear(cx));
                                cx.notify();
                            }))
                            .child("Cancella ricerca"),
                    ),
            );
        } else {
            let mut grid = div()
                .w_full()
                .grid()
                .grid_cols(4)
                .gap(px(20.0));
            for doc in &shown {
                grid = grid.child(render_recent_card(viewer, theme, doc, cx));
            }
            main_col = main_col.child(grid);
        }

        // Discreet drag-and-drop invitation below the shelf
        main_col = main_col.child(
            div()
                .id("home-drop-strip")
                .w_full()
                .h(px(48.0))
                .px(px(16.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border)
                .bg(theme.toolbar)
                .hover(|s| s.border_color(theme.accent).bg(theme.surface))
                .cursor(CursorStyle::PointingHand)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_dialog(cx);
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(icon(icons::UPLOAD, px(15.0), theme.accent))
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(13.0))
                                .text_color(theme.ink_muted)
                                .child("Trascina un PDF qui per aprirlo subito, oppure clicca per scegliere un file"),
                        ),
                )
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .bg(theme.well)
                        .border_1()
                        .border_color(theme.hairline)
                        .font_family(FONT_UI)
                        .text_size(px(11.0))
                        .text_color(theme.ink_muted)
                        .child("Ctrl+O"),
                ),
        );
    }

    div()
        .id("home-screen")
        .size_full()
        .flex()
        .flex_col()
        .bg(theme.canvas)
        .child(header)
        .child(
            div()
                .id("home-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .items_center()
                .px(px(32.0))
                .child(main_col),
        )
}

fn render_empty_drop_zone(theme: &Theme, cx: &mut Context<Viewer>) -> impl IntoElement {
    div()
        .id("home-empty-drop")
        .w_full()
        .py(px(72.0))
        .px(px(32.0))
        .rounded(px(18.0))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(theme.card_shadow())
        .hover(|s| s.border_color(theme.accent))
        .cursor(CursorStyle::PointingHand)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(14.0))
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.open_dialog(cx);
        }))
        .child(
            div()
                .size(px(64.0))
                .rounded(px(18.0))
                .bg(theme.accent_soft)
                .flex()
                .items_center()
                .justify_center()
                .child(icon(icons::UPLOAD, px(28.0), theme.accent)),
        )
        .child(
            div()
                .font_family(FONT_SERIF)
                .text_size(px(26.0))
                .text_color(theme.ink)
                .child("Apri il tuo primo documento"),
        )
        .child(
            div()
                .max_w(px(440.0))
                .text_center()
                .font_family(FONT_UI)
                .text_size(px(14.0))
                .text_color(theme.ink_muted)
                .child("Trascina qui uno o pi\u{00F9} file PDF dal computer. I documenti che leggi compariranno in questa libreria pronti da riprendere."),
        )
        .child(
            div()
                .mt(px(8.0))
                .h(px(38.0))
                .px(px(20.0))
                .rounded(px(9.0))
                .bg(theme.accent)
                .hover(|s| s.bg(theme.accent_hover))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon(icons::FOLDER_OPEN, px(16.0), rgb(0xFFFFFF)))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xFFFFFF))
                        .child("Scegli un PDF"),
                ),
        )
}

fn render_notice(theme: &Theme, notice: &Notice, cx: &mut Context<Viewer>) -> impl IntoElement {
    let name = file_name(&notice.path);
    let (title, detail) = match &notice.kind {
        NoticeKind::Missing => (
            format!("\u{201C}{name}\u{201D} non \u{00E8} pi\u{00F9} presente nella posizione originale"),
            notice.path.clone(),
        ),
        NoticeKind::Unreadable(e) if is_protected_error(e) => (
            format!("\u{201C}{name}\u{201D} richiede una password"),
            "Il documento \u{00E8} protetto e non pu\u{00F2} essere aperto senza la password corretta.".to_string(),
        ),
        NoticeKind::Unreadable(e) => (format!("Impossibile aprire \u{201C}{name}\u{201D}"), e.clone()),
    };
    let path_rm = notice.path.clone();

    div()
        .w_full()
        .px(px(16.0))
        .py(px(12.0))
        .rounded(px(12.0))
        .bg(theme.danger_soft)
        .border_1()
        .border_color(theme.danger)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .child(div().size(px(8.0)).rounded_full().bg(theme.danger).flex_shrink_0())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.ink)
                        .child(title),
                )
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(12.0))
                        .text_color(theme.ink_muted)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(detail),
                ),
        )
        .child(
            div()
                .id("notice-remove")
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(theme.surface)
                .border_1()
                .border_color(theme.border)
                .cursor(CursorStyle::PointingHand)
                .font_family(FONT_UI)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.ink)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    remove_listed(this, &path_rm);
                    cx.notify();
                }))
                .child("Rimuovi dai recenti"),
        )
        .child(
            div()
                .id("notice-close")
                .size(px(26.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor(CursorStyle::PointingHand)
                .hover(|s| s.bg(theme.surface_hover))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.home.notice = None;
                    cx.notify();
                }))
                .child(icon(icons::X, px(14.0), theme.ink_muted)),
        )
}

fn render_recent_card(viewer: &Viewer, theme: &Theme, r: &RecentDoc, cx: &mut Context<Viewer>) -> impl IntoElement {
    let h = &viewer.home;
    let id = format!("{:016x}", path_hash(&r.path));
    let slot = h.covers.get(&path_key(&r.path));
    let unavailable = matches!(slot, Some(CoverSlot::Missing(_)));
    let progress = (r.last_page > 0 && r.pages > 1).then(|| (r.last_page + 1) as f32 / r.pages as f32);

    let cover_h = 224.0;
    let max_w = 196.0;
    let max_h = 192.0;

    // Tactile paper mat with elevated page-1 cover
    let mut cover_well = div()
        .relative()
        .w_full()
        .h(px(cover_h))
        .rounded_t(px(12.0))
        .bg(theme.well)
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden();

    match slot {
        Some(CoverSlot::Ready(art)) => {
            let (w, ch) = fit(art.w as f32, art.h as f32, max_w, max_h);
            cover_well = cover_well.child(
                div()
                    .w(px(w))
                    .h(px(ch))
                    .rounded(px(3.0))
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .shadow(theme.page_shadow())
                    .child(img(art.image.render_image()).size_full().object_fit(ObjectFit::Contain)),
            );
        }
        Some(CoverSlot::Missing(opt_art)) => {
            if let Some(art) = opt_art {
                let (w, ch) = fit(art.w as f32, art.h as f32, max_w, max_h);
                cover_well = cover_well.child(
                    div()
                        .w(px(w))
                        .h(px(ch))
                        .opacity(0.32)
                        .rounded(px(3.0))
                        .overflow_hidden()
                        .child(img(art.image.render_image()).size_full().object_fit(ObjectFit::Contain)),
                );
            } else {
                cover_well = cover_well.child(icon(icons::FILE_TEXT, px(32.0), theme.ink_subtle));
            }
            cover_well = cover_well.child(
                div()
                    .absolute()
                    .bottom(px(12.0))
                    .px(px(10.0))
                    .py(px(3.0))
                    .rounded_full()
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.danger)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .child(div().size(px(6.0)).rounded_full().bg(theme.danger))
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.danger)
                            .child("File non trovato"),
                    ),
            );
        }
        Some(CoverSlot::Protected) => {
            cover_well = cover_well
                .child(
                    div()
                        .w(px(130.0))
                        .h(px(176.0))
                        .rounded(px(4.0))
                        .bg(theme.surface)
                        .border_1()
                        .border_color(theme.border)
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .child(icon(icons::LOCK, px(24.0), theme.accent))
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.ink_muted)
                                .child("Protetto"),
                        ),
                );
        }
        Some(CoverSlot::Unreadable) => {
            cover_well = cover_well.child(icon(icons::FILE_TEXT, px(30.0), theme.ink_subtle));
        }
        Some(CoverSlot::Loading) | None => {
            cover_well = cover_well.child(
                div()
                    .w(px(130.0))
                    .h(px(176.0))
                    .rounded(px(4.0))
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.hairline)
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(div().w(px(64.0)).h(px(8.0)).rounded(px(3.0)).bg(theme.well))
                    .child(div().w(px(42.0)).h(px(5.0)).rounded(px(2.0)).bg(theme.well))
                    .child(div().mt(px(8.0)).w_full().h(px(52.0)).rounded(px(3.0)).bg(theme.well))
                    .child(div().w_full().h(px(5.0)).rounded(px(2.0)).bg(theme.well))
                    .child(div().w(px(74.0)).h(px(5.0)).rounded(px(2.0)).bg(theme.well)),
            );
        }
    }

    if let Some(t) = progress {
        let pct = (t * 100.0).round().clamp(1.0, 100.0) as u32;
        cover_well = cover_well
            .child(
                div()
                    .absolute()
                    .left(px(8.0))
                    .bottom(px(8.0))
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(5.0))
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.hairline)
                    .font_family(FONT_UI)
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.ink_muted)
                    .child(format!("Letto {pct}% \u{00B7} pag. {}", r.last_page + 1)),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(3.0))
                    .bg(theme.hairline)
                    .child(div().h_full().w(gpui::relative(t.clamp(0.03, 1.0))).bg(theme.accent)),
            );
    }

    // Floating pin & remove buttons in top-right of cover
    let path_pin = r.path.clone();
    let path_rm = r.path.clone();
    let pinned = r.pinned;
    cover_well = cover_well.child(
        div()
            .absolute()
            .top(px(8.0))
            .right(px(8.0))
            .flex()
            .flex_row()
            .gap(px(4.0))
            .child(
                div()
                    .id(SharedString::from(format!("pin-{id}")))
                    .size(px(26.0))
                    .rounded(px(7.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .bg(if pinned { theme.accent } else { theme.surface })
                    .border_1()
                    .border_color(if pinned { theme.accent } else { theme.border })
                    .hover(|s| s.bg(if pinned { theme.accent_hover } else { theme.surface_hover }))
                    .tooltip(tooltip(if pinned { "Rimuovi dai fissati" } else { "Fissa in alto" }, None))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.home.store.toggle_pin(&path_pin);
                        cx.notify();
                    }))
                    .child(icon(icons::PIN, px(13.0), if pinned { rgb(0xFFFFFF) } else { theme.ink_muted })),
            )
            .child(
                div()
                    .id(SharedString::from(format!("rm-{id}")))
                    .size(px(26.0))
                    .rounded(px(7.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .hover(|s| s.bg(theme.danger_soft).border_color(theme.danger))
                    .tooltip(tooltip("Rimuovi dall\u{2019}elenco recenti (non elimina il file)", None))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        remove_listed(this, &path_rm);
                        cx.notify();
                    }))
                    .child(icon(icons::X, px(13.0), theme.ink_muted)),
            ),
    );

    let folder = parent_folder(&r.path);
    let pages_txt = if r.pages > 0 { pages_label(r.pages) } else { String::new() };
    let size_txt = if r.file_size > 0 { format_size(r.file_size) } else { String::new() };
    let time_txt = relative_time(r.last_opened, h.now, h.utc_offset);
    let path_open = r.path.clone();

    div()
        .id(SharedString::from(format!("recent-{id}")))
        .flex()
        .flex_col()
        .rounded(px(12.0))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.hairline)
        .hover(|s| s.border_color(theme.accent_border))
        .shadow(theme.card_shadow())
        .cursor(CursorStyle::PointingHand)
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            open_listed(this, &path_open, window, cx);
        }))
        .child(cover_well)
        .child(
            div()
                .px(px(14.0))
                .py(px(12.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if unavailable { theme.ink_muted } else { theme.ink })
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(r.name.clone()),
                )
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(11.5))
                        .text_color(theme.ink_subtle)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(if folder.is_empty() { "\u{2014}".to_string() } else { folder }),
                )
                .child(
                    div()
                        .pt(px(6.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .font_family(FONT_UI)
                                .text_size(px(11.5))
                                .text_color(theme.ink_muted)
                                .child(pages_txt)
                                .child(div().text_color(theme.ink_subtle).child(size_txt)),
                        )
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(11.0))
                                .text_color(theme.ink_subtle)
                                .whitespace_nowrap()
                                .child(time_txt),
                        ),
                ),
        )
}

// ============================================================================
// First-run Editorial Welcome Tour (plain user language, zero dev jargon)
// ============================================================================

struct TourStep {
    title: &'static str,
    lead: &'static str,
    points: &'static [(&'static str, &'static str, &'static str)],
}

const TOUR: [TourStep; TOUR_STEPS] = [
    TourStep {
        title: "Leggere e cercare, senza attese",
        lead: "Ogni PDF si apre all\u{2019}istante e scorre fluido. Usa le scorciatoie rapide o premi F1 in qualsiasi momento per scoprirle tutte.",
        points: &[
            (icons::SEARCH, "Cerca nel testo con Ctrl+F", "Trova parole dentro documenti lunghi e salta direttamente alla pagina corrispondente."),
            (icons::FIT_WIDTH, "Zoom preciso e immediato", "Ctrl+Rotella ingrandisce sul cursore; doppio clic o i tasti W e P adattano subito la pagina."),
            (icons::HOME, "Schede sempre visibili", "Torna alla Home dall\u{2019}icona in alto a sinistra senza mai perdere i PDF aperti."),
        ],
    },
    TourStep {
        title: "Affianca due PDF o due pagine insieme",
        lead: "Confronta un contratto con un allegato oppure due pagine diverse dello stesso documento in un clic.",
        points: &[
            (icons::SPLIT_VERTICAL, "Un clic o trascina una scheda", "Premi Affianca nella barra oppure trascina una scheda verso il basso per agganciarla a sinistra o destra."),
            (icons::LINK, "Scorrimento sincronizzato", "Cambia il PDF dal menu in cima a ogni pannello e attiva Sincronizza per scorrere insieme."),
        ],
    },
    TourStep {
        title: "Firma e proteggi in tre passaggi",
        lead: "Completa documenti importanti senza uscire dall\u{2019}app, sempre salvando una nuova copia sicura.",
        points: &[
            (icons::PEN, "\u{2460} Scegli firma  \u{2461} Clicca sulla pagina  \u{2462} Salva", "Crea la tua firma a mano o digitata, apponila su una o pi\u{00F9} pagine e salva la copia firmata."),
            (icons::LOCK, "Protezione con password", "Apri PDF cifrati ed esporta copie protette scegliendo password e permessi."),
        ],
    },
];

fn render_tour(viewer: &Viewer, theme: &Theme, step: usize, window: &mut Window, cx: &mut Context<Viewer>) -> impl IntoElement {
    let step = step.min(TOUR_STEPS - 1);
    let data = &TOUR[step];
    let last = step + 1 == TOUR_STEPS;
    let returning = !viewer.home.store.state().needs_onboarding();

    let mut dots = div().flex().flex_row().items_center().gap(px(6.0));
    for i in 0..TOUR_STEPS {
        dots = dots.child(
            div()
                .id(SharedString::from(format!("tour-dot-{i}")))
                .h(px(6.0))
                .w(px(if i == step { 24.0 } else { 6.0 }))
                .rounded_full()
                .cursor(CursorStyle::PointingHand)
                .bg(if i == step { theme.accent } else { theme.border })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.home.screen = Screen::Tour(i);
                        cx.notify();
                    }),
                ),
        );
    }

    let mut points = div().flex().flex_col().gap(px(16.0));
    for (ic, heading, body) in data.points {
        points = points.child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(14.0))
                .child(
                    div()
                        .size(px(36.0))
                        .rounded(px(9.0))
                        .bg(theme.accent_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(icon(ic, px(17.0), theme.accent)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.ink)
                                .child(*heading),
                        )
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(13.0))
                                .text_color(theme.ink_muted)
                                .child(*body),
                        ),
                ),
        );
    }

    // Visual preview illustration panel on the right
    let art_panel = div()
        .w(px(320.0))
        .h_full()
        .flex_shrink_0()
        .bg(theme.well)
        .border_l_1()
        .border_color(theme.hairline)
        .p(px(28.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(16.0))
        .child(render_tour_visual(theme, step));

    let card = div()
        .w(px(920.0))
        .h(px(520.0))
        .rounded(px(18.0))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(theme.modal_shadow())
        .overflow_hidden()
        .flex()
        .flex_row()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .p(px(36.0))
                .flex()
                .flex_col()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(14.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .font_family(FONT_UI)
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.accent)
                                        .child(format!("Passo {} di {TOUR_STEPS}", step + 1)),
                                )
                                .when(!last, |el| {
                                    el.child(
                                        div()
                                            .id("tour-skip")
                                            .px(px(8.0))
                                            .py(px(4.0))
                                            .rounded(px(6.0))
                                            .cursor(CursorStyle::PointingHand)
                                            .hover(|s| s.bg(theme.surface_hover))
                                            .font_family(FONT_UI)
                                            .text_size(px(12.5))
                                            .text_color(theme.ink_muted)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                finish_tour(this, false, cx);
                                                cx.notify();
                                            }))
                                            .child(if returning { "Chiudi" } else { "Salta" }),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .font_family(FONT_SERIF)
                                .text_size(px(28.0))
                                .text_color(theme.ink)
                                .child(data.title),
                        )
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(14.0))
                                .text_color(theme.ink_muted)
                                .child(data.lead),
                        )
                        .child(div().pt(px(8.0)).child(points)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .pt(px(16.0))
                        .border_t_1()
                        .border_color(theme.hairline)
                        .child(dots)
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .when(step > 0, |el| {
                                    el.child(
                                        div()
                                            .id("tour-prev")
                                            .h(px(36.0))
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
                                                tour_step(this, -1);
                                                cx.notify();
                                            }))
                                            .child("Indietro"),
                                    )
                                })
                                .child(
                                    div()
                                        .id("tour-next")
                                        .h(px(36.0))
                                        .px(px(18.0))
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
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if last {
                                                finish_tour(this, false, cx);
                                            } else {
                                                tour_step(this, 1);
                                            }
                                            cx.notify();
                                        }))
                                        .child(if last { "Inizia" } else { "Avanti" }),
                                ),
                        ),
                ),
        )
        .child(art_panel);

    let _ = window;
    div()
        .id("onboarding-screen")
        .size_full()
        .flex()
        .flex_col()
        .bg(theme.canvas)
        .child(
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .p(px(28.0))
                .child(card),
        )
}

fn render_tour_visual(theme: &Theme, step: usize) -> impl IntoElement {
    match step {
        0 => {
            // Crisp document page miniature floating above subtle desk
            div()
                .w(px(220.0))
                .h(px(290.0))
                .rounded(px(8.0))
                .bg(theme.surface)
                .border_1()
                .border_color(theme.border)
                .shadow(theme.page_shadow())
                .p(px(22.0))
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(div().w(px(110.0)).h(px(12.0)).rounded(px(3.0)).bg(theme.accent))
                .child(div().w(px(160.0)).h(px(6.0)).rounded(px(3.0)).bg(theme.border))
                .child(div().w_full().h(px(96.0)).rounded(px(6.0)).bg(theme.accent_soft))
                .child(div().w_full().h(px(6.0)).rounded(px(3.0)).bg(theme.hairline))
                .child(div().w(px(155.0)).h(px(6.0)).rounded(px(3.0)).bg(theme.hairline))
                .child(div().w(px(130.0)).h(px(6.0)).rounded(px(3.0)).bg(theme.hairline))
        }
        1 => {
            // Side-by-side split pages illustration
            div()
                .w(px(250.0))
                .h(px(210.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .rounded(px(8.0))
                        .bg(theme.surface)
                        .border_2()
                        .border_color(theme.accent)
                        .shadow(theme.page_shadow())
                        .p(px(14.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(div().w(px(60.0)).h(px(8.0)).rounded(px(2.0)).bg(theme.accent))
                        .child(div().w_full().h(px(64.0)).rounded(px(4.0)).bg(theme.accent_soft))
                        .child(div().w_full().h(px(5.0)).rounded(px(2.0)).bg(theme.hairline))
                        .child(div().w(px(70.0)).h(px(5.0)).rounded(px(2.0)).bg(theme.hairline)),
                )
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .rounded(px(8.0))
                        .bg(theme.surface)
                        .border_1()
                        .border_color(theme.border)
                        .shadow(theme.page_shadow())
                        .p(px(14.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(div().w(px(54.0)).h(px(8.0)).rounded(px(2.0)).bg(theme.border))
                        .child(div().w_full().h(px(6.0)).rounded(px(2.0)).bg(theme.hairline))
                        .child(div().w_full().h(px(6.0)).rounded(px(2.0)).bg(theme.hairline))
                        .child(div().w_full().h(px(64.0)).rounded(px(4.0)).bg(theme.well)),
                )
        }
        _ => {
            // Signature & lock card illustration
            div()
                .w(px(230.0))
                .rounded(px(12.0))
                .bg(theme.surface)
                .border_1()
                .border_color(theme.border)
                .shadow(theme.page_shadow())
                .p(px(20.0))
                .flex()
                .flex_col()
                .gap(px(16.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().w(px(90.0)).h(px(8.0)).rounded(px(3.0)).bg(theme.border))
                        .child(
                            div()
                                .size(px(28.0))
                                .rounded(px(7.0))
                                .bg(theme.accent_soft)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon(icons::LOCK, px(14.0), theme.accent)),
                        ),
                )
                .child(div().w_full().h(px(6.0)).rounded(px(2.0)).bg(theme.hairline))
                .child(div().w(px(150.0)).h(px(6.0)).rounded(px(2.0)).bg(theme.hairline))
                .child(
                    div()
                        .mt(px(10.0))
                        .w_full()
                        .h(px(58.0))
                        .rounded(px(8.0))
                        .bg(theme.well)
                        .border_1()
                        .border_color(theme.accent_border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .font_family(FONT_SERIF)
                                .italic()
                                .text_size(px(22.0))
                                .text_color(theme.accent)
                                .child("L. Lucidera"),
                        ),
                )
        }
    }
}

pub fn pdf_paths(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")))
        .filter_map(|p| p.to_str().map(str::to_string))
        .collect()
}

// ============================================================================
// Snapshot Scenes
// ============================================================================

pub fn scene_home(s: &mut Viewer) {
    let bench = s.bench.clone();
    s.home.frozen_clock = true;
    s.home.now = SCENE_NOW;
    s.home.utc_offset = 0;
    s.home.store.update(|st| {
        st.complete_onboarding();
        st.clear_recent();
        let samples: &[(&str, usize, u64, u64, usize, bool)] = &[
            (bench.get(1).map(|s| s.as_str()).unwrap_or("Catalogo-Domino-2026-light.pdf"), 65, 7_760_000, SCENE_NOW - 720, 4, true),
            (bench.first().map(|s| s.as_str()).unwrap_or("IT-Iron-Planter-WEB.pdf"), 5, 9_440_000, SCENE_NOW - 45, 2, false),
            (bench.get(2).map(|s| s.as_str()).unwrap_or("IT-Informazioni-Tecniche-Complementi-dArredo-2025-WEB.pdf"), 6, 4_820_000, SCENE_NOW - 10_800, 0, false),
            (bench.get(3).map(|s| s.as_str()).unwrap_or("IT-OndaDomino-2025_compressed.pdf"), 5, 2_720_000, SCENE_NOW - 86_400, 1, false),
            (r"C:\Users\luca\Documents\Contratti\Contratto di fornitura 2026.pdf", 14, 2_410_000, SCENE_NOW - 172_800, 0, false),
            (r"C:\Users\luca\Documents\Amministrazione\Bilancio riservato.pdf", 38, 6_920_000, SCENE_NOW - 518_400, 12, false),
        ];
        for &(p, pages, size, ts, lp, pinned) in samples {
            st.record_open_at(p, pages, size, ts);
            st.update_last_page(p, lp);
            if pinned {
                st.toggle_pin(p);
            }
        }
    });
    show(s);
    // Mark the protected sample card explicitly for visual completeness
    s.home.covers.insert(
        path_key(r"C:\Users\luca\Documents\Amministrazione\Bilancio riservato.pdf"),
        CoverSlot::Protected,
    );
    let _ = TITLEBAR_H;
}

pub fn scene_home_empty(s: &mut Viewer) {
    s.home.store.update(|st| {
        st.complete_onboarding();
        st.clear_recent();
    });
    show(s);
}

pub fn scene_onboarding(s: &mut Viewer, step: usize) {
    s.home.screen = Screen::Tour(step.min(TOUR_STEPS - 1));
}
