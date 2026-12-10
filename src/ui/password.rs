//! Password modals in GPUI: automatic unlock prompt for encrypted PDFs and the
//! "Proteggi con password" export dialog (AES-256 / AES-128 + permissions).

use std::collections::VecDeque;
use std::sync::{Arc, mpsc};

use gpui::{
    AnyElement, Context, CursorStyle, Entity, FontWeight, MouseButton, Rgba, SharedString, Window,
    div, prelude::*, px, rgb, rgba,
};

use super::icons;
use super::text_input::TextInput;
use super::theme::{FONT_UI, Theme, icon, tooltip};
use super::{Viewer, ensure_pdf_extension, save_dialog_dir};
use crate::engine::DocState;
use crate::pdf::crypto::prepare_export_password;
use crate::pdf::document::OpenError;
use crate::pdf::writer::{EncryptOptions, EncryptionAlgo, PdfPermissions, export_encrypted};

fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

struct Prompt {
    tab_id: u64,
    generation: u64,
    path: String,
    name: String,
    wrong: bool,
    busy: bool,
}

enum ExportStatus {
    Idle,
    Choosing,
    Working(String),
    Done { path: String, name: String, bytes: u64, algo: EncryptionAlgo },
    Failed(String),
}

enum ExportEvent {
    Cancelled,
    Started(String),
    Finished(Result<(String, u64), String>),
}

struct ExportForm {
    tab_id: u64,
    doc: Arc<DocState>,
    name: String,
    algo: EncryptionAlgo,
    allow_print: bool,
    allow_copy: bool,
    allow_modify: bool,
    advanced_open: bool,
    invalid: Option<String>,
    status: ExportStatus,
    rx: Option<mpsc::Receiver<ExportEvent>>,
}

impl ExportForm {
    fn busy(&self) -> bool {
        matches!(self.status, ExportStatus::Choosing | ExportStatus::Working(_))
    }
}

pub struct PasswordUi {
    prompts: VecDeque<Prompt>,
    export: Option<ExportForm>,
    pub unlock_input: Entity<TextInput>,
    pub user_input: Entity<TextInput>,
    pub confirm_input: Entity<TextInput>,
    pub owner_input: Entity<TextInput>,
    reveal: bool,
}

impl PasswordUi {
    pub fn new(
        unlock_input: Entity<TextInput>,
        user_input: Entity<TextInput>,
        confirm_input: Entity<TextInput>,
        owner_input: Entity<TextInput>,
    ) -> Self {
        Self {
            prompts: VecDeque::new(),
            export: None,
            unlock_input,
            user_input,
            confirm_input,
            owner_input,
            reveal: false,
        }
    }

    pub fn is_open(&self) -> bool {
        !self.prompts.is_empty() || self.export.is_some()
    }

    pub fn document_opened(&mut self, tab_id: u64, generation: u64, cx: &mut Context<Viewer>) {
        let front_resolved = self.prompts.front().is_some_and(|p| p.tab_id == tab_id && p.generation <= generation);
        self.prompts.retain(|p| !(p.tab_id == tab_id && p.generation <= generation));
        if front_resolved {
            self.unlock_input.update(cx, |inp, cx| inp.clear(cx));
            self.set_reveal(false, cx);
        }
        if self.export.as_ref().is_some_and(|f| !f.busy() && f.tab_id == tab_id) {
            self.close_export(cx);
        }
    }

    pub fn set_prompt_generation(&mut self, tab_id: u64, path: &str, generation: u64) {
        if let Some(p) = self.prompts.iter_mut().find(|p| p.tab_id == tab_id && p.path == path) {
            p.generation = generation;
        }
    }

    pub fn tab_closed(&mut self, tab_id: u64, cx: &mut Context<Viewer>) {
        let front_removed = self.prompts.front().is_some_and(|p| p.tab_id == tab_id);
        self.prompts.retain(|p| p.tab_id != tab_id);
        if front_removed {
            self.unlock_input.update(cx, |inp, cx| inp.clear(cx));
            self.set_reveal(false, cx);
        }
    }

    fn set_reveal(&mut self, reveal: bool, cx: &mut Context<Viewer>) {
        self.reveal = reveal;
        for inp in [&self.unlock_input, &self.user_input, &self.confirm_input, &self.owner_input] {
            inp.update(cx, |e, cx| e.set_revealed(reveal, cx));
        }
    }

    fn close_export(&mut self, cx: &mut Context<Viewer>) {
        self.export = None;
        self.user_input.update(cx, |e, cx| e.clear(cx));
        self.confirm_input.update(cx, |e, cx| e.clear(cx));
        self.owner_input.update(cx, |e, cx| e.clear(cx));
        self.set_reveal(false, cx);
    }
}

pub fn handle_password_needed(
    s: &mut Viewer,
    generation: u64,
    err: &OpenError,
    cx: &mut Context<Viewer>,
) -> bool {
    let wrong = match err {
        OpenError::PasswordRequired => false,
        OpenError::WrongPassword => true,
        _ => {
            let front_removed = s.pw.prompts.front().is_some_and(|p| p.generation == generation);
            s.pw.prompts.retain(|p| p.generation != generation);
            if front_removed {
                s.pw.unlock_input.update(cx, |e, cx| e.clear(cx));
                s.pw.set_reveal(false, cx);
            }
            return false;
        }
    };
    let Some((tab_id, path)) = s.tabs.loading_target(generation) else { return false };
    s.tabs.pause_load(generation);
    if let Some(pos) = s.pw.prompts.iter().position(|p| p.tab_id == tab_id && p.path == path) {
        let p = &mut s.pw.prompts[pos];
        p.generation = generation;
        p.wrong = wrong;
        p.busy = false;
        if pos == 0 && !s.pw.reveal {
            s.pw.unlock_input.update(cx, |e, cx| e.clear(cx));
        }
    } else {
        let was_empty = s.pw.prompts.is_empty();
        s.pw.prompts.push_back(Prompt {
            tab_id,
            generation,
            name: file_name(&path),
            path,
            wrong,
            busy: false,
        });
        if was_empty {
            s.pw.set_reveal(false, cx);
            s.pw.unlock_input.update(cx, |e, cx| e.clear(cx));
        }
    }
    true
}

pub fn submit_unlock(s: &mut Viewer, window: &mut Window, cx: &mut Context<Viewer>) {
    let Some(p) = s.pw.prompts.front_mut() else { return };
    if p.busy {
        return;
    }
    p.busy = true;
    p.wrong = false;
    let (tab_id, path) = (p.tab_id, p.path.clone());
    let password = s.pw.unlock_input.read(cx).text().to_string();
    s.unlock_tab_with(tab_id, &path, password, window, cx);
}

pub fn cancel_unlock(s: &mut Viewer, window: &mut Window, cx: &mut Context<Viewer>) {
    let prompt = s.pw.prompts.pop_front();
    s.pw.unlock_input.update(cx, |e, cx| e.clear(cx));
    s.pw.set_reveal(false, cx);
    if let Some(p) = prompt {
        if let Some(idx) = s.tabs.index_of(p.tab_id) {
            if s.tabs.get(p.tab_id).is_some_and(|t| t.doc.is_none()) {
                if s.tabs.len() > 1 {
                    s.close_tab(idx, window, cx);
                } else {
                    s.tabs.reset_blank(p.tab_id);
                }
            }
        }
    }
    cx.notify();
}

pub fn open_protect(s: &mut Viewer, window: &mut Window, cx: &mut Context<Viewer>) {
    let Some(doc) = s.tab().doc.clone() else { return };
    if s.pw.is_open() {
        return;
    }
    let tab_id = s.tab().id;
    let name = doc.name.clone();
    s.pw.set_reveal(false, cx);
    s.pw.user_input.update(cx, |e, cx| e.clear(cx));
    s.pw.confirm_input.update(cx, |e, cx| e.clear(cx));
    s.pw.owner_input.update(cx, |e, cx| e.clear(cx));
    s.pw.export = Some(ExportForm {
        tab_id,
        doc,
        name,
        algo: EncryptionAlgo::Aes256,
        allow_print: true,
        allow_copy: true,
        allow_modify: true,
        advanced_open: false,
        invalid: None,
        status: ExportStatus::Idle,
        rx: None,
    });
    s.pw.user_input.read(cx).focus(window);
    cx.notify();
}

/// Cycles focus cleanly with Tab / Shift+Tab across Protect modal password fields.
pub fn cycle_protect_field(s: &mut Viewer, from_idx: usize, shift: bool, window: &mut Window, cx: &mut Context<Viewer>) {
    let adv = s.pw.export.as_ref().is_some_and(|f| f.advanced_open);
    let count = if adv { 3 } else { 2 };
    let next = if shift {
        (from_idx + count - 1) % count
    } else {
        (from_idx + 1) % count
    };
    match next {
        0 => s.pw.user_input.read(cx).focus(window),
        1 => s.pw.confirm_input.read(cx).focus(window),
        _ => s.pw.owner_input.read(cx).focus(window),
    }
    cx.notify();
}

pub fn close_protect(s: &mut Viewer, cx: &mut Context<Viewer>) {
    if s.pw.export.as_ref().is_some_and(|f| !f.busy()) {
        s.pw.close_export(cx);
        cx.notify();
    }
}

pub fn start_export(s: &mut Viewer, cx: &mut Context<Viewer>) {
    let (user, confirm, owner) = (
        s.pw.user_input.read(cx).text().to_string(),
        s.pw.confirm_input.read(cx).text().to_string(),
        s.pw.owner_input.read(cx).text().to_string(),
    );
    let Some(form) = &mut s.pw.export else { return };
    if form.busy() {
        return;
    }
    let doc = form.doc.clone();
    let scheme = form.algo.scheme();
    form.invalid = if user.is_empty() && owner.is_empty() {
        Some("Inserisci una password per aprire il file (oppure apri le Impostazioni avanzate per limitare solo i permessi).".into())
    } else if user != confirm {
        Some("Le due password non coincidono.".into())
    } else if let Err(msg) = prepare_export_password(scheme, &user).and_then(|_| prepare_export_password(scheme, &owner)) {
        Some(msg)
    } else {
        None
    };
    if form.invalid.is_some() {
        cx.notify();
        return;
    }

    let opts = EncryptOptions {
        user_password: user,
        owner_password: owner,
        permissions: PdfPermissions {
            allow_print: form.allow_print,
            allow_copy: form.allow_copy,
            allow_modify: form.allow_modify,
            allow_annotations: form.allow_modify,
        },
        algorithm: form.algo,
    };
    let (tx, rx) = mpsc::channel();
    form.rx = Some(rx);
    form.status = ExportStatus::Choosing;
    let waker = s.waker.clone();
    let dir = save_dialog_dir(&doc.path);
    let stem = std::path::Path::new(&doc.name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "documento".into());
    let default_name = format!("{stem}_protetto.pdf");

    let prompt = cx.prompt_for_new_path(&dir, Some(&default_name));
    cx.spawn(async move |_this, _cx| {
        let notify = |tx: &mpsc::Sender<ExportEvent>, waker: &Option<crate::engine::Waker>, event: ExportEvent| {
            let _ = tx.send(event);
            if let Some(w) = waker {
                w();
            }
        };
        let path = match prompt.await {
            Ok(Ok(Some(path))) => ensure_pdf_extension(path),
            _ => {
                notify(&tx, &waker, ExportEvent::Cancelled);
                return;
            }
        };
        notify(&tx, &waker, ExportEvent::Started(path.clone()));
        let spawned = std::thread::Builder::new().name("pdf-export".into()).stack_size(8 << 20).spawn(move || {
            let result = export_encrypted(&doc.pdf.doc, &path, &opts).map(|bytes| (path, bytes));
            let _ = tx.send(ExportEvent::Finished(result));
            if let Some(w) = &waker {
                w();
            }
        });
        if spawned.is_err() {
            // Channel closes if thread creation fails.
        }
    })
    .detach();
    cx.notify();
}

pub fn poll(s: &mut Viewer) -> bool {
    let Some(form) = &mut s.pw.export else { return false };
    let Some(rx) = form.rx.take() else { return false };
    let mut changed = false;
    loop {
        match rx.try_recv() {
            Ok(ExportEvent::Started(path)) => {
                form.status = ExportStatus::Working(file_name(&path));
                changed = true;
            }
            Ok(ExportEvent::Cancelled) => {
                form.status = ExportStatus::Idle;
                return true;
            }
            Ok(ExportEvent::Finished(result)) => {
                form.status = match result {
                    Ok((path, bytes)) => ExportStatus::Done {
                        name: file_name(&path),
                        path,
                        bytes,
                        algo: form.algo,
                    },
                    Err(e) => ExportStatus::Failed(e),
                };
                return true;
            }
            Err(mpsc::TryRecvError::Empty) => {
                form.rx = Some(rx);
                return changed;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                form.status = ExportStatus::Failed("Esportazione interrotta in modo imprevisto.".into());
                return true;
            }
        }
    }
}

fn size_label(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0).replace('.', ",")
    } else {
        format!("{:.0} KB", (bytes as f64 / 1024.0).max(1.0))
    }
}

fn banner(msg: String, color: Rgba, bg: Rgba) -> impl IntoElement {
    div()
        .w_full()
        .px(px(12.0))
        .py(px(9.0))
        .rounded(px(8.0))
        .bg(bg)
        .border_1()
        .border_color(color)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(9.0))
        .child(div().size(px(7.0)).rounded_full().bg(color).flex_shrink_0())
        .child(
            div()
                .flex_1()
                .font_family(FONT_UI)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(msg),
        )
}

fn labeled_field(
    theme: &Theme,
    label: &'static str,
    input: Entity<TextInput>,
    invalid: bool,
    trailing: Option<AnyElement>,
    window: &Window,
    cx: &Context<Viewer>,
) -> impl IntoElement {
    let focused = input.read(cx).is_focused(window);
    let border = if invalid {
        theme.danger
    } else if focused {
        theme.accent
    } else {
        theme.border
    };

    let mut box_row = div()
        .w_full()
        .h(px(36.0))
        .px(px(11.0))
        .rounded(px(8.0))
        .bg(theme.well)
        .border_1()
        .border_color(border)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(div().flex_1().h_full().min_w_0().child(input));

    if let Some(t) = trailing {
        box_row = box_row.child(t);
    }

    div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.ink_muted)
                .child(label),
        )
        .child(box_row)
}

fn checkbox(
    theme: &Theme,
    id: &'static str,
    label: &'static str,
    checked: bool,
    on_toggle: impl Fn(&mut Viewer, &mut Context<Viewer>) + 'static,
    cx: &mut Context<Viewer>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .cursor(CursorStyle::PointingHand)
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            on_toggle(this, cx);
            cx.notify();
        }))
        .child(
            div()
                .size(px(17.0))
                .rounded(px(4.5))
                .flex()
                .items_center()
                .justify_center()
                .bg(if checked { theme.accent } else { theme.well })
                .border_1()
                .border_color(if checked { theme.accent } else { theme.border })
                .when(checked, |el| el.child(icon(icons::CHECK, px(11.0), rgb(0xFFFFFF)))),
        )
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(12.5))
                .text_color(theme.ink)
                .child(label),
        )
}

pub fn render_overlay(viewer: &Viewer, theme: &Theme, window: &Window, cx: &mut Context<Viewer>) -> Option<AnyElement> {
    if let Some(prompt) = viewer.pw.prompts.front() {
        return Some(render_unlock(viewer, theme, prompt, window, cx).into_any_element());
    }
    if let Some(form) = &viewer.pw.export {
        return Some(render_export(viewer, theme, form, window, cx).into_any_element());
    }
    None
}

fn render_unlock(
    viewer: &Viewer,
    theme: &Theme,
    prompt: &Prompt,
    window: &Window,
    cx: &mut Context<Viewer>,
) -> impl IntoElement {
    let queue_len = viewer.pw.prompts.len();
    let tab_is_empty = viewer
        .tabs
        .get(prompt.tab_id)
        .is_some_and(|t| t.doc.is_none());

    let reveal_btn = div()
        .id("pw-reveal")
        .size(px(24.0))
        .rounded(px(5.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor(CursorStyle::PointingHand)
        .hover(|s| s.bg(theme.surface_hover))
        .tooltip(tooltip(if viewer.pw.reveal { "Nascondi password" } else { "Mostra password" }, None))
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            let next = !this.pw.reveal;
            this.pw.set_reveal(next, cx);
            cx.notify();
        }))
        .child(icon(if viewer.pw.reveal { icons::EYE_OFF } else { icons::EYE }, px(14.0), theme.ink_muted))
        .into_any_element();

    let busy = prompt.busy;
    let mut card = div()
        .w(px(440.0))
        .p(px(24.0))
        .rounded(px(16.0))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(theme.modal_shadow())
        .flex()
        .flex_col()
        .gap(px(16.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(
                    div()
                        .size(px(40.0))
                        .rounded(px(11.0))
                        .bg(theme.accent_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(icons::LOCK, px(19.0), theme.accent)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .font_family(FONT_UI)
                                        .text_size(px(15.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.ink)
                                        .child("Documento protetto"),
                                )
                                .when(queue_len > 1, |el| {
                                    el.child(
                                        div()
                                            .px(px(7.0))
                                            .py(px(1.5))
                                            .rounded_full()
                                            .bg(theme.well)
                                            .border_1()
                                            .border_color(theme.hairline)
                                            .font_family(FONT_UI)
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.ink_muted)
                                            .child(format!("1 di {queue_len}")),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(12.5))
                                .text_color(theme.ink_muted)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(prompt.name.clone()),
                        ),
                ),
        )
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(13.0))
                .text_color(theme.ink_muted)
                .child("Inserisci la password per aprire e leggere questo PDF."),
        )
        .child(labeled_field(
            theme,
            "Password",
            viewer.pw.unlock_input.clone(),
            prompt.wrong,
            Some(reveal_btn),
            window,
            cx,
        ));

    if prompt.wrong {
        card = card.child(banner(
            "Password errata. Controlla maiuscole e minuscole e riprova.".into(),
            theme.danger,
            theme.danger_soft,
        ));
    }

    card = card.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .pt(px(4.0))
            .child(
                div()
                    .id("pw-unlock-cancel")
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
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        cancel_unlock(this, window, cx);
                    }))
                    .child(if tab_is_empty { "Chiudi scheda" } else { "Annulla" }),
            )
            .child(
                div()
                    .id("pw-unlock-ok")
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
                    .when(!busy, |el| {
                        el.on_click(cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            submit_unlock(this, window, cx);
                        }))
                    })
                    .child(if busy { "Verifica\u{2026}" } else { "Sblocca" }),
            ),
    );

    div()
        .id("pw-unlock-scrim")
        .absolute()
        .inset_0()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                cancel_unlock(this, window, cx);
            }),
        )
        .child(card)
}

fn render_export(
    viewer: &Viewer,
    theme: &Theme,
    form: &ExportForm,
    window: &Window,
    cx: &mut Context<Viewer>,
) -> impl IntoElement {
    let busy = form.busy();
    let user_val = viewer.pw.user_input.read(cx).text().to_string();
    let confirm_val = viewer.pw.confirm_input.read(cx).text().to_string();
    let owner_val = viewer.pw.owner_input.read(cx).text().to_string();
    let mismatch = !confirm_val.is_empty() && confirm_val != user_val;
    let only_owner_warn = user_val.is_empty() && !owner_val.is_empty();
    let adv_open = form.advanced_open;
    let done_path = match &form.status {
        ExportStatus::Done { path, .. } => Some(path.clone()),
        _ => None,
    };

    let algo_btn = |algo: EncryptionAlgo, note: &'static str, cx: &mut Context<Viewer>| {
        let on = form.algo == algo;
        div()
            .id(SharedString::from(format!("algo-{}", algo.label())))
            .flex_1()
            .h(px(30.0))
            .rounded(px(6.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .cursor(CursorStyle::PointingHand)
            .bg(if on { theme.surface } else { rgba(0x00000000) })
            .hover(|s| if on { s.bg(theme.surface) } else { s.bg(theme.surface_hover) })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if let Some(f) = &mut this.pw.export {
                    f.algo = algo;
                }
                cx.notify();
            }))
            .child(
                div()
                    .font_family(FONT_UI)
                    .text_size(px(12.5))
                    .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if on { theme.ink } else { theme.ink_muted })
                    .child(algo.label()),
            )
            .child(
                div()
                    .font_family(FONT_UI)
                    .text_size(px(11.5))
                    .text_color(theme.ink_subtle)
                    .child(note),
            )
    };

    let status_banner = match (&form.status, form.invalid.as_deref()) {
        (_, Some(msg)) => Some(banner(msg.to_string(), theme.danger, theme.danger_soft)),
        (ExportStatus::Idle, None) if only_owner_warn => Some(banner(
            "Attenzione: senza password di apertura, chiunque potr\u{00E0} aprire il file (verranno limitati solo i permessi).".into(),
            theme.warning,
            theme.warning_soft,
        )),
        (ExportStatus::Idle, None) => None,
        (ExportStatus::Choosing, None) => Some(banner(
            "Scegli dove salvare la copia protetta\u{2026}".into(),
            theme.accent,
            theme.accent_soft,
        )),
        (ExportStatus::Working(name), None) => Some(banner(
            format!("Esportazione di {name}\u{2026}"),
            theme.accent,
            theme.accent_soft,
        )),
        (ExportStatus::Done { name, bytes, algo, .. }, None) => Some(banner(
            format!("PDF protetto salvato: {name} ({}, {})", size_label(*bytes), algo.label()),
            theme.good,
            theme.good_soft,
        )),
        (ExportStatus::Failed(e), None) => Some(banner(
            format!("Esportazione non riuscita: {e}"),
            theme.danger,
            theme.danger_soft,
        )),
    };

    let mut card = div()
        .w(px(530.0))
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
                        .size(px(40.0))
                        .rounded(px(11.0))
                        .bg(theme.accent_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(icons::LOCK, px(19.0), theme.accent)),
                )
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
                                .text_size(px(15.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.ink)
                                .child("Proteggi con password"),
                        )
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(12.5))
                                .text_color(theme.ink_muted)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(form.name.clone()),
                        ),
                ),
        )
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(12.0))
                .child(labeled_field(theme, "Password per aprire il file", viewer.pw.user_input.clone(), false, None, window, cx))
                .child(labeled_field(theme, "Conferma password", viewer.pw.confirm_input.clone(), mismatch, None, window, cx)),
        )
        .child(checkbox(
            theme,
            "pw-exp-reveal",
            "Mostra password",
            viewer.pw.reveal,
            |this, cx| {
                let next = !this.pw.reveal;
                this.pw.set_reveal(next, cx);
            },
            cx,
        ))
        .child(
            div()
                .id("pw-adv-toggle")
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(theme.well)
                .border_1()
                .border_color(theme.hairline)
                .hover(|s| s.border_color(theme.border))
                .cursor(CursorStyle::PointingHand)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    if let Some(f) = &mut this.pw.export {
                        f.advanced_open = !f.advanced_open;
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.ink)
                                .child("Impostazioni avanzate"),
                        )
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(11.5))
                                .text_color(theme.ink_muted)
                                .child("Limita stampa, copia o modifiche"),
                        ),
                )
                .child(icon(
                    if adv_open { icons::CHEVRON_UP } else { icons::CHEVRON_DOWN },
                    px(14.0),
                    theme.ink_muted,
                )),
        );

    if adv_open {
        card = card.child(
            div()
                .w_full()
                .p(px(14.0))
                .rounded(px(10.0))
                .bg(theme.chrome)
                .border_1()
                .border_color(theme.hairline)
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(labeled_field(
                            theme,
                            "Password per modificare i permessi (facoltativa)",
                            viewer.pw.owner_input.clone(),
                            false,
                            None,
                            window,
                            cx,
                        ))
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(11.5))
                                .text_color(theme.ink_subtle)
                                .child("Se resta vuota viene generata automaticamente per proteggere i permessi scelti."),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.ink_muted)
                                .child("Livello di crittografia"),
                        )
                        .child(
                            div()
                                .p(px(3.0))
                                .rounded(px(8.0))
                                .bg(theme.well)
                                .border_1()
                                .border_color(theme.hairline)
                                .flex()
                                .flex_row()
                                .gap(px(3.0))
                                .child(algo_btn(EncryptionAlgo::Aes256, "consigliato", cx))
                                .child(algo_btn(EncryptionAlgo::Aes128, "compatibilit\u{00E0}", cx)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.ink_muted)
                                .child("Permessi consentiti"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(16.0))
                                .child(checkbox(
                                    theme,
                                    "perm-print",
                                    "Stampa",
                                    form.allow_print,
                                    |this, _| {
                                        if let Some(f) = &mut this.pw.export {
                                            f.allow_print = !f.allow_print;
                                        }
                                    },
                                    cx,
                                ))
                                .child(checkbox(
                                    theme,
                                    "perm-copy",
                                    "Copia testo",
                                    form.allow_copy,
                                    |this, _| {
                                        if let Some(f) = &mut this.pw.export {
                                            f.allow_copy = !f.allow_copy;
                                        }
                                    },
                                    cx,
                                ))
                                .child(checkbox(
                                    theme,
                                    "perm-mod",
                                    "Modifiche e annotazioni",
                                    form.allow_modify,
                                    |this, _| {
                                        if let Some(f) = &mut this.pw.export {
                                            f.allow_modify = !f.allow_modify;
                                        }
                                    },
                                    cx,
                                )),
                        ),
                ),
        );
    }

    if let Some(sb) = status_banner {
        card = card.child(sb);
    }

    let footer = if let Some(saved_path) = done_path {
        let p_open = saved_path.clone();
        let p_reveal = saved_path;
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .pt(px(6.0))
            .border_t_1()
            .border_color(theme.hairline)
            .child(
                div()
                    .id("pw-exp-close")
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
                        close_protect(this, cx);
                    }))
                    .child("Chiudi"),
            )
            .child(
                div()
                    .id("pw-exp-reveal")
                    .h(px(34.0))
                    .px(px(14.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .cursor(CursorStyle::PointingHand)
                    .hover(|s| s.bg(theme.surface_hover))
                    .font_family(FONT_UI)
                    .text_size(px(13.0))
                    .text_color(theme.ink)
                    .on_click(cx.listener(move |_this, _, _, cx| {
                        cx.stop_propagation();
                        cx.reveal_path(std::path::Path::new(&p_reveal));
                    }))
                    .child(icon(icons::EXTERNAL, px(13.5), theme.ink_muted))
                    .child("Mostra nella cartella"),
            )
            .child(
                div()
                    .id("pw-exp-open-copy")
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
                        close_protect(this, cx);
                        this.open_in_new_tab(&p_open, window, cx);
                    }))
                    .child("Apri copia protetta"),
            )
    } else {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .pt(px(6.0))
            .border_t_1()
            .border_color(theme.hairline)
            .child(
                div()
                    .id("pw-exp-cancel")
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
                    .when(!busy, |el| {
                        el.on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            close_protect(this, cx);
                        }))
                    })
                    .child("Annulla"),
            )
            .child(
                div()
                    .id("pw-exp-ok")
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
                    .when(!busy, |el| {
                        el.on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            start_export(this, cx);
                        }))
                    })
                    .child(if busy { "Esportazione\u{2026}" } else { "Esporta PDF protetto\u{2026}" }),
            )
    };

    card = card.child(footer);

    div()
        .id("pw-export-scrim")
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
                close_protect(this, cx);
            }),
        )
        .child(card)
}

pub fn scene_password(s: &mut Viewer, cx: &mut Context<Viewer>) {
    s.pw.prompts.clear();
    s.pw.prompts.push_back(Prompt {
        tab_id: s.tab().id,
        generation: s.tab().generation,
        path: "Contratto-riservato-2026.pdf".into(),
        name: "Contratto-riservato-2026.pdf".into(),
        wrong: true,
        busy: false,
    });
    s.pw.unlock_input.update(cx, |e, cx| e.set_text("segreta", cx));
}

pub fn scene_protect(s: &mut Viewer, window: &mut Window, cx: &mut Context<Viewer>) {
    open_protect(s, window, cx);
    s.pw.user_input.update(cx, |e, cx| e.set_text("segreta-123", cx));
    s.pw.confirm_input.update(cx, |e, cx| e.set_text("segreta-123", cx));
    if let Some(f) = &mut s.pw.export {
        f.allow_copy = false;
        f.advanced_open = true;
        f.status = ExportStatus::Done {
            path: "IT-Iron-Planter-WEB_protetto.pdf".into(),
            name: "IT-Iron-Planter-WEB_protetto.pdf".into(),
            bytes: 9_489_959,
            algo: EncryptionAlgo::Aes256,
        };
    }
}
