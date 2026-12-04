//! Password modals of the viewer, in the Studio Graphite style of `ui.rs`:
//!
//! - the **unlock prompt**, shown automatically when an encrypted PDF needs a password;
//! - the **"Proteggi" dialog**, which exports a password-protected copy of the open document
//!   (native Save dialog and export run off the UI thread).
//!
//! This file is a child module of `ui` (`ui::password`), so it shares the viewer state and the
//! design tokens while keeping `ui.rs` free of the feature's details. `ui.rs` only calls the
//! `pub(super)` entry points below.

use std::collections::VecDeque;
use std::sync::{mpsc, Arc};

use rune::{col, el, row, spacer, text, text_input, Color, Cursor, El, TextEdit, Tx};

use super::{font_ui, hex, Palette, Viewer};
use crate::engine::DocState;
use crate::pdf::crypto::prepare_export_password;
use crate::pdf::document::OpenError;
use crate::pdf::writer::{export_encrypted, EncryptOptions, EncryptionAlgo, PdfPermissions};
use crate::sys;

/// A masked single-line field: no undo, copy or IME, buffers wiped on drop.
fn secure_edit() -> TextEdit {
    TextEdit::new("").secure()
}

fn file_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string())
}

/// The unlock prompt of one encrypted file.
struct Prompt {
    tab_id: u64,
    generation: u64,
    path: String,
    name: String,
    /// The last attempt was rejected.
    wrong: bool,
    /// An attempt is being verified off the UI thread.
    busy: bool,
}

enum ExportStatus {
    Idle,
    /// The native Save dialog is open.
    Choosing,
    /// The protected copy is being written (file name).
    Working(String),
    Done { name: String, bytes: u64, algo: EncryptionAlgo },
    Failed(String),
}

enum ExportEvent {
    Cancelled,
    Started(String),
    Finished(Result<(String, u64), String>),
}

/// State of the "Proteggi" dialog (the password fields live in [`PasswordUi`]).
struct ExportForm {
    tab_id: u64,
    /// Document captured when the dialog opened, so focus changes never export another PDF.
    doc: Arc<DocState>,
    /// Name of the document being protected.
    name: String,
    algo: EncryptionAlgo,
    allow_print: bool,
    allow_copy: bool,
    allow_modify: bool,
    /// Validation message of the last export attempt.
    invalid: Option<String>,
    status: ExportStatus,
    rx: Option<mpsc::Receiver<ExportEvent>>,
}

impl ExportForm {
    fn busy(&self) -> bool {
        matches!(self.status, ExportStatus::Choosing | ExportStatus::Working(_))
    }
}

/// Everything the password feature adds to the viewer state.
pub(super) struct PasswordUi {
    prompts: VecDeque<Prompt>,
    export: Option<ExportForm>,
    unlock: TextEdit,
    user: TextEdit,
    confirm: TextEdit,
    owner: TextEdit,
    /// Show the typed passwords in clear.
    reveal: bool,
}

impl Default for PasswordUi {
    fn default() -> Self {
        PasswordUi { prompts: VecDeque::new(), export: None, unlock: secure_edit(), user: secure_edit(), confirm: secure_edit(), owner: secure_edit(), reveal: false }
    }
}

impl PasswordUi {
    /// True while a modal is on screen: global keyboard shortcuts are suspended.
    pub(super) fn is_open(&self) -> bool {
        !self.prompts.is_empty() || self.export.is_some()
    }

    /// A document was installed in `tab_id` (as `generation`): resolve any prompt on `tab_id`
    /// whose generation matches or was superseded (`<= generation`), while preserving prompts
    /// queued for other tabs, and close an idle export dialog only if it belonged to that tab.
    pub(super) fn document_opened(&mut self, tab_id: u64, generation: u64) {
        let front_resolved = self.prompts.front().is_some_and(|p| p.tab_id == tab_id && p.generation <= generation);
        self.prompts.retain(|p| !(p.tab_id == tab_id && p.generation <= generation));
        if front_resolved {
            self.unlock = secure_edit();
            self.set_reveal(false);
        }
        if self.export.as_ref().is_some_and(|f| !f.busy() && f.tab_id == tab_id) {
            self.close_export();
        }
    }

    /// Stamps the active unlock prompt for `(tab_id, path)` with its new load `generation`
    /// BEFORE the load starts so synchronous/inline completion matches the exact generation.
    pub(super) fn set_prompt_generation(&mut self, tab_id: u64, path: &str, generation: u64) {
        if let Some(p) = self.prompts.iter_mut().find(|p| p.tab_id == tab_id && p.path == path) {
            p.generation = generation;
        }
    }

    /// A tab was closed: drop any queued unlock prompts waiting on it.
    pub(super) fn tab_closed(&mut self, tab_id: u64) {
        let front_removed = self.prompts.front().is_some_and(|p| p.tab_id == tab_id);
        self.prompts.retain(|p| p.tab_id != tab_id);
        if front_removed {
            self.unlock = secure_edit();
            self.set_reveal(false);
        }
    }

    fn set_reveal(&mut self, reveal: bool) {
        self.reveal = reveal;
        for edit in [&mut self.unlock, &mut self.user, &mut self.confirm, &mut self.owner] {
            edit.set_revealed(reveal);
        }
    }

    fn close_export(&mut self) {
        self.export = None;
        // Dropping the fields wipes the typed passwords.
        self.user = secure_edit();
        self.confirm = secure_edit();
        self.owner = secure_edit();
        self.set_reveal(false);
    }
}

fn unlock_edit(s: &mut Viewer) -> &mut TextEdit {
    &mut s.pw.unlock
}
fn user_edit(s: &mut Viewer) -> &mut TextEdit {
    &mut s.pw.user
}
fn confirm_edit(s: &mut Viewer) -> &mut TextEdit {
    &mut s.pw.confirm
}
fn owner_edit(s: &mut Viewer) -> &mut TextEdit {
    &mut s.pw.owner
}

impl Viewer {
    /// Handles a failed open. Returns true when the failure is a missing or wrong password,
    /// in which case the unlock prompt is queued (or updated) instead of an error.
    pub(super) fn password_needed(&mut self, generation: u64, err: &OpenError) -> bool {
        let wrong = match err {
            OpenError::PasswordRequired => false,
            OpenError::WrongPassword => true,
            _ => {
                let front_removed = self.pw.prompts.front().is_some_and(|p| p.generation == generation);
                self.pw.prompts.retain(|p| p.generation != generation);
                if front_removed {
                    self.pw.unlock = secure_edit();
                    self.pw.set_reveal(false);
                }
                return false;
            }
        };
        let Some((tab_id, path)) = self.tabs.loading_target(generation) else { return false };
        self.tabs.pause_load(generation);
        if let Some(pos) = self.pw.prompts.iter().position(|p| p.tab_id == tab_id && p.path == path) {
            let p = &mut self.pw.prompts[pos];
            p.generation = generation;
            p.wrong = wrong;
            p.busy = false;
            // A rejected password that cannot be read back is retyped from scratch.
            if pos == 0 && !self.pw.reveal {
                self.pw.unlock = secure_edit();
            }
        } else {
            let was_empty = self.pw.prompts.is_empty();
            self.pw.prompts.push_back(Prompt { tab_id, generation, name: file_name(&path), path, wrong, busy: false });
            if was_empty {
                self.pw.set_reveal(false);
                self.pw.unlock = secure_edit();
            }
        }
        true
    }

    fn submit_unlock(&mut self) {
        let Some(p) = self.pw.prompts.front_mut() else { return };
        if p.busy {
            return;
        }
        p.busy = true;
        p.wrong = false;
        let (tab_id, path, password) = (p.tab_id, p.path.clone(), self.pw.unlock.text.clone());
        self.unlock_tab_with(tab_id, &path, password);
    }

    fn cancel_unlock(&mut self) {
        let prompt = self.pw.prompts.pop_front();
        self.pw.unlock = secure_edit();
        self.pw.set_reveal(false);
        if let Some(p) = prompt {
            if let Some(idx) = self.tabs.index_of(p.tab_id) {
                if self.tabs.get(p.tab_id).is_some_and(|t| t.doc.is_none()) {
                    if self.tabs.len() > 1 {
                        self.close_tab(idx);
                    } else {
                        self.tabs.reset_blank(p.tab_id);
                    }
                }
            }
        }
    }

    /// Opens the "Proteggi" dialog for the current document.
    pub(super) fn open_protect(&mut self) {
        let Some(doc) = self.tab().doc.clone() else { return };
        if self.pw.is_open() {
            return;
        }
        let tab_id = self.tab().id;
        let name = doc.name.clone();
        self.pw.set_reveal(false);
        self.pw.export = Some(ExportForm {
            tab_id,
            doc,
            name,
            algo: EncryptionAlgo::Aes256,
            allow_print: true,
            allow_copy: true,
            allow_modify: true,
            invalid: None,
            status: ExportStatus::Idle,
            rx: None,
        });
    }

    fn close_protect(&mut self) {
        // The dialog stays up while the Save dialog or the export is running.
        if self.pw.export.as_ref().is_some_and(|f| !f.busy()) {
            self.pw.close_export();
        }
    }

    /// Validates the form, then asks for the destination with the native Save dialog and
    /// exports on a background thread.
    fn start_export(&mut self) {
        if self.sync {
            if let Some(form) = &mut self.pw.export {
                form.status = ExportStatus::Failed("Esportazione non disponibile senza finestra.".into());
            }
            return;
        }
        self.export_with(|dir, default_name| sys::save_file_dialog(dir, Some(default_name), "Esporta PDF protetto"));
    }

    /// `start_export` with the destination picked by `choose(initial_dir, default_name)`,
    /// which runs on the export thread (`None` cancels).
    fn export_with(&mut self, choose: impl FnOnce(Option<&str>, &str) -> Option<String> + Send + 'static) {
        let Some(form) = &mut self.pw.export else { return };
        if form.busy() {
            return;
        }
        let doc = form.doc.clone();
        let (user, owner) = (self.pw.user.text.clone(), self.pw.owner.text.clone());
        let scheme = form.algo.scheme();
        form.invalid = if user.is_empty() && owner.is_empty() {
            Some("Inserisci una password utente (o solo quella proprietario, per limitare i permessi senza chiedere la password all\u{2019}apertura).".into())
        } else if user != self.pw.confirm.text {
            Some("Le due password utente non coincidono.".into())
        } else if let Err(msg) = prepare_export_password(scheme, &user).and_then(|_| prepare_export_password(scheme, &owner)) {
            Some(msg)
        } else {
            None
        };
        if form.invalid.is_some() {
            return;
        }
        let opts = EncryptOptions {
            user_password: user,
            owner_password: owner,
            // "Consenti modifiche" covers both editing the contents and annotating / filling forms.
            permissions: PdfPermissions { allow_print: form.allow_print, allow_copy: form.allow_copy, allow_modify: form.allow_modify, allow_annotations: form.allow_modify },
            algorithm: form.algo,
        };
        let (tx, rx) = mpsc::channel();
        form.rx = Some(rx);
        form.status = ExportStatus::Choosing;
        let waker = self.waker.clone();
        let dir = std::path::Path::new(&doc.path).parent().map(|p| p.to_string_lossy().to_string()).filter(|d| !d.is_empty());
        let stem = std::path::Path::new(&doc.name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "documento".into());
        let default_name = format!("{stem}_protetto.pdf");
        let spawned = std::thread::Builder::new().name("pdf-export".into()).stack_size(8 << 20).spawn(move || {
            let notify = |event: ExportEvent| {
                let _ = tx.send(event);
                if let Some(w) = &waker {
                    w();
                }
            };
            let Some(path) = choose(dir.as_deref(), &default_name) else {
                notify(ExportEvent::Cancelled);
                return;
            };
            notify(ExportEvent::Started(path.clone()));
            let result = export_encrypted(&doc.pdf.doc, &path, &opts).map(|bytes| (path, bytes));
            notify(ExportEvent::Finished(result));
        });
        if spawned.is_err() {
            form.rx = None;
            form.status = ExportStatus::Failed("Impossibile avviare l\u{2019}esportazione.".into());
        }
    }

    /// Drains the events of a running export. Returns true when the view must be rebuilt.
    pub(super) fn poll_password(&mut self) -> bool {
        let Some(form) = &mut self.pw.export else { return false };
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
                        Ok((path, bytes)) => ExportStatus::Done { name: file_name(&path), bytes, algo: form.algo },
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
}

// ============================================================================
// View
// ============================================================================

/// A small padlock drawn with two boxes (no icon font needed).
fn lock_icon(color: Color, k: f32) -> El {
    col()
        .items_center()
        .child(el().size(8.0 * k, 7.5 * k).radius(4.0 * k).border(1.5 * k, color).mb(-3.0 * k))
        .child(el().size(12.0 * k, 8.5 * k).radius(2.0 * k).fill(color))
}

/// Toolbar button that opens the "Proteggi" dialog (only with a document open).
pub(super) fn protect_button(s: &Viewer, p: &Palette) -> Option<El> {
    s.tab().doc.as_ref()?;
    Some(
        row()
            .key("protect")
            .role("button")
            .label("Proteggi con password")
            .h(28.0)
            .px(10.0)
            .gap(7.0)
            .radius(6.0)
            .items_center()
            .cursor(Cursor::Pointer)
            .fill(p.surface)
            .hover_fill(p.surface_hover)
            .border(1.0, p.hairline)
            .on_press_tx(|s: &mut Viewer, _| s.open_protect())
            .child(lock_icon(p.ink_dim, 0.8))
            .child(text("Proteggi").font(font_ui(12.0, 500.0)).color(p.ink).nowrap()),
    )
}

fn button(p: &Palette, key: &str, label: &str, primary: bool, enabled: bool, f: impl Fn(&mut Viewer, &mut Tx) + 'static) -> El {
    let b = el()
        .key(key.to_string())
        .role("button")
        .label(label.to_string())
        .h(30.0)
        .px(14.0)
        .radius(7.0)
        .center()
        .fill(if primary { p.accent } else { p.surface })
        .border(1.0, if primary { p.accent } else { p.page_border })
        .child(text(label.to_string()).font(font_ui(12.5, if primary { 600.0 } else { 500.0 })).color(if primary { hex("#FFFFFF") } else { p.ink }).nowrap());
    if enabled {
        b.cursor(Cursor::Pointer).hover_fill(if primary { hex("#6AA0FF") } else { p.surface_hover }).on_press_tx(f)
    } else {
        b.opacity(0.45).disabled(true)
    }
}

/// Labelled password field. `trailing` is an optional control inside the field box. The caller
/// sizes the returned column (`w_full` in a column, `grow` in a row).
#[allow(clippy::too_many_arguments)]
fn field(p: &Palette, key: &str, label: &str, edit: &TextEdit, placeholder: &str, invalid: bool, access: fn(&mut Viewer) -> &mut TextEdit, submit: fn(&mut Viewer, &mut Tx), trailing: Option<El>) -> El {
    let input = text_input(edit, font_ui(13.0, 450.0))
        .key(key.to_string())
        .label(label.to_string())
        .single_line()
        .grow(1.0)
        .min_w(0.0)
        .color(p.ink)
        .placeholder(placeholder.to_string(), p.ink_subtle)
        .on_edit(access)
        .on_submit(submit);
    let mut field_box = row()
        .key(format!("{key}-box"))
        .w_full()
        .h(34.0)
        .px(10.0)
        .gap(8.0)
        .radius(7.0)
        .items_center()
        .fill(p.stage)
        .border(1.0, if invalid { p.danger } else { p.page_border })
        .focus_within_ring(1.5, 0.0, if invalid { p.danger } else { p.accent })
        .child(input);
    if let Some(t) = trailing {
        field_box = field_box.child(t);
    }
    col().min_w(0.0).gap(6.0).child(text(label.to_string()).font(font_ui(11.5, 500.0)).color(p.ink_dim).nowrap()).child(field_box)
}

fn reveal_toggle(p: &Palette, reveal: bool) -> El {
    let label = if reveal { "Nascondi" } else { "Mostra" };
    el().key("pw-reveal")
        .role("button")
        .label(format!("{label} password"))
        .h(22.0)
        .px(7.0)
        .radius(5.0)
        .center()
        .cursor(Cursor::Pointer)
        .hover_fill(p.surface_hover)
        .on_press_tx(|s: &mut Viewer, _| {
            let reveal = !s.pw.reveal;
            s.pw.set_reveal(reveal);
        })
        .child(text(label).font(font_ui(11.5, 500.0)).color(p.ink_dim).nowrap())
}

fn checkbox(p: &Palette, key: &str, label: &str, checked: bool, f: impl Fn(&mut Viewer, &mut Tx) + 'static) -> El {
    let mut mark = el().size(16.0, 16.0).radius(4.0).center().fill(if checked { p.accent } else { p.stage }).border(1.0, if checked { p.accent } else { p.page_border });
    if checked {
        mark = mark.child(text("\u{2713}").font(font_ui(11.0, 700.0)).color(hex("#FFFFFF")));
    }
    row()
        .key(key.to_string())
        .role("checkbox")
        .label(label.to_string())
        .checked(checked)
        .h(24.0)
        .gap(8.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .on_press_tx(f)
        .child(mark)
        .child(text(label.to_string()).font(font_ui(12.5, 450.0)).color(p.ink).nowrap())
}

fn banner(key: &str, message: String, color: Color) -> El {
    row()
        .key(key.to_string())
        .w_full()
        .px(11.0)
        .py(9.0)
        .gap(9.0)
        .radius(7.0)
        .items_center()
        .fill(color.alpha(0.10))
        .border(1.0, color.alpha(0.38))
        .child(el().size(6.0, 6.0).radius(3.0).fill(color))
        .child(text(message).font(font_ui(12.0, 500.0)).color(color).wrap().grow(1.0).min_w(0.0))
}

fn section_label(p: &Palette, label: &str) -> El {
    text(label.to_string()).font(font_ui(11.5, 500.0)).color(p.ink_dim).nowrap()
}

/// The dialog chrome: padlock tile, title and the file the dialog is about.
fn panel(p: &Palette, key: &str, title: &str, subtitle: &str, width: f32) -> El {
    let header = row()
        .key("pw-header")
        .w_full()
        .gap(12.0)
        .items_center()
        .child(el().size(36.0, 36.0).radius(9.0).center().fill(p.accent_ring).child(lock_icon(p.accent, 1.15)))
        .child(
            col().grow(1.0).min_w(0.0).gap(3.0).child(text(title.to_string()).font(font_ui(14.5, 600.0)).color(p.ink).nowrap()).child(text(subtitle.to_string()).key("pw-subtitle").font(font_ui(12.0, 450.0)).color(p.ink_dim).truncate()),
        );
    col()
        .key(key.to_string())
        .role("dialog")
        .label(title.to_string())
        .w(width)
        .padding(20.0)
        .gap(16.0)
        .radius(12.0)
        .fill(p.chrome)
        .border(1.0, p.page_border)
        .shadow(18.0, 48.0, Color::BLACK.alpha(0.55))
        .child(header)
}

fn unlock_dialog(s: &Viewer, p: &Palette, prompt: &Prompt) -> El {
    let mut dialog = panel(p, "pw-unlock", "Documento protetto", &prompt.name, 420.0)
        .child(text("Questo PDF è protetto da password. Inseriscila per aprirlo.").font(font_ui(12.5, 450.0)).color(p.ink_dim).wrap().w_full())
        .child(field(p, "pw-unlock-field", "Password", &s.pw.unlock, "Password del documento", prompt.wrong, unlock_edit, |s, _| s.submit_unlock(), Some(reveal_toggle(p, s.pw.reveal))).w_full());
    if prompt.wrong {
        dialog = dialog.child(banner("pw-unlock-error", "Password errata. Controlla maiuscole e minuscole e riprova.".into(), p.danger));
    }
    let footer = row()
        .key("pw-unlock-footer")
        .w_full()
        .gap(8.0)
        .items_center()
        .child(text("Invio per sbloccare  \u{00B7}  Esc per annullare").font(font_ui(11.0, 450.0)).color(p.ink_subtle).nowrap())
        .child(spacer())
        .child(button(p, "pw-unlock-cancel", "Annulla", false, true, |s, _| s.cancel_unlock()))
        .child(button(p, "pw-unlock-ok", if prompt.busy { "Verifica\u{2026}" } else { "Sblocca" }, true, !prompt.busy, |s, _| s.submit_unlock()));
    dialog.child(footer).modal_tx(false, |s: &mut Viewer, _| s.cancel_unlock())
}

fn algo_segment(p: &Palette, key: &str, algo: EncryptionAlgo, note: &str, active: bool) -> El {
    row()
        .key(key.to_string())
        .role("button")
        .label(format!("{} ({note})", algo.label()))
        .checked(active)
        .grow(1.0)
        .h(26.0)
        .gap(6.0)
        .radius(6.0)
        .center()
        .cursor(Cursor::Pointer)
        .fill(if active { p.surface_active } else { Color::TRANSPARENT })
        .hover_fill(if active { p.surface_active } else { p.surface_hover })
        .on_press_tx(move |s: &mut Viewer, _| {
            if let Some(f) = &mut s.pw.export {
                f.algo = algo;
            }
        })
        .child(text(algo.label()).font(font_ui(12.0, if active { 600.0 } else { 500.0 })).color(if active { p.ink } else { p.ink_dim }).nowrap())
        .child(text(note.to_string()).font(font_ui(11.0, 450.0)).color(p.ink_subtle).nowrap())
}

fn export_dialog(s: &Viewer, p: &Palette, form: &ExportForm) -> El {
    let busy = form.busy();
    let mismatch = !s.pw.confirm.text.is_empty() && s.pw.confirm.text != s.pw.user.text;
    let submit: fn(&mut Viewer, &mut Tx) = |s, _| s.start_export();

    let passwords = row()
        .key("pw-export-passwords")
        .w_full()
        .gap(12.0)
        .child(field(p, "pw-export-user", "Password utente", &s.pw.user, "Per aprire il documento", false, user_edit, submit, None).grow(1.0))
        .child(field(p, "pw-export-confirm", "Conferma password", &s.pw.confirm, "Ripeti la password", mismatch, confirm_edit, submit, None).grow(1.0));
    let owner = col()
        .w_full()
        .gap(6.0)
        .child(field(p, "pw-export-owner", "Password proprietario (facoltativa)", &s.pw.owner, "Per cambiare permessi e protezione", false, owner_edit, submit, None).w_full())
        .child(text("Se la lasci vuota ne viene generata una casuale: i permessi non potranno essere rimossi.").font(font_ui(11.0, 450.0)).color(p.ink_subtle).wrap().w_full());
    let reveal = checkbox(p, "pw-export-reveal", "Mostra le password", s.pw.reveal, |s, _| {
        let reveal = !s.pw.reveal;
        s.pw.set_reveal(reveal);
    });
    let algorithms = col().w_full().gap(6.0).child(section_label(p, "Algoritmo")).child(
        row()
            .key("pw-export-algo")
            .w_full()
            .h(32.0)
            .px(3.0)
            .gap(2.0)
            .radius(8.0)
            .items_center()
            .fill(p.stage)
            .border(1.0, p.hairline)
            .child(algo_segment(p, "pw-algo-256", EncryptionAlgo::Aes256, "consigliato", form.algo == EncryptionAlgo::Aes256))
            .child(algo_segment(p, "pw-algo-128", EncryptionAlgo::Aes128, "compatibilit\u{00E0}", form.algo == EncryptionAlgo::Aes128)),
    );
    let toggle = |pick: fn(&mut ExportForm) -> &mut bool| {
        move |s: &mut Viewer, _: &mut Tx| {
            if let Some(f) = &mut s.pw.export {
                let flag = pick(f);
                *flag = !*flag;
            }
        }
    };
    let permissions = col().w_full().gap(6.0).child(section_label(p, "Permessi")).child(
        row()
            .key("pw-export-perms")
            .w_full()
            .gap(18.0)
            .items_center()
            .child(checkbox(p, "pw-perm-print", "Consenti stampa", form.allow_print, toggle(|f| &mut f.allow_print)))
            .child(checkbox(p, "pw-perm-copy", "Consenti copia testo", form.allow_copy, toggle(|f| &mut f.allow_copy)))
            .child(checkbox(p, "pw-perm-modify", "Consenti modifiche", form.allow_modify, toggle(|f| &mut f.allow_modify))),
    );

    // The form is frozen while the Save dialog or the export is running.
    let mut body = col().key("pw-export-form").w_full().gap(14.0).child(passwords).child(owner).child(reveal).child(algorithms).child(permissions);
    if busy {
        body = body.opacity(0.55).inert();
    }

    let status = match (&form.status, form.invalid.as_deref()) {
        (_, Some(msg)) => Some(banner("pw-export-status", msg.to_string(), p.danger)),
        (ExportStatus::Idle, None) => None,
        (ExportStatus::Choosing, None) => Some(banner("pw-export-status", "Scegli dove salvare la copia protetta\u{2026}".into(), p.accent)),
        (ExportStatus::Working(name), None) => Some(banner("pw-export-status", format!("Esportazione in corso: {name}\u{2026}"), p.accent)),
        (ExportStatus::Done { name, bytes, algo }, None) => Some(banner("pw-export-status", format!("PDF protetto salvato: {name}  \u{00B7}  {}  \u{00B7}  {}", size_label(*bytes), algo.label()), p.good)),
        (ExportStatus::Failed(e), None) => Some(banner("pw-export-status", format!("Esportazione non riuscita: {e}"), p.danger)),
    };
    let done = matches!(form.status, ExportStatus::Done { .. });
    let footer = row()
        .key("pw-export-footer")
        .w_full()
        .gap(8.0)
        .items_center()
        .child(spacer())
        .child(button(p, "pw-export-cancel", if done { "Chiudi" } else { "Annulla" }, false, !busy, |s, _| s.close_protect()))
        .child(button(p, "pw-export-ok", if busy { "Esportazione\u{2026}" } else { "Esporta PDF protetto\u{2026}" }, true, !busy, |s, _| s.start_export()));

    let mut dialog = panel(p, "pw-export", "Proteggi con password", &form.name, 500.0).child(body);
    if let Some(status) = status {
        dialog = dialog.child(status);
    }
    dialog.child(footer).modal_tx(false, |s: &mut Viewer, _| s.close_protect())
}

fn size_label(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / 1048576.0).replace('.', ",")
    } else {
        format!("{:.0} KB", (bytes as f64 / 1024.0).max(1.0))
    }
}

/// The modal layer (scrim + dialog) drawn over the whole window, when a modal is open.
pub(super) fn overlay(s: &Viewer, p: &Palette) -> Option<El> {
    let dialog = match (s.pw.prompts.front(), &s.pw.export) {
        (Some(prompt), _) => unlock_dialog(s, p, prompt),
        (None, Some(form)) => export_dialog(s, p, form),
        (None, None) => return None,
    };
    Some(el().key("pw-scrim").absolute(0.0, 0.0).w_full().h_full().center().fill(Color::BLACK.alpha(0.52)).child(dialog))
}

// ============================================================================
// Headless scenes (`--snap out.png --scene password|proteggi`)
// ============================================================================

pub(super) fn scene_password(s: &mut Viewer) {
    s.open_bench_here(0);
    s.pw.prompts.clear();
    s.pw.prompts.push_back(Prompt { tab_id: s.tab().id, generation: s.tab().generation, path: "Contratto-riservato-2026.pdf".into(), name: "Contratto-riservato-2026.pdf".into(), wrong: true, busy: false });
    s.pw.unlock = TextEdit::new("segreta").secure();
}

pub(super) fn scene_protect(s: &mut Viewer) {
    s.open_bench_here(0);
    s.open_protect();
    s.pw.user = TextEdit::new("segreta-123").secure();
    s.pw.confirm = TextEdit::new("segreta-123").secure();
    if let Some(f) = &mut s.pw.export {
        f.allow_copy = false;
        f.status = ExportStatus::Done { name: "IT-Iron-Planter-WEB_protetto.pdf".into(), bytes: 9_489_959, algo: EncryptionAlgo::Aes256 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::document::OpenError;
    use crate::pdf::writer::fixtures::{sample_pdf, test_rng, PAGE1_TEXT};
    use crate::pdf::writer::write_encrypted;
    use crate::pdf::Pdf;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fast-pdf-ui-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_protected(dir: &std::path::Path, user: &str, owner: &str) -> String {
        let plain = Pdf::from_bytes(sample_pdf()).unwrap();
        let opts = EncryptOptions { user_password: user.into(), owner_password: owner.into(), permissions: PdfPermissions::default(), algorithm: EncryptionAlgo::Aes256 };
        let path = dir.join("riservato.pdf");
        std::fs::write(&path, write_encrypted(&plain.doc, &opts, &mut test_rng(42)).unwrap()).unwrap();
        path.to_string_lossy().to_string()
    }

    /// A test viewer with ephemeral stores and synchronous opens (never touches user profile).
    fn viewer() -> Viewer {
        super::super::init_test()
    }

    fn type_into(edit: &mut TextEdit, value: &str) {
        *edit = TextEdit::new(value).secure();
    }

    #[test]
    fn encrypted_document_prompts_until_the_password_is_right() {
        let dir = temp_dir("unlock");
        let path = write_protected(&dir, "apriti", "padrone");
        let mut v = viewer();

        v.open_path(&path);
        let prompt = v.pw.prompts.front().expect("the prompt opens by itself");
        assert_eq!((prompt.name.as_str(), prompt.wrong, prompt.busy), ("riservato.pdf", false, false));
        assert!(v.tab().error.is_none() && v.tab().loading.is_none(), "a locked document is not an error");
        assert!(v.pw.is_open());

        type_into(&mut v.pw.unlock, "sbagliata");
        v.submit_unlock();
        let prompt = v.pw.prompts.front().expect("still asking");
        assert!(prompt.wrong && !prompt.busy, "the inline error is shown");
        assert!(v.pw.unlock.text.is_empty(), "the rejected password is cleared");

        type_into(&mut v.pw.unlock, "apriti");
        v.submit_unlock();
        assert!(v.pw.prompts.is_empty() && !v.pw.is_open(), "the prompt closes once unlocked");
        let doc = v.tab().doc.as_ref().expect("document installed");
        assert_eq!((doc.path.as_str(), doc.page_count()), (path.as_str(), 2));
        assert!(doc.pdf.display_list(0, true).text.contains(PAGE1_TEXT));
        assert!(v.pw.unlock.text.is_empty(), "the password does not linger in the UI state");

        // Close the tab and reopen: cancelling leaves an empty tab, and the owner password unlocks too.
        v.close_tab(v.tabs.active_index());
        v.open_path(&path);
        v.cancel_unlock();
        assert!(v.pw.prompts.is_empty() && v.tab().error.is_none());
        v.open_path(&path);
        type_into(&mut v.pw.unlock, "padrone");
        v.submit_unlock();
        assert!(v.pw.prompts.is_empty() && v.tab().doc.as_ref().unwrap().pdf.doc.encryption().unwrap().owner_authenticated);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queued_prompts_survive_plain_opens_and_multiple_locked_files() {
        let dir = temp_dir("queue");
        let locked_a = {
            let plain = Pdf::from_bytes(sample_pdf()).unwrap();
            let opts = EncryptOptions { user_password: "uno".into(), owner_password: "o1".into(), permissions: PdfPermissions::default(), algorithm: EncryptionAlgo::Aes256 };
            let p = dir.join("uno.pdf");
            std::fs::write(&p, write_encrypted(&plain.doc, &opts, &mut test_rng(1)).unwrap()).unwrap();
            p.to_string_lossy().to_string()
        };
        let locked_b = {
            let plain = Pdf::from_bytes(sample_pdf()).unwrap();
            let opts = EncryptOptions { user_password: "due".into(), owner_password: "o2".into(), permissions: PdfPermissions::default(), algorithm: EncryptionAlgo::Aes256 };
            let p = dir.join("due.pdf");
            std::fs::write(&p, write_encrypted(&plain.doc, &opts, &mut test_rng(2)).unwrap()).unwrap();
            p.to_string_lossy().to_string()
        };
        let plain_path = dir.join("libero.pdf");
        std::fs::write(&plain_path, sample_pdf()).unwrap();
        let plain_str = plain_path.to_string_lossy().to_string();

        let mut v = viewer();
        v.open_paths(&[locked_a.clone(), plain_str.clone(), locked_b.clone()]);
        // The plain PDF opened in the background without dismissing locked_a's prompt,
        // and locked_b was queued behind locked_a without overwriting it.
        assert_eq!(v.pw.prompts.len(), 2);
        assert_eq!(v.pw.prompts.front().unwrap().name, "uno.pdf");
        assert!(v.tabs.find_path(&plain_str).and_then(|i| v.tabs.iter().nth(i)).and_then(|t| t.doc.as_ref()).is_some());

        type_into(&mut v.pw.unlock, "uno");
        v.submit_unlock();
        assert_eq!(v.pw.prompts.len(), 1);
        assert_eq!(v.pw.prompts.front().unwrap().name, "due.pdf");

        type_into(&mut v.pw.unlock, "due");
        v.submit_unlock();
        assert!(v.pw.prompts.is_empty());
        assert!(v.tabs.find_path(&locked_a).and_then(|i| v.tabs.iter().nth(i)).and_then(|t| t.doc.as_ref()).is_some());
        assert!(v.tabs.find_path(&locked_b).and_then(|i| v.tabs.iter().nth(i)).and_then(|t| t.doc.as_ref()).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_only_protection_and_plain_errors_never_prompt() {
        let dir = temp_dir("noprompt");
        let path = write_protected(&dir, "", "padrone");
        let mut v = viewer();
        v.open_path(&path);
        assert!(v.pw.prompts.is_empty(), "an empty user password unlocks transparently");
        assert_eq!(v.tab().doc.as_ref().map(|d| d.page_count()), Some(2));

        let missing = dir.join("non-esiste.pdf").to_string_lossy().to_string();
        v.open_path(&missing);
        assert!(v.pw.prompts.is_empty() && v.tab().error.is_some(), "other failures are plain errors");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_for_export(v: &mut Viewer) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while v.pw.export.as_ref().is_some_and(|f| f.busy()) && std::time::Instant::now() < deadline {
            v.poll_password();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[test]
    fn protect_dialog_validates_and_exports_off_the_ui_thread() {
        let dir = temp_dir("export");
        let source = dir.join("Relazione.pdf");
        std::fs::write(&source, sample_pdf()).unwrap();
        let mut v = viewer();
        v.open_path(&source.to_string_lossy());
        assert!(v.pw.export.is_none());
        v.open_protect();
        assert!(v.pw.is_open());
        assert_eq!(v.pw.export.as_ref().unwrap().name, "Relazione.pdf");

        // Nothing typed, then a confirmation that does not match: no export starts.
        let out = dir.join("out.pdf").to_string_lossy().to_string();
        let never = |_: Option<&str>, _: &str| -> Option<String> { panic!("the Save dialog must not open for an invalid form") };
        v.export_with(never);
        assert!(v.pw.export.as_ref().unwrap().invalid.is_some());
        type_into(&mut v.pw.user, "segreta");
        type_into(&mut v.pw.confirm, "segreto");
        v.export_with(never);
        let form = v.pw.export.as_ref().unwrap();
        assert_eq!(form.invalid.as_deref(), Some("Le due password utente non coincidono."));
        assert!(matches!(form.status, ExportStatus::Idle));

        // R5/R12: invalid passwords (non-PDFDocEncoding for AES-128, soft-hyphen-only for AES-256)
        // are rejected before the Save dialog opens.
        type_into(&mut v.pw.user, "\u{00AD}");
        type_into(&mut v.pw.confirm, "\u{00AD}");
        v.export_with(never);
        assert!(v.pw.export.as_ref().unwrap().invalid.is_some());
        if let Some(f) = &mut v.pw.export {
            f.algo = EncryptionAlgo::Aes128;
        }
        type_into(&mut v.pw.user, "\u{6771}\u{4EAC}");
        type_into(&mut v.pw.confirm, "\u{6771}\u{4EAC}");
        v.export_with(never);
        assert!(v.pw.export.as_ref().unwrap().invalid.is_some());
        if let Some(f) = &mut v.pw.export {
            f.algo = EncryptionAlgo::Aes256;
        }
        type_into(&mut v.pw.user, "segreta");

        // Cancelling the Save dialog returns to the idle form.
        type_into(&mut v.pw.confirm, "segreta");
        v.export_with(|_, _| None);
        assert!(v.pw.export.as_ref().unwrap().busy(), "the form is frozen while the dialog is open");
        v.close_protect();
        assert!(v.pw.export.is_some(), "a busy dialog cannot be dismissed");
        wait_for_export(&mut v);
        assert!(matches!(v.pw.export.as_ref().unwrap().status, ExportStatus::Idle));

        // A real export: default name, chosen options, clear final status.
        if let Some(f) = &mut v.pw.export {
            f.algo = EncryptionAlgo::Aes128;
            f.allow_copy = false;
        }
        let (dest, expected_dir) = (out.clone(), dir.to_string_lossy().to_string());
        v.export_with(move |initial_dir, default_name| {
            assert_eq!(default_name, "Relazione_protetto.pdf");
            assert_eq!(initial_dir, Some(expected_dir.as_str()));
            Some(dest)
        });
        wait_for_export(&mut v);
        match &v.pw.export.as_ref().unwrap().status {
            ExportStatus::Done { name, bytes, algo } => {
                assert_eq!((name.as_str(), *algo), ("out.pdf", EncryptionAlgo::Aes128));
                assert_eq!(*bytes, std::fs::metadata(&out).unwrap().len());
            }
            _ => panic!("the export did not complete"),
        }
        assert!(matches!(Pdf::open_with_password(&out, None), Err(OpenError::PasswordRequired)));
        let exported = Pdf::open_with_password(&out, Some("segreta")).unwrap();
        let h = exported.doc.encryption().unwrap();
        assert_eq!(h.describe(), "AES-128 (V4 R4)");
        assert_eq!(PdfPermissions::from_flags(h.permissions), PdfPermissions { allow_print: true, allow_copy: false, allow_modify: true, allow_annotations: true });
        assert!(exported.display_list(0, true).text.contains(PAGE1_TEXT));

        // A failing destination is reported, and closing wipes the typed passwords.
        let bad = dir.join("cartella-mancante").join("x.pdf").to_string_lossy().to_string();
        v.export_with(move |_, _| Some(bad));
        wait_for_export(&mut v);
        assert!(matches!(v.pw.export.as_ref().unwrap().status, ExportStatus::Failed(_)));
        v.close_protect();
        assert!(v.pw.export.is_none() && v.pw.user.text.is_empty() && v.pw.confirm.text.is_empty() && !v.pw.is_open());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paused_locked_tab_is_reserved_and_protect_exports_its_captured_doc() {
        let dir = temp_dir("reserve-and-bind");
        let plain_a = dir.join("doc-a.pdf");
        std::fs::write(&plain_a, sample_pdf()).unwrap();
        let plain_b = crate::tests::tiny_pdf_file("protect-bind-b", 3);
        let locked_a = {
            let p = Pdf::from_bytes(sample_pdf()).unwrap();
            let opts = EncryptOptions { user_password: "aaa".into(), owner_password: "o".into(), permissions: PdfPermissions::default(), algorithm: EncryptionAlgo::Aes256 };
            let out = dir.join("lock-a.pdf");
            std::fs::write(&out, write_encrypted(&p.doc, &opts, &mut test_rng(11)).unwrap()).unwrap();
            out.to_string_lossy().to_string()
        };
        let locked_b = {
            let p = Pdf::from_bytes(sample_pdf()).unwrap();
            let opts = EncryptOptions { user_password: "bbb".into(), owner_password: "o".into(), permissions: PdfPermissions::default(), algorithm: EncryptionAlgo::Aes256 };
            let out = dir.join("lock-b.pdf");
            std::fs::write(&out, write_encrypted(&p.doc, &opts, &mut test_rng(12)).unwrap()).unwrap();
            out.to_string_lossy().to_string()
        };

        // R1: opening locked_a pauses its tab; opening locked_b afterwards must allocate a
        // separate tab rather than reusing locked_a's paused slot.
        let mut v = viewer();
        v.open_path(&locked_a);
        let tab_a = v.pw.prompts.front().unwrap().tab_id;
        assert!(!v.tabs.get(tab_a).unwrap().is_blank(), "paused locked tab is reserved");
        v.open_path(&locked_b);
        assert_eq!(v.pw.prompts.len(), 2);
        assert_ne!(v.pw.prompts[0].tab_id, v.pw.prompts[1].tab_id, "second locked PDF got its own tab");
        type_into(&mut v.pw.unlock, "aaa");
        v.submit_unlock();
        assert_eq!(v.pw.prompts.len(), 1);
        assert_eq!(v.pw.prompts[0].name, "lock-b.pdf");
        type_into(&mut v.pw.unlock, "bbb");
        v.submit_unlock();
        assert!(v.pw.prompts.is_empty());

        // R15: Protect dialog bound to doc-a exports doc-a even if doc-b opens and takes focus.
        let mut v2 = viewer();
        v2.open_path(&plain_a.to_string_lossy());
        v2.open_protect();
        assert_eq!(v2.pw.export.as_ref().unwrap().name, "doc-a.pdf");
        v2.open_path(&plain_b);
        assert_eq!(v2.tab().doc.as_ref().unwrap().page_count(), 3, "focus moved to 3-page doc-b");
        type_into(&mut v2.pw.user, "chiave");
        type_into(&mut v2.pw.confirm, "chiave");
        let out = dir.join("bound.pdf").to_string_lossy().to_string();
        let dest = out.clone();
        v2.export_with(move |_, _| Some(dest));
        wait_for_export(&mut v2);
        let exported = Pdf::open_with_password(&out, Some("chiave")).unwrap();
        assert_eq!(exported.page_count(), 2, "exported captured 2-page doc-a, not focused 3-page doc-b");
        assert!(exported.display_list(0, true).text.contains(PAGE1_TEXT));

        // R16: explicitly reloading a locked tab (e.g. after signed Save As overwrites its path
        // with an unencrypted PDF) retires its obsolete prompt while preserving prompts for other tabs.
        let mut v3 = viewer();
        v3.open_path(&locked_a);
        v3.open_path(&locked_b);
        assert_eq!(v3.pw.prompts.len(), 2);
        std::fs::write(&locked_a, sample_pdf()).unwrap();
        v3.reload_signed_output(999, 999, &locked_a);
        assert_eq!(v3.pw.prompts.len(), 1, "obsolete prompt for overwritten locked_a retired");
        assert_eq!(v3.pw.prompts[0].name, "lock-b.pdf", "prompt for other locked tab preserved");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
