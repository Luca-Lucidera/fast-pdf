//! Native cross-platform PDF viewer UI built on GPUI (Zed's GPU-accelerated framework).
//!
//! Consumer-first Atelier Paper design:
//! - Integrated titlebar + tab strip with native platform window controls
//! - Quiet, intuitive Italian toolbar focused on reading, navigation, zoom, signing, protection,
//!   and split view
//! - Continuous 512px GPU-tiled rendering with zero scroll-sync lag
//! - All developer diagnostics (FPS, tile timings, cache/RAM, worker queue, benchmarks) strictly
//!   isolated in a toggleable floating overlay (`F12` / `Ctrl+Shift+D`)

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use gpui::{
    App, Application, Bounds, Context, CursorStyle, Decorations, Entity, ExternalPaths,
    FocusHandle, Focusable, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PathPromptOptions, Pixels, Render, SharedString, TitlebarOptions, Window,
    WindowAppearance, WindowBounds, WindowControlArea, WindowOptions, div, point, prelude::*, px,
    rgb, rgba, size,
};

use crate::cli;
use crate::engine::{DocState, Engine, JobKey, Msg, Waker};
use crate::gfx;
use crate::pdf::document::OpenError;
use crate::single_instance::{self, AcquireOutcome};
use crate::split::{self, DIVIDER, PANE_HEADER_H, SplitLayout, SplitView};
use crate::sys;
use crate::tab::{Discarded, DocTab, Fit, Opening, Pane, TabSet};
use crate::updater::{self, PollOutcome, UpdateStatus, Updater};

mod diagnostics;
mod home;
mod icons;
mod overlays;
mod password;
mod sidebar;
mod sign;
mod text_input;
pub(crate) mod text_select;
mod theme;
mod viewport;

use overlays::{ConfirmKind, OverlayState, Popover, ToastAction, ToastTone};
use text_input::{InputEvent, TextInput};
use theme::{ActiveTheme, FONT_UI, SIDEBAR_W, TITLEBAR_H, TOOLBAR_H, Theme, ThemeMode, icon, tooltip};

const APP_TITLE: &str = "fpdf";
pub const BENCH_LABELS: [&str; 4] = ["Iron Planter", "Domino", "Complementi", "OndaDomino"];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DragMode {
    None,
    Pan {
        pane: usize,
        start_mouse: (f32, f32),
        start_scroll: (f32, f32),
    },
    ScrollbarV {
        pane: usize,
        start_mouse_y: f32,
        start_sy: f32,
    },
    ThumbScrollbar {
        start_mouse_y: f32,
        start_ty: f32,
    },
    SplitDivider {
        start_mouse: (f32, f32),
    },
    SnapTab {
        tab_id: u64,
        start_mouse: (f32, f32),
    },
    SignMove {
        id: u64,
        start_mouse: (f32, f32),
        start_pt: (f32, f32),
    },
    SignResize {
        id: u64,
        start_mouse: (f32, f32),
        start_w: f32,
    },
    SignPadDraw,
    SelectText {
        pane: usize,
        tab_id: u64,
    },
}

#[derive(Clone, Default)]
struct LaunchConfig {
    pdfs: Vec<String>,
    snap_out: Option<String>,
    scene: Option<String>,
    size: (f32, f32),
}

impl LaunchConfig {
    fn from_args_slice(args: &[String]) -> Self {
        let mut cfg = LaunchConfig {
            pdfs: Vec::new(),
            snap_out: None,
            scene: None,
            size: (1440.0, 900.0),
        };
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--snap" && i + 1 < args.len() {
                cfg.snap_out = Some(args[i + 1].clone());
                i += 2;
            } else if let Some(v) = a.strip_prefix("--snap=") {
                cfg.snap_out = Some(v.to_string());
                i += 1;
            } else if a == "--scene" && i + 1 < args.len() {
                cfg.scene = Some(args[i + 1].clone());
                i += 2;
            } else if let Some(v) = a.strip_prefix("--scene=") {
                cfg.scene = Some(v.to_string());
                i += 1;
            } else if a == "--size" && i + 1 < args.len() {
                if let Some((w, h)) = args[i + 1].split_once('x') {
                    if let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>()) {
                        cfg.size = (w.clamp(860.0, 3840.0), h.clamp(520.0, 2160.0));
                    }
                }
                i += 2;
            } else if a == "--settle" {
                i += 1;
            } else if !a.starts_with("--") {
                let candidate = single_instance::decode_file_url(a).unwrap_or_else(|| a.to_string());
                if candidate.to_ascii_lowercase().ends_with(".pdf") {
                    cfg.pdfs.push(candidate);
                }
                i += 1;
            } else {
                i += 1;
            }
        }
        cfg
    }
}

#[derive(Default)]
struct ExternalOpenState {
    paths: Vec<String>,
    activate: bool,
    waker: Option<Waker>,
}

#[derive(Clone, Default)]
struct ExternalOpenQueue(Arc<Mutex<ExternalOpenState>>);

impl ExternalOpenQueue {
    fn new() -> Self {
        Self::default()
    }

    fn push(&self, paths: Vec<String>, activate: bool) {
        let waker = if let Ok(mut q) = self.0.lock() {
            q.paths.extend(paths);
            q.activate |= activate;
            q.waker.clone()
        } else {
            None
        };
        if let Some(w) = waker {
            w();
        }
    }

    fn attach_waker_and_take_initial(&self, waker: Option<Waker>) -> Vec<String> {
        if let Ok(mut q) = self.0.lock() {
            q.waker = waker;
            q.activate = false;
            std::mem::take(&mut q.paths)
        } else {
            Vec::new()
        }
    }

    fn take(&self) -> (Vec<String>, bool) {
        if let Ok(mut q) = self.0.lock() {
            (std::mem::take(&mut q.paths), std::mem::take(&mut q.activate))
        } else {
            (Vec::new(), false)
        }
    }
}

pub struct Viewer {
    focus_handle: FocusHandle,
    pub engine: Engine,
    pub waker: Option<Waker>,
    _wake_signal: Arc<(Mutex<bool>, Condvar)>,
    sync: bool,
    pub tabs: TabSet,
    pub split: SplitView,
    pub dpr: f32,
    pub sidebar: bool,
    pub theme_mode: ThemeMode,
    pub thumbs_y: f32,
    pub workspace_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub pane_bounds: [Rc<Cell<Bounds<Pixels>>>; 2],
    pub sidebar_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub drag_mode: DragMode,
    page_input: Entity<TextInput>,
    page_input_synced: String,
    dialog: Option<mpsc::Receiver<Vec<String>>>,
    dialog_here: bool,
    open_urls: ExternalOpenQueue,
    pub bench: Vec<String>,
    window_title: String,
    started_at: Instant,
    pub diag: diagnostics::DiagnosticsState,
    pub pw: password::PasswordUi,
    pub sign: sign::SignState,
    pub text_sel: text_select::TextSelectState,
    pub home: home::Home,
    pub overlays: OverlayState,
    pub updater: Updater,
}

impl Viewer {
    fn new(cfg: LaunchConfig, open_urls: ExternalOpenQueue, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ephemeral = cfg.snap_out.is_some() || cfg.scene.is_some();
        let sync = false;
        let threads = Engine::default_threads();
        let wake_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let sig_for_waker = wake_signal.clone();
        let waker: Waker = Arc::new(move || {
            let (lock, cv) = &*sig_for_waker;
            if let Ok(mut flag) = lock.lock() {
                *flag = true;
                cv.notify_one();
            }
        });

        let engine = Engine::new(threads);
        engine.set_waker(waker.clone());

        let tabs = TabSet::new();
        let init_vw = (cfg.size.0 - SIDEBAR_W).max(400.0);
        let init_vh = (cfg.size.1 - TITLEBAR_H - TOOLBAR_H).max(300.0);
        let split = SplitView::new(tabs.active().id, init_vw, init_vh);

        let page_input = cx.new(|cx| {
            let mut inp = TextInput::new(cx, "1")
                .with_value("1")
                .numeric()
                .centered()
                .select_all_on_click()
                .font_size(12.5);
            inp.hook_blur(window, cx);
            inp
        });
        let search_input = cx.new(|cx| TextInput::new(cx, "Cerca nei recenti\u{2026}").font_size(12.5));
        let doc_search_input = cx.new(|cx| TextInput::new(cx, "Cerca nel documento\u{2026}").font_size(12.5));
        let sign_name_input = cx.new(|cx| TextInput::new(cx, "Nome e cognome").max_len(60).font_size(14.0));
        let pw_unlock_input = cx.new(|cx| TextInput::new(cx, "Password del documento").secure().font_size(13.0));
        let pw_user_input = cx.new(|cx| TextInput::new(cx, "Per aprire il PDF").secure().font_size(13.0));
        let pw_confirm_input = cx.new(|cx| TextInput::new(cx, "Ripeti la password").secure().font_size(13.0));
        let pw_owner_input = cx.new(|cx| TextInput::new(cx, "Per modificare i permessi").secure().font_size(13.0));

        // Subscribe to TextInput events
        cx.subscribe_in(&page_input, window, |this, _ent, ev: &InputEvent, window, cx| match ev {
            InputEvent::Submitted(val) => {
                let n = this.tab().page_count();
                let trimmed = val.trim();
                match trimmed.parse::<usize>() {
                    Ok(p) if n > 0 && p >= 1 && p <= n => {
                        this.overlays.page_error_until = None;
                        this.goto_page(p - 1, window, cx);
                    }
                    _ if n > 0 => {
                        this.overlays.page_error_until = Some(Instant::now() + Duration::from_millis(1800));
                        this.overlays.notify_toast(
                            format!("Inserisci un numero di pagina tra 1 e {n}."),
                            ToastTone::Warning,
                            None,
                            None,
                        );
                    }
                    _ => {}
                }
                this.force_sync_page_input(cx);
                this.focus_root(window);
                cx.notify();
            }
            InputEvent::Escaped => {
                this.force_sync_page_input(cx);
                this.focus_root(window);
                cx.notify();
            }
            InputEvent::Blurred => {
                this.force_sync_page_input(cx);
                cx.notify();
            }
            InputEvent::Changed | InputEvent::Tab(_) => {}
        })
        .detach();

        cx.subscribe_in(&search_input, window, |this, _ent, ev: &InputEvent, window, cx| match ev {
            InputEvent::Changed => cx.notify(),
            InputEvent::Escaped => {
                this.home.search_input.update(cx, |inp, cx| inp.clear(cx));
                this.focus_root(window);
                cx.notify();
            }
            InputEvent::Submitted(_) | InputEvent::Blurred | InputEvent::Tab(_) => {}
        })
        .detach();

        cx.subscribe_in(&doc_search_input, window, |this, _ent, ev: &InputEvent, window, cx| match ev {
            InputEvent::Changed => overlays::on_doc_search_changed(this, window, cx),
            InputEvent::Submitted(_) => overlays::step_doc_search(this, 1, window, cx),
            InputEvent::Escaped => overlays::close_doc_search(this, window, cx),
            InputEvent::Blurred | InputEvent::Tab(_) => {}
        })
        .detach();

        cx.subscribe(&sign_name_input, |this, _ent, ev: &InputEvent, cx| match ev {
            InputEvent::Changed => {
                sign::refresh_creator_typed(this, cx);
                cx.notify();
            }
            InputEvent::Escaped => {
                sign::request_close_creator(this, cx);
                cx.notify();
            }
            InputEvent::Submitted(_) | InputEvent::Blurred | InputEvent::Tab(_) => {}
        })
        .detach();

        cx.subscribe_in(&pw_unlock_input, window, |this, _ent, ev: &InputEvent, window, cx| match ev {
            InputEvent::Submitted(_) => password::submit_unlock(this, window, cx),
            InputEvent::Escaped => password::cancel_unlock(this, window, cx),
            InputEvent::Changed => cx.notify(),
            InputEvent::Blurred | InputEvent::Tab(_) => {}
        })
        .detach();

        for (field_idx, inp) in [&pw_user_input, &pw_confirm_input, &pw_owner_input].into_iter().enumerate() {
            cx.subscribe_in(inp, window, move |this, _ent, ev: &InputEvent, window, cx| match ev {
                InputEvent::Submitted(_) => password::start_export(this, cx),
                InputEvent::Escaped => password::close_protect(this, cx),
                InputEvent::Tab(shift) => password::cycle_protect_field(this, field_idx, *shift, window, cx),
                InputEvent::Changed => cx.notify(),
                InputEvent::Blurred => {}
            })
            .detach();
        }

        let home_state = home::Home::new(ephemeral, search_input);
        let init_theme = if ephemeral {
            ThemeMode::Light
        } else {
            match home_state.store.state().theme.as_deref() {
                Some("dark") => ThemeMode::Dark,
                Some("light") => ThemeMode::Light,
                _ => {
                    if matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark) {
                        ThemeMode::Dark
                    } else {
                        ThemeMode::Light
                    }
                }
            }
        };
        let init_sidebar = if ephemeral {
            true
        } else {
            home_state.store.state().sidebar.unwrap_or(true)
        };
        cx.set_global(ActiveTheme(init_theme));

        let mut v = Viewer {
            focus_handle: cx.focus_handle(),
            engine,
            waker: Some(waker),
            _wake_signal: wake_signal.clone(),
            sync,
            tabs,
            split,
            dpr: window.scale_factor(),
            sidebar: init_sidebar,
            theme_mode: init_theme,
            thumbs_y: 0.0,
            workspace_bounds: Rc::new(Cell::new(Bounds::default())),
            pane_bounds: [
                Rc::new(Cell::new(Bounds::default())),
                Rc::new(Cell::new(Bounds::default())),
            ],
            sidebar_bounds: Rc::new(Cell::new(Bounds::default())),
            drag_mode: DragMode::None,
            page_input,
            page_input_synced: "1".into(),
            dialog: None,
            dialog_here: false,
            open_urls: open_urls.clone(),
            bench: cli::bench_paths(),
            window_title: APP_TITLE.into(),
            started_at: Instant::now(),
            diag: diagnostics::DiagnosticsState::default(),
            pw: password::PasswordUi::new(pw_unlock_input, pw_user_input, pw_confirm_input, pw_owner_input),
            sign: sign::SignState::new(ephemeral, sign_name_input),
            text_sel: text_select::TextSelectState::default(),
            home: home_state,
            overlays: OverlayState::new(doc_search_input),
            updater: Updater::new(),
        };

        // Intercept window close if there are unsaved placed signatures.
        let weak_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_window, app| {
            let Some(entity) = weak_close.upgrade() else { return true };
            entity.update(app, |this, cx| this.can_close_window(cx))
        });

        cx.observe_window_bounds(window, |this, window, cx| {
            this.sync_after_view_change(window, cx);
        })
        .detach();

        // Start reactive engine wakeup task (zero CPU at idle; instant wake on tile/preview/dialog).
        let sig_task = wake_signal.clone();
        cx.spawn_in(window, async move |this, cx| loop {
            let sig = sig_task.clone();
            cx.background_spawn(async move {
                let (lock, cv) = &*sig;
                if let Ok(mut flag) = lock.lock() {
                    if !*flag {
                        let _ = cv.wait_timeout(flag, Duration::from_millis(250));
                        if let Ok(mut f2) = lock.lock() {
                            *f2 = false;
                        }
                    } else {
                        *flag = false;
                    }
                }
            })
            .await;

            let alive = this.update_in(cx, |viewer, window, cx| {
                viewer.poll_async(window, cx);
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();

        // Connect platform open-URL / single-instance IPC queue and drain any files queued at launch.
        let mut initial_pdfs = cfg.pdfs.clone();
        initial_pdfs.extend(open_urls.attach_waker_and_take_initial(v.waker.clone()));

        // Non-blocking startup update check against GitHub Releases (never runs in ephemeral/snap mode).
        if !ephemeral {
            v.updater.start_check(v.waker.clone());
        }

        // Initialize requested scene or command-line/OS-opened files or Home/Onboarding
        if let Some(scene) = cfg.scene.clone() {
            v.apply_scene(&scene, &initial_pdfs, window, cx);
        } else if !initial_pdfs.is_empty() {
            v.open_paths(&initial_pdfs, window, cx);
        } else {
            home::launch(&mut v);
        }

        // If `--snap <out.png>` was passed, settle rendering and capture the rendered GPUI window.
        if let Some(out_path) = cfg.snap_out {
            cx.spawn_in(window, async move |this, cx| {
                let deadline = Instant::now() + Duration::from_secs(12);
                // Give layout + async tile worker pool time to render every visible tile.
                loop {
                    gpui::Timer::after(Duration::from_millis(80)).await;
                    let settled = this
                        .update_in(cx, |viewer, window, cx| {
                            viewer.poll_async(window, cx);
                            viewer.refresh();
                            cx.notify();
                            let (q, r) = viewer.engine.load();
                            let loading = viewer.tabs.iter().any(|t| t.loading.is_some());
                            let missing = viewer.split.shown().into_iter().any(|id| {
                                viewer.tabs.get(id).is_some_and(|t| t.doc.is_some() && t.missing_visible > 0)
                            });
                            !loading && q == 0 && r == 0 && !missing
                        })
                        .unwrap_or(true);
                    if settled || Instant::now() >= deadline {
                        break;
                    }
                }
                // Let two extra GPU frames present cleanly before capturing.
                gpui::Timer::after(Duration::from_millis(220)).await;
                let _ = this.update_in(cx, |_viewer, window, cx| {
                    if let Some((w, h, rgba)) = sys::capture_own_window_rgba() {
                        if let Err(e) = crate::png::write(&out_path, w, h, &rgba) {
                            eprintln!("snap write failed: {e}");
                        }
                    } else {
                        eprintln!("snap capture failed");
                    }
                    window.remove_window();
                    cx.quit();
                });
            })
            .detach();
        }

        window.focus(&v.focus_handle);
        v
    }

    fn can_close_window(&mut self, cx: &mut Context<Self>) -> bool {
        if self.overlays.allow_close_once {
            return true;
        }
        let (total_count, docs_count) = self.sign.total_unsaved(&self.tabs);
        if total_count > 0 {
            self.overlays.confirm = Some(ConfirmKind::CloseWindowUnsaved { total_count, docs_count });
            cx.notify();
            return false;
        }
        true
    }

    fn now_secs(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    pub fn focus_root(&self, window: &mut Window) {
        window.focus(&self.focus_handle);
    }

    pub fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        self.theme_mode = self.theme_mode.toggle();
        cx.set_global(ActiveTheme(self.theme_mode));
        self.home.store.set_theme(match self.theme_mode {
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        });
        cx.notify();
    }

    pub fn pane_at(&self, p: usize) -> Pane {
        let slot = &self.split.panes[p.min(1)];
        let sb_h = f32::from(self.sidebar_bounds.get().size.height);
        Pane {
            vw: slot.vw,
            vh: slot.vh,
            dpr: self.dpr,
            now: self.now_secs(),
            sidebar: self.sidebar && p == self.split.focused,
            thumbs_y: self.thumbs_y,
            thumbs_h: if sb_h > 50.0 { sb_h } else { slot.vh },
        }
    }

    pub fn pane(&self) -> Pane {
        self.pane_at(self.split.focused)
    }

    pub fn tab(&self) -> &DocTab {
        self.tabs.active()
    }

    fn discard(&self, garbage: Discarded) {
        let _ = std::thread::Builder::new().name("pdf-drop".into()).spawn(move || drop(garbage));
    }

    fn sync_page_input(&mut self, cx: &mut Context<Self>) {
        let desired = (self.tab().current + 1).to_string();
        if desired != self.page_input_synced {
            self.page_input_synced = desired.clone();
            self.page_input.update(cx, |inp, cx| inp.set_text(desired, cx));
        }
    }

    pub fn force_sync_page_input(&mut self, cx: &mut Context<Self>) {
        let desired = (self.tab().current + 1).to_string();
        self.page_input_synced = desired.clone();
        self.page_input.update(cx, |inp, cx| inp.set_text(desired, cx));
    }

    fn start_open(&mut self, opening: Opening, path: &str, password: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Opening::Load { generation, .. } = opening else {
            return;
        };
        if self.sync {
            let result = DocState::open_with_password(path, password.as_deref(), generation).map(Arc::new);
            self.finish_open(generation, result, window, cx);
        } else {
            self.engine.open_with_password(path.to_string(), password, generation);
        }
    }

    pub fn unlock_tab_with(
        &mut self,
        tab_id: u64,
        path: &str,
        password: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opening = if let Some(opening) = self.tabs.reload_tab(tab_id, path) {
            opening
        } else {
            let opening = self.tabs.open_in_active(path, self.thumbs_y);
            self.split.reconcile(&mut self.tabs, self.thumbs_y);
            opening
        };
        if let Opening::Load { generation, .. } = opening {
            self.pw.set_prompt_generation(tab_id, path, generation);
        }
        self.start_open(opening, path, Some(password), window, cx);
    }

    pub fn open_in_new_tab(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        home::show_document(self);
        self.overlays.popover = None;
        let opening = self.tabs.open(path, true, self.thumbs_y);
        self.split.reconcile(&mut self.tabs, self.thumbs_y);
        self.start_open(opening, path, None, window, cx);
        self.sync_after_view_change(window, cx);
    }

    pub fn open_signed_copy(
        &mut self,
        origin_tab: u64,
        origin_gen: u64,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let same_as_origin = self
            .tabs
            .get(origin_tab)
            .filter(|t| t.generation == origin_gen)
            .and_then(|t| t.path.as_deref())
            .is_some_and(|p| crate::tab::path_key(p) == crate::tab::path_key(path));

        if same_as_origin {
            if let Some(Opening::Load { generation, .. }) = self.tabs.reload_tab(origin_tab, path) {
                self.engine.open_with_password(path.to_string(), None, generation);
            }
        } else if let Some(idx) = self.tabs.find_path(path) {
            if let Some(tid) = self.tabs.iter().nth(idx).map(|t| t.id) {
                self.switch_tab(idx, window, cx);
                if let Some(Opening::Load { generation, .. }) = self.tabs.reload_tab(tid, path) {
                    self.engine.open_with_password(path.to_string(), None, generation);
                }
            }
        } else {
            self.open_in_new_tab(path, window, cx);
        }
    }

    fn try_apply_update(&mut self, tag: String, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let (total_count, docs_count) = self.sign.total_unsaved(&self.tabs);
        let creator_dirty = self.sign.creator_has_unsaved(cx);
        if total_count > 0 || creator_dirty {
            self.overlays.confirm = Some(ConfirmKind::InstallUpdateUnsaved {
                tag,
                total_count,
                docs_count,
                creator_dirty,
            });
            return true;
        }
        self.finish_apply_update(window, cx);
        false
    }

    pub fn trigger_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.updater.status {
            UpdateStatus::Available(_) | UpdateStatus::Failed { .. } => {
                if self.updater.start_download(self.waker.clone()) {
                    cx.notify();
                }
            }
            UpdateStatus::ReadyToApply { release, .. } => {
                let tag = release.display_version();
                if self.try_apply_update(tag, window, cx) {
                    cx.notify();
                }
            }
            UpdateStatus::Idle
            | UpdateStatus::Checking
            | UpdateStatus::Downloading { .. }
            | UpdateStatus::Verifying(_)
            | UpdateStatus::Installing(_) => {}
        }
    }

    pub fn finish_apply_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (release, prepared) = match std::mem::replace(&mut self.updater.status, UpdateStatus::Idle) {
            UpdateStatus::ReadyToApply { release, prepared } => (release, prepared),
            other => {
                self.updater.status = other;
                return;
            }
        };
        self.updater.status = UpdateStatus::Installing(release.clone());
        cx.notify();
        match updater::apply_prepared(&prepared) {
            Ok(()) => {
                self.overlays.allow_close_once = true;
                window.remove_window();
                cx.quit();
            }
            Err(err) => {
                let url = release.html_url.clone();
                self.updater.status = UpdateStatus::Failed { release, error: err.clone() };
                self.overlays.notify_toast(
                    format!("Aggiornamento non riuscito: {err}"),
                    ToastTone::Bad,
                    Some(ToastAction::OpenUrl(url)),
                    None,
                );
                cx.notify();
            }
        }
    }

    pub fn print_active_doc(&mut self, cx: &mut Context<Self>) {
        let Some(doc) = self.tab().doc.as_ref() else { return };
        let name = doc.name.clone();
        if sys::print_file(&doc.path) {
            self.overlays.notify_toast(
                format!("Invio di \u{201C}{name}\u{201D} alla stampante di sistema\u{2026}"),
                ToastTone::Info,
                None,
                None,
            );
        } else {
            self.overlays.notify_toast(
                "Impossibile inviare il file alla stampante di sistema.",
                ToastTone::Warning,
                None,
                None,
            );
        }
        cx.notify();
    }

    pub fn open_path(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pane) = self.split.open_target(&self.tabs) {
            self.split.focus(&mut self.tabs, pane, self.thumbs_y);
        }
        self.open_focused(path, window, cx);
    }

    pub fn open_focused(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let opening = self.tabs.open(path, true, self.thumbs_y);
        self.split.reconcile(&mut self.tabs, self.thumbs_y);
        self.thumbs_y = self.tab().thumbs_y;
        self.start_open(opening, path, None, window, cx);
        cx.notify();
    }

    pub fn open_paths(&mut self, paths: &[String], window: &mut Window, cx: &mut Context<Self>) {
        if !paths.is_empty() {
            home::show_document(self);
            self.overlays.popover = None;
        }
        for (i, path) in paths.iter().enumerate() {
            if i == 0 {
                self.open_path(path, window, cx);
            } else {
                let opening = self.tabs.open(path, false, self.thumbs_y);
                self.start_open(opening, path, None, window, cx);
            }
        }
        cx.notify();
    }

    pub fn open_bench(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.bench.get(i).cloned() {
            self.open_path(&p, window, cx);
        }
    }

    pub fn open_dialog_in(&mut self, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_pane(pane, window, cx);
        self.open_dialog(cx);
        self.dialog_here = true;
    }

    pub fn open_dialog(&mut self, cx: &mut Context<Self>) {
        if self.dialog.is_some() {
            return;
        }
        self.dialog_here = false;
        let (tx, rx) = mpsc::channel();
        self.dialog = Some(rx);
        let waker = self.waker.clone();
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Apri PDF".into()),
        });
        cx.spawn(async move |_this, _cx| {
            let paths = match prompt.await {
                Ok(Ok(Some(paths))) => paths
                    .into_iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
                _ => Vec::new(),
            };
            let _ = tx.send(paths);
            if let Some(w) = waker {
                w();
            }
        })
        .detach();
    }

    fn finish_open(
        &mut self,
        generation: u64,
        result: Result<Arc<DocState>, OpenError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Err(err) = &result {
            if password::handle_password_needed(self, generation, err, cx) {
                self.pw.unlock_input.read(cx).focus(window);
                return true;
            }
        }
        let id = self.tabs.loading_id(generation);
        let shown = id.and_then(|id| self.split.pane_of(id));
        let pane = self.pane_at(shown.unwrap_or(self.split.focused));
        let ok = result.is_ok();
        let Some((index, garbage)) = self.tabs.finish_open(generation, result.map_err(|e| e.to_string()), &pane) else {
            return false;
        };
        if ok {
            if let Some(tab_id) = id {
                self.pw.document_opened(tab_id, generation, cx);
                home::on_document_installed(self, tab_id);
            }
        }
        if let Some(garbage) = garbage {
            self.discard(garbage);
        }
        if index == self.tabs.active_index() {
            self.diag.reset_doc_timings();
            self.thumbs_y = 0.0;
            self.sync_page_input(cx);
        }
        self.refresh();
        true
    }

    // ---- Tabs & Split View

    pub fn switch_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.overlays.popover = None;
        let was_home = self.home.is_showing();
        if was_home {
            home::show_document(self);
        }
        let Some(id) = self.tabs.iter().nth(index).map(|t| t.id) else {
            if was_home {
                self.sync_after_view_change(window, cx);
            }
            return;
        };
        if self.split.is_split() && self.split.pane_of(id).is_none() {
            // Edge/Chrome mental model: clicking a tab not in either pane exits split view cleanly
            // instead of silently overwriting a pane.
            if let Some(g) = self.split.exit(&mut self.tabs, self.thumbs_y) {
                self.discard(g);
            }
            if let Some(new_idx) = self.tabs.index_of(id) {
                self.split.select_tab(&mut self.tabs, new_idx, self.thumbs_y);
            }
            self.tabs.mark_refit();
            self.thumbs_y = self.tab().thumbs_y;
            self.sync_after_view_change(window, cx);
            return;
        }
        if self.split.select_tab(&mut self.tabs, index, self.thumbs_y) || was_home {
            self.thumbs_y = self.tab().thumbs_y;
            self.sync_after_view_change(window, cx);
        }
    }

    pub fn switch_tab_id(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(idx) = self.tabs.index_of(id) {
            self.switch_tab(idx, window, cx);
        }
    }

    pub fn cycle_tab(&mut self, step: i32, window: &mut Window, cx: &mut Context<Self>) {
        let was_home = self.home.is_showing();
        if was_home {
            home::show_document(self);
        }
        if self.split.cycle(&mut self.tabs, step, self.thumbs_y) || was_home {
            self.thumbs_y = self.tab().thumbs_y;
            self.sync_after_view_change(window, cx);
        }
    }

    /// Unified "+" / Ctrl+T flow: opens Home so the user can pick a recent PDF or open a file
    /// without cluttering the tab strip with a dead blank "Nuova scheda" tab.
    pub fn new_tab(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.overlays.popover = None;
        home::show(self);
        cx.notify();
    }

    pub fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.tabs.iter().nth(index) {
            let count = self.sign.placed_count(t.id, t.generation);
            if count > 0 {
                self.overlays.confirm = Some(ConfirmKind::CloseTabUnsaved {
                    tab_id: t.id,
                    doc_name: t.title(),
                    count,
                });
                cx.notify();
                return;
            }
        }
        self.force_close_tab(index, window, cx);
    }

    pub fn force_close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let was_last = self.tabs.iter().filter(|t| t.clone_of.is_none()).count() <= 1;
        let closed_id = self.tabs.iter().nth(index).map(|t| t.id);
        let garbage = self.split.close_tab(&mut self.tabs, index, self.thumbs_y);
        if let Some(id) = closed_id {
            self.pw.tab_closed(id, cx);
            self.sign.clear_tab(id);
            self.text_sel.clear_tab(id);
        }
        if let Some(g) = garbage {
            self.discard(g);
        }
        if was_last && self.tabs.len() == 1 && self.tab().is_empty() {
            self.sign.active = false;
            self.overlays.search.open = false;
            home::show(self);
        }
        self.thumbs_y = self.tab().thumbs_y;
        self.sync_after_view_change(window, cx);
    }

    pub fn close_tab_id(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(idx) = self.tabs.index_of(id) {
            self.close_tab(idx, window, cx);
        }
    }

    pub fn force_close_tab_id(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(idx) = self.tabs.index_of(id) {
            self.force_close_tab(idx, window, cx);
        }
    }

    pub fn set_split(&mut self, layout: SplitLayout, window: &mut Window, cx: &mut Context<Self>) {
        self.overlays.popover = None;
        if layout == self.split.layout {
            return;
        }
        let garbage = if layout == SplitLayout::Single {
            self.split.exit(&mut self.tabs, self.thumbs_y)
        } else if !self.split.is_split() {
            let active_id = self.tab().id;
            let other_real = self
                .tabs
                .iter()
                .filter(|t| t.id != active_id && t.doc.is_some() && t.clone_of.is_none())
                .max_by_key(|t| t.last_active)
                .map(|t| t.id);
            if let Some(other_id) = other_real {
                self.split.enter_with(&mut self.tabs, layout, [active_id, other_id], 0, self.thumbs_y);
            } else if self.tab().doc.is_some() {
                let pane = self.pane();
                if let Some(dup_id) = self.tabs.open_duplicate_view(active_id, &pane) {
                    self.split.enter_with(&mut self.tabs, layout, [active_id, dup_id], 0, self.thumbs_y);
                    self.overlays.notify_toast(
                        "Stesso documento affiancato \u{2014} usa il menu in cima al pannello per cambiare PDF",
                        ToastTone::Info,
                        None,
                        None,
                    );
                } else {
                    self.split.enter(&mut self.tabs, layout, self.thumbs_y);
                }
            } else {
                self.split.enter(&mut self.tabs, layout, self.thumbs_y);
            }
            None
        } else {
            self.split.enter(&mut self.tabs, layout, self.thumbs_y);
            None
        };
        if let Some(g) = garbage {
            self.discard(g);
        }
        self.tabs.mark_refit();
        self.sync_after_view_change(window, cx);
    }

    pub fn assign_tab_to_pane(&mut self, pane: usize, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(g) = self.split.set_pane_tab(&mut self.tabs, pane, tab_id, self.thumbs_y) {
            self.discard(g);
        }
        self.tabs.mark_refit();
        self.thumbs_y = self.tab().thumbs_y;
        self.sync_after_view_change(window, cx);
    }

    pub fn duplicate_into_pane(&mut self, pane: usize, source_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let p = self.pane_at(pane);
        if let Some(dup_id) = self.tabs.open_duplicate_view(source_id, &p) {
            self.assign_tab_to_pane(pane, dup_id, window, cx);
        }
    }

    pub fn toggle_split(&mut self, layout: SplitLayout, window: &mut Window, cx: &mut Context<Self>) {
        if self.split.layout == layout || layout == SplitLayout::Single {
            self.set_split(SplitLayout::Single, window, cx);
        } else {
            self.set_split(layout, window, cx);
        }
    }

    pub fn swap_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.split.swap(&mut self.tabs, self.thumbs_y) {
            self.tabs.mark_refit();
            self.sync_after_view_change(window, cx);
        }
    }

    pub fn focus_pane(&mut self, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.split.focus(&mut self.tabs, pane, self.thumbs_y) {
            self.thumbs_y = self.tab().thumbs_y;
            self.sync_after_view_change(window, cx);
        }
    }

    pub fn close_pane(&mut self, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(g) = self.split.close_pane(&mut self.tabs, pane, self.thumbs_y) {
            self.discard(g);
        }
        self.tabs.mark_refit();
        self.sync_after_view_change(window, cx);
    }

    fn focus_or_snap(&mut self, dir: i32, window: &mut Window, cx: &mut Context<Self>) {
        if self.split.is_split() {
            self.focus_pane(if dir < 0 { 0 } else { 1 }, window, cx);
        } else {
            let id = self.tab().id;
            let zone = if dir < 0 { split::SnapZone::Left } else { split::SnapZone::Right };
            if self.split.snap_to(&mut self.tabs, id, zone, self.thumbs_y) {
                self.tabs.mark_refit();
                self.sync_after_view_change(window, cx);
            }
        }
    }

    // ---- Navigation & Zoom

    pub fn goto_page(&mut self, page: usize, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane();
        self.tabs.active_mut().goto_page(&pane, page);
        let rail_h = f32::from(self.sidebar_bounds.get().size.height).max(pane.vh).max(200.0);
        if let Some(tb) = self.tab().thumbs.get(page).copied() {
            let max_ty = (self.tab().thumbs_h - rail_h).max(0.0);
            if tb.y < self.thumbs_y + 12.0 || tb.y + tb.card_h > self.thumbs_y + rail_h - 16.0 {
                self.thumbs_y = (tb.y - rail_h * 0.35).clamp(0.0, max_ty);
            }
        }
        self.sync_after_view_change(window, cx);
    }

    pub fn step_page(&mut self, step: i32, window: &mut Window, cx: &mut Context<Self>) {
        let t = self.tab();
        let last = t.page_count().saturating_sub(1);
        let page = if step < 0 { t.current.saturating_sub(1) } else { (t.current + 1).min(last) };
        self.goto_page(page, window, cx);
    }

    pub fn scroll_pane_by(&mut self, pane_idx: usize, dx: f32, dy: f32, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane_at(pane_idx);
        let Some(tab) = self.tabs.get_mut(self.split.panes[pane_idx].tab_id) else { return };
        if tab.doc.is_none() {
            return;
        }
        let (mx, my) = tab.max_scroll(&pane);
        let nx = (tab.sx + dx).clamp(0.0, mx);
        let ny = (tab.sy + dy).clamp(0.0, my);
        let actual_dx = nx - tab.sx;
        let actual_dy = ny - tab.sy;
        tab.sx = nx;
        tab.sy = ny;
        tab.dirty = true;

        // Synchronized scrolling for split view
        if self.split.is_split() && self.split.sync_scroll && (actual_dx.abs() > 0.01 || actual_dy.abs() > 0.01) {
            let other = 1 - pane_idx;
            let other_pane = self.pane_at(other);
            if let Some(other_tab) = self.tabs.get_mut(self.split.panes[other].tab_id) {
                if other_tab.doc.is_some() {
                    if let Some((ox, oy)) = split::follow((other_tab.sx, other_tab.sy), (actual_dx, actual_dy), other_tab.max_scroll(&other_pane)) {
                        other_tab.sx = ox;
                        other_tab.sy = oy;
                        other_tab.dirty = true;
                    }
                }
            }
        }
        self.sync_after_view_change(window, cx);
    }

    pub fn scroll_sidebar_by(&mut self, dy: f32, cx: &mut Context<Self>) {
        let rail_h = f32::from(self.sidebar_bounds.get().size.height).max(self.pane().vh).max(200.0);
        let max_ty = (self.tab().thumbs_h - rail_h).max(0.0);
        self.thumbs_y = (self.thumbs_y + dy).clamp(0.0, max_ty);
        self.tabs.active_mut().dirty = true;
        self.refresh();
        cx.notify();
    }

    pub fn zoom_pane_by_factor(
        &mut self,
        pane_idx: usize,
        factor: f32,
        anchor: Option<(f32, f32)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane_at(pane_idx);
        let Some(t) = self.tabs.get_mut(self.split.panes[pane_idx].tab_id) else { return };
        if t.doc.is_none() {
            return;
        }
        t.fit = Fit::None;
        t.zoom_to(&pane, t.zoom * factor, anchor);
        self.sync_after_view_change(window, cx);
    }

    pub fn zoom_step(&mut self, dir: i32, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane();
        self.tabs.active_mut().zoom_step(&pane, dir);
        self.sync_after_view_change(window, cx);
    }

    pub fn set_zoom_exact(&mut self, zoom: f32, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane();
        let t = self.tabs.active_mut();
        t.fit = Fit::None;
        t.zoom_to(&pane, zoom, None);
        self.sync_after_view_change(window, cx);
    }

    pub fn zoom_actual(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom_exact(1.0, window, cx);
    }

    pub fn set_fit(&mut self, fit: Fit, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane();
        self.tabs.active_mut().set_fit(&pane, fit);
        self.sync_after_view_change(window, cx);
    }

    pub fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar = !self.sidebar;
        self.home.store.set_sidebar(self.sidebar);
        let rail_h = f32::from(self.sidebar_bounds.get().size.height).max(self.pane().vh);
        if self.sidebar {
            if let Some(target) = self.tab().thumb_target(rail_h) {
                self.thumbs_y = target;
            }
        }
        self.tabs.mark_refit();
        self.sync_after_view_change(window, cx);
    }

    pub fn sync_after_view_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_measured_geometry(window);
        self.refresh();
        if let Some(follow) = self.tabs.active_mut().thumb_follow.take() {
            let rail_h = f32::from(self.sidebar_bounds.get().size.height).max(self.pane().vh).max(200.0);
            let max_ty = (self.tab().thumbs_h - rail_h).max(0.0);
            self.thumbs_y = follow.clamp(0.0, max_ty);
        }
        self.sync_page_input(cx);
        sign::sync(self);
        self.update_window_title(window);
        cx.notify();
    }

    fn apply_measured_geometry(&mut self, window: &Window) -> bool {
        let mut geom_changed = false;
        let scale = window.scale_factor();
        if scale > 0.1 && (scale - self.dpr).abs() > 1e-3 {
            self.dpr = scale;
            self.tabs.mark_refit();
            geom_changed = true;
        }

        // Derive exact workspace & pane dimensions directly from the live window viewport size so
        // horizontal/vertical resizes, maximize, and restore refit on frame 0 with zero lag.
        let vp = window.viewport_size();
        let win_w = f32::from(vp.width);
        let win_h = f32::from(vp.height);
        if win_w > 100.0 && win_h > 100.0 && !self.home.is_showing() {
            let has_sidebar = self.sidebar && (self.tab().doc.is_some() || self.split.is_split());
            let has_sign_bar = self.sign.active && self.tab().doc.is_some();
            let has_split_bar = self.split.is_split();
            let ws_x = if has_sidebar { SIDEBAR_W } else { 0.0 };
            let ws_y = TITLEBAR_H
                + TOOLBAR_H
                + if has_sign_bar { 54.0 } else { 0.0 }
                + if has_split_bar { viewport::SPLIT_BAR_H } else { 0.0 };
            let ws_w = (win_w - ws_x).max(100.0);
            let ws_h = (win_h - ws_y).max(100.0);
            if self.split.set_area([ws_x, ws_y, ws_w, ws_h]) {
                self.tabs.mark_refit();
                geom_changed = true;
            }
            let frames = self.split.frames();
            let header_h = if self.split.is_split() { PANE_HEADER_H + 6.0 } else { 0.0 };
            for p in 0..self.split.visible() {
                let [_, _, fw, fh] = frames.panes[p];
                let pw = fw.max(50.0);
                let ph = (fh - header_h).max(50.0);
                if self.split.pane_resized(p, pw, ph) {
                    self.tabs.mark_refit();
                    geom_changed = true;
                }
            }
        }

        let mut refitted = false;
        for p in 0..self.split.visible() {
            let pane = self.pane_at(p);
            if let Some(t) = self.tabs.get_mut(self.split.panes[p].tab_id) {
                if t.refit {
                    t.apply_refit(&pane);
                    refitted = true;
                }
            }
        }
        geom_changed || refitted
    }

    fn accept(&mut self, msg: Msg, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match msg {
            Msg::Opened { generation, result } => self.finish_open(generation, result, window, cx),
            Msg::Tile { generation, key, w, h, data, ms, dl_ms } => {
                let accepted = self.tabs.deliver_tile(generation, key, w, h, data);
                if accepted.is_empty() {
                    return false;
                }
                self.diag.record_tile(ms as f32, dl_ms.map(|d| d as f32));
                accepted.into_iter().any(|id| self.split.pane_of(id).is_some())
            }
            Msg::Preview { generation, page, w, h, data } => {
                let accepted = self.tabs.deliver_preview(generation, page as usize, w, h, data);
                accepted.into_iter().any(|id| self.split.pane_of(id).is_some())
            }
            Msg::Text { generation, page } => text_select::on_text_ready(self, generation, page as usize, cx),
        }
    }

    pub fn refresh(&mut self) {
        let shown = self.split.shown();
        let mut wanted: Vec<(Arc<DocState>, JobKey, u32)> = Vec::new();
        let mut jobs: Vec<(JobKey, u32)> = Vec::new();
        for (p, id) in shown.iter().enumerate() {
            let pane = self.pane_at(p);
            let Some(tab) = self.tabs.get_mut(*id) else {
                continue;
            };
            tab.collect(&pane, &mut jobs);
            if let Some(doc) = &tab.doc {
                wanted.extend(jobs.iter().map(|(key, prio)| (doc.clone(), *key, *prio)));
            }
        }
        self.engine.set_wanted_multi(&wanted);
        self.tabs.enforce_budgets(&shown);
    }

    fn update_window_title(&mut self, window: &mut Window) {
        let dirty_prefix = if self.sign.total_unsaved(&self.tabs).0 > 0 { "\u{2022} " } else { "" };
        let title = if self.home.is_showing() {
            format!("{dirty_prefix}{APP_TITLE}")
        } else {
            match &self.tab().doc {
                Some(doc) => format!("{dirty_prefix}{} \u{2014} {APP_TITLE}", doc.name),
                None => format!("{dirty_prefix}{APP_TITLE}"),
            }
        };
        if title != self.window_title {
            self.window_title = title.clone();
            window.set_window_title(&title);
        }
    }

    fn poll_async(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        gfx::flush_dropped_images(window);
        let mut changed = false;

        for msg in self.engine.drain() {
            changed |= self.accept(msg, window, cx);
        }
        changed |= password::poll(self);

        if let Some(rx) = &self.dialog {
            match rx.try_recv() {
                Ok(paths) => {
                    self.dialog = None;
                    let here = std::mem::take(&mut self.dialog_here);
                    if let Some((first, rest)) = paths.split_first() {
                        if here {
                            self.open_focused(first, window, cx);
                            for path in rest {
                                let opening = self.tabs.open(path, false, self.thumbs_y);
                                self.start_open(opening, path, None, window, cx);
                            }
                        } else {
                            self.open_paths(&paths, window, cx);
                        }
                        changed = true;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.dialog = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        let (queued_urls, should_activate) = self.open_urls.take();
        if !queued_urls.is_empty() {
            self.open_paths(&queued_urls, window, cx);
            changed = true;
        }
        if should_activate {
            cx.activate(true);
            window.activate_window();
            if !queued_urls.is_empty() && !self.pw.is_open() {
                self.focus_root(window);
            }
            changed = true;
        }

        changed |= sign::poll(self, window, cx);
        changed |= text_select::poll(self, cx);
        changed |= home::poll(self);
        match self.updater.poll() {
            PollOutcome::None => {}
            PollOutcome::Changed => changed = true,
            PollOutcome::ApplyReady { release } => {
                if self.try_apply_update(release.display_version(), window, cx) {
                    changed = true;
                } else {
                    return;
                }
            }
            PollOutcome::ManualArchive { path, url, message } => {
                cx.reveal_path(&path);
                self.overlays.notify_toast(
                    message,
                    ToastTone::Good,
                    Some(ToastAction::RevealInExplorer(path.to_string_lossy().into_owned())),
                    Some(ToastAction::OpenUrl(url)),
                );
                changed = true;
            }
            PollOutcome::OpenReleasePage { url, message } => {
                cx.open_url(&url);
                self.overlays.notify_toast(message, ToastTone::Info, None, None);
                changed = true;
            }
            PollOutcome::Error { url, message } => {
                self.overlays.notify_toast(
                    format!("Aggiornamento non riuscito: {message}"),
                    ToastTone::Bad,
                    Some(ToastAction::OpenUrl(url)),
                    None,
                );
                changed = true;
            }
        }
        let sq = self.overlays.search.input.read(cx).text().to_string();
        let active_gen = self.tab().generation;
        if self.overlays.poll(active_gen, &sq) {
            if let Some(page) = self.overlays.search.current_page() {
                if self.overlays.search.open && !sq.trim().is_empty() {
                    let pane = self.pane();
                    self.tabs.active_mut().goto_page(&pane, page);
                }
            }
            changed = true;
        }

        if changed {
            self.apply_measured_geometry(window);
            self.refresh();
            if !self.page_input.read(cx).is_focused(window) {
                self.sync_page_input(cx);
            }
            self.update_window_title(window);
            cx.notify();
        } else if self.diag.open {
            self.diag.refresh_memory(false);
            cx.notify();
        }
    }

    // ---- Global Mouse Move & Mouse Up (clean drag handling)

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mx = f32::from(ev.position.x);
        let my = f32::from(ev.position.y);
        match self.drag_mode {
            DragMode::None => {}
            DragMode::Pan { pane, start_mouse, start_scroll } => {
                let dx = mx - start_mouse.0;
                let dy = my - start_mouse.1;
                let p_geom = self.pane_at(pane);
                if let Some(t) = self.tabs.get_mut(self.split.panes[pane].tab_id) {
                    let (max_x, max_y) = t.max_scroll(&p_geom);
                    t.sx = (start_scroll.0 - dx).clamp(0.0, max_x);
                    t.sy = (start_scroll.1 - dy).clamp(0.0, max_y);
                    t.dirty = true;
                }
                self.sync_after_view_change(window, cx);
            }
            DragMode::ScrollbarV { pane, start_mouse_y, start_sy } => {
                let p_geom = self.pane_at(pane);
                if let Some(t) = self.tabs.get_mut(self.split.panes[pane].tab_id) {
                    let dpr = t.layout.dpr.max(0.25);
                    let content_h = t.layout.h as f32 / dpr;
                    let vh = p_geom.vh.max(1.0);
                    let max_sy = (content_h - vh).max(0.0);
                    let track_h = (vh - 16.0).max(24.0);
                    let thumb_h = ((vh / content_h.max(1.0)) * track_h).clamp(32.0, track_h);
                    let travel = (track_h - thumb_h).max(1.0);
                    let dy = my - start_mouse_y;
                    t.sy = (start_sy + (dy / travel) * max_sy).clamp(0.0, max_sy);
                    t.dirty = true;
                }
                self.sync_after_view_change(window, cx);
            }
            DragMode::ThumbScrollbar { start_mouse_y, start_ty } => {
                let rail_h = f32::from(self.sidebar_bounds.get().size.height).max(self.pane().vh).max(200.0);
                let total_h = self.tab().thumbs_h.max(1.0);
                let max_ty = (total_h - rail_h).max(0.0);
                let track_h = (rail_h - 12.0).max(20.0);
                let thumb_h = ((rail_h / total_h) * track_h).clamp(28.0, track_h);
                let travel = (track_h - thumb_h).max(1.0);
                let dy = my - start_mouse_y;
                self.thumbs_y = (start_ty + (dy / travel) * max_ty).clamp(0.0, max_ty);
                self.tabs.active_mut().dirty = true;
                self.refresh();
                cx.notify();
            }
            DragMode::SplitDivider { start_mouse } => {
                if self.split.resize_move(mx - start_mouse.0, my - start_mouse.1) {
                    self.tabs.mark_refit();
                    self.sync_after_view_change(window, cx);
                }
            }
            DragMode::SnapTab { tab_id, start_mouse } => {
                // Dragging horizontally inside the titlebar reorders tabs; dragging downward
                // into the workspace engages Windows Snap Split zones!
                if my <= TITLEBAR_H + 14.0 && !self.split.snap.as_ref().is_some_and(|s| s.armed) {
                    let dx = mx - start_mouse.0;
                    if dx.abs() > 75.0 {
                        let visible_ids: Vec<u64> = self
                            .tabs
                            .iter()
                            .filter(|t| t.clone_of.is_none() && (!t.is_empty() || self.split.is_split()))
                            .map(|t| t.id)
                            .collect();
                        if let Some(pos) = visible_ids.iter().position(|&v| v == tab_id) {
                            let target_pos = if dx > 0.0 {
                                (pos + 1).min(visible_ids.len().saturating_sub(1))
                            } else {
                                pos.saturating_sub(1)
                            };
                            if target_pos != pos {
                                if let (Some(from_i), Some(to_i)) = (
                                    self.tabs.index_of(visible_ids[pos]),
                                    self.tabs.index_of(visible_ids[target_pos]),
                                ) {
                                    if self.tabs.move_tab(from_i, to_i) {
                                        self.drag_mode = DragMode::SnapTab {
                                            tab_id,
                                            start_mouse: (mx, my),
                                        };
                                        cx.notify();
                                    }
                                }
                            }
                        }
                    }
                } else if !self.home.is_showing()
                    && self.split.snap_move(mx, my, mx - start_mouse.0, my - start_mouse.1)
                {
                    cx.notify();
                }
            }
            DragMode::SignMove { id, start_mouse, start_pt } => {
                sign::apply_move(self, id, start_pt, mx - start_mouse.0, my - start_mouse.1);
                cx.notify();
            }
            DragMode::SignResize { id, start_mouse, start_w } => {
                sign::apply_resize(self, id, start_w, mx - start_mouse.0, my - start_mouse.1);
                cx.notify();
            }
            DragMode::SignPadDraw => {
                sign::on_pad_move(self, mx, my);
                cx.notify();
            }
            DragMode::SelectText { pane, tab_id } => {
                text_select::on_drag_move(self, pane, tab_id, mx, my, window, cx);
            }
        }
    }

    fn on_mouse_up(&mut self, _ev: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mode = std::mem::replace(&mut self.drag_mode, DragMode::None);
        match mode {
            DragMode::None => {}
            DragMode::SplitDivider { .. } => {
                self.split.resize_end(false);
                cx.notify();
            }
            DragMode::SnapTab { .. } => {
                if let Some((id, zone)) = self.split.snap_end(false) {
                    if self.split.snap_to(&mut self.tabs, id, zone, self.thumbs_y) {
                        self.tabs.mark_refit();
                        self.sync_after_view_change(window, cx);
                    }
                } else {
                    cx.notify();
                }
            }
            DragMode::SignPadDraw => {
                sign::on_pad_up(self);
                cx.notify();
            }
            DragMode::SelectText { .. } => {
                text_select::on_drag_up(self);
                cx.notify();
            }
            _ => cx.notify(),
        }
    }

    // ---- Global Keyboard Shortcuts

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let ctrl = ks.modifiers.control || ks.modifiers.platform;
        let shift = ks.modifiers.shift;
        let alt = ks.modifiers.alt;

        // Developer Diagnostics Overlay toggle works from anywhere!
        if ks.key == "f12" || (ctrl && shift && ks.key.eq_ignore_ascii_case("d")) {
            cx.stop_propagation();
            self.diag.toggle();
            cx.notify();
            return;
        }

        // Keyboard shortcuts cheat-sheet (`F1`)
        if ks.key == "f1" {
            cx.stop_propagation();
            self.overlays.shortcuts_open = !self.overlays.shortcuts_open;
            cx.notify();
            return;
        }

        // Strict top-down modal / popover Escape & ownership hierarchy
        if self.overlays.confirm.is_some() {
            if ks.key == "escape" {
                cx.stop_propagation();
                self.overlays.confirm = None;
                cx.notify();
            }
            return;
        }
        if self.overlays.shortcuts_open {
            if ks.key == "escape" {
                cx.stop_propagation();
                self.overlays.shortcuts_open = false;
                cx.notify();
            }
            return;
        }
        if self.overlays.popover.is_some() {
            if ks.key == "escape" {
                cx.stop_propagation();
                self.overlays.popover = None;
                cx.notify();
            }
            return;
        }

        if self.pw.is_open() {
            if ks.key == "escape" {
                password::cancel_unlock(self, window, cx);
                password::close_protect(self, cx);
            }
            return;
        }
        if self.sign.modal_open() {
            if ks.key == "escape" {
                sign::request_close_creator(self, cx);
                cx.notify();
            }
            return;
        }

        // Handle Home / Onboarding keys (allowing global tab shortcuts to fall through from Home!)
        if let Some(handled) = home::on_key(self, event, window, cx) {
            if handled {
                cx.stop_propagation();
            }
            return;
        }

        // Global tab shortcuts work identically on BOTH Home and Document screens!
        if ctrl {
            match ks.key.as_str() {
                "t" => {
                    self.new_tab(window, cx);
                    return;
                }
                "w" if !self.home.is_showing() => {
                    self.close_tab(self.tabs.active_index(), window, cx);
                    return;
                }
                "tab" => {
                    self.cycle_tab(if shift { -1 } else { 1 }, window, cx);
                    return;
                }
                "pagedown" => {
                    self.cycle_tab(1, window, cx);
                    return;
                }
                "pageup" => {
                    self.cycle_tab(-1, window, cx);
                    return;
                }
                "o" => {
                    self.open_dialog(cx);
                    return;
                }
                k if k.len() == 1 && k.as_bytes()[0].is_ascii_digit() && k != "0" => {
                    let idx = (k.as_bytes()[0] - b'1') as usize;
                    self.switch_tab(idx, window, cx);
                    return;
                }
                _ => {}
            }
        }

        // Stop here if Home is still showing (so reading single-key shortcuts don't fire on Home)
        if self.home.is_showing() {
            return;
        }

        // In-document search bar Escape / F3 / Ctrl+F
        if ks.key == "escape" && self.overlays.search.open {
            cx.stop_propagation();
            overlays::close_doc_search(self, window, cx);
            return;
        }
        if ks.key == "f3" && self.overlays.search.open {
            cx.stop_propagation();
            overlays::step_doc_search(self, if shift { -1 } else { 1 }, window, cx);
            return;
        }

        if sign::on_key(self, event) {
            cx.stop_propagation();
            cx.notify();
            return;
        }

        // Split view shortcuts
        match ks.key.as_str() {
            "\\" if ctrl && shift => {
                self.toggle_split(SplitLayout::Horizontal, window, cx);
                return;
            }
            "|" if ctrl => {
                self.toggle_split(SplitLayout::Horizontal, window, cx);
                return;
            }
            "\\" if ctrl => {
                self.toggle_split(SplitLayout::Vertical, window, cx);
                return;
            }
            "left" | "right" if (ctrl && alt) || (alt && shift) => {
                self.focus_or_snap(if ks.key == "left" { -1 } else { 1 }, window, cx);
                return;
            }
            _ => {}
        }

        // Document Ctrl shortcuts
        if ctrl {
            match ks.key.as_str() {
                "c" => {
                    if text_select::copy_selection(self, cx) {
                        cx.stop_propagation();
                        return;
                    }
                }
                "a" => {
                    cx.stop_propagation();
                    text_select::select_page_all(self, cx);
                    return;
                }
                "f" => {
                    overlays::open_doc_search(self, window, cx);
                    return;
                }
                "p" => {
                    self.print_active_doc(cx);
                    return;
                }
                "b" => {
                    self.toggle_sidebar(window, cx);
                    return;
                }
                "g" => {
                    self.page_input.update(cx, |inp, cx| inp.select_all_and_focus(window, cx));
                    return;
                }
                "0" => {
                    self.zoom_actual(window, cx);
                    return;
                }
                "+" | "=" => {
                    self.zoom_step(1, window, cx);
                    return;
                }
                "-" => {
                    self.zoom_step(-1, window, cx);
                    return;
                }
                _ => {}
            }
        }

        // Developer benchmark quick open (Alt+1..4)
        if alt && ks.key.len() == 1 {
            if let Ok(n) = ks.key.parse::<usize>() {
                if (1..=self.bench.len()).contains(&n) {
                    self.open_bench(n - 1, window, cx);
                    return;
                }
            }
        }

        // Plain reading navigation
        if !ctrl && !alt {
            let pane_idx = self.split.focused;
            let vh = self.pane().vh;
            let n = self.tab().page_count();
            match ks.key.as_str() {
                "+" | "=" => self.zoom_step(1, window, cx),
                "-" => self.zoom_step(-1, window, cx),
                "v" => text_select::set_tool(self, text_select::ToolMode::Select, cx),
                "h" => text_select::set_tool(self, text_select::ToolMode::Hand, cx),
                "w" => self.set_fit(Fit::Width, window, cx),
                "p" => self.set_fit(Fit::Page, window, cx),
                "space" => self.scroll_pane_by(pane_idx, 0.0, if shift { -0.88 } else { 0.88 } * vh, window, cx),
                "left" => self.step_page(-1, window, cx),
                "right" => self.step_page(1, window, cx),
                "up" => self.scroll_pane_by(pane_idx, 0.0, -96.0, window, cx),
                "down" => self.scroll_pane_by(pane_idx, 0.0, 96.0, window, cx),
                "pageup" => self.scroll_pane_by(pane_idx, 0.0, -0.88 * vh, window, cx),
                "pagedown" => self.scroll_pane_by(pane_idx, 0.0, 0.88 * vh, window, cx),
                "home" => self.goto_page(0, window, cx),
                "end" => self.goto_page(n.saturating_sub(1), window, cx),
                "escape" => {
                    let active_tab = self.tabs.active();
                    if self.text_sel.clear_for(active_tab) {
                        cx.notify();
                    } else if self.diag.open {
                        self.diag.open = false;
                        cx.notify();
                    } else {
                        self.focus_root(window);
                    }
                }
                _ => {}
            }
        }
    }

    // ---- Snapshot Scenes

    fn apply_scene(&mut self, scene: &str, pdfs: &[String], window: &mut Window, cx: &mut Context<Self>) {
        // Use synchronous open for deterministic scene initialization
        self.sync = true;
        match scene {
            "home" => home::scene_home(self),
            "home-empty" => home::scene_home_empty(self),
            "onboarding" => home::scene_onboarding(self, 0),
            "onboarding-2" => home::scene_onboarding(self, 1),
            "onboarding-3" => home::scene_onboarding(self, 2),
            "selezione" => {
                if !pdfs.is_empty() {
                    self.open_paths(pdfs, window, cx);
                } else {
                    self.open_bench(0, window, cx);
                }
                text_select::scene_select_demo(self);
            }
            "selezione-menu" => {
                if !pdfs.is_empty() {
                    self.open_paths(pdfs, window, cx);
                } else {
                    self.open_bench(0, window, cx);
                }
                text_select::scene_select_demo(self);
                self.overlays.popover = Some(Popover::ContextMenu {
                    pane: 0,
                    page: Some(0),
                    x: 880.0,
                    y: 480.0,
                });
            }
            "catalogo" => {
                self.open_bench(1, window, cx);
                self.goto_page(4, window, cx);
            }
            "catalogo-dark" => {
                self.theme_mode = ThemeMode::Dark;
                cx.set_global(ActiveTheme(ThemeMode::Dark));
                self.open_bench(1, window, cx);
                self.goto_page(4, window, cx);
            }
            "diag" => {
                self.open_bench(1, window, cx);
                self.goto_page(4, window, cx);
                self.diag.open = true;
                self.diag.refresh_memory(true);
            }
            "iron" => {
                self.open_bench(0, window, cx);
                self.goto_page(2, window, cx);
            }
            "split" => {
                self.open_bench(0, window, cx);
                self.open_bench(1, window, cx);
                self.set_split(SplitLayout::Vertical, window, cx);
                self.focus_pane(1, window, cx);
                self.goto_page(2, window, cx);
                self.focus_pane(0, window, cx);
                self.goto_page(4, window, cx);
            }
            "firma" => {
                self.open_bench(0, window, cx);
                sign::scene_firma(self);
            }
            "firma-crea" => {
                self.open_bench(0, window, cx);
                sign::scene_crea(self, cx);
            }
            "proteggi" => {
                self.open_bench(0, window, cx);
                password::scene_protect(self, window, cx);
            }
            "password" => {
                self.open_bench(0, window, cx);
                password::scene_password(self, cx);
            }
            "update" => {
                home::scene_home(self);
                self.updater.set_demo_available();
            }
            "update-dark" => {
                self.theme_mode = ThemeMode::Dark;
                cx.set_global(ActiveTheme(ThemeMode::Dark));
                home::scene_home(self);
                self.updater.set_demo_available();
            }
            "update-doc" => {
                if !pdfs.is_empty() {
                    self.open_paths(pdfs, window, cx);
                } else {
                    self.open_bench(1, window, cx);
                }
                self.updater.set_demo_available();
            }
            "update-downloading" => {
                if !pdfs.is_empty() {
                    self.open_paths(pdfs, window, cx);
                } else {
                    self.open_bench(1, window, cx);
                }
                self.updater.set_demo_downloading(5_376_000, 8_400_000);
            }
            _ => {
                self.open_bench(1, window, cx);
            }
        }
        self.sync = false;
        self.refresh();
    }
}

// ============================================================================
// Titlebar + Tabs & Consumer Toolbar
// ============================================================================

/// Integrated cross-platform titlebar with tabs (when `show_tabs` is true) and platform window controls.
pub fn render_titlebar_chrome(
    viewer: &Viewer,
    theme: &Theme,
    window: &Window,
    show_tabs: bool,
    cx: &mut Context<Viewer>,
) -> impl IntoElement {
    let maximized = window.is_maximized();
    let is_macos = cfg!(target_os = "macos");
    let show_win_controls = if is_macos {
        false
    } else if cfg!(target_os = "linux") {
        matches!(window.window_decorations(), Decorations::Client { .. })
    } else {
        true
    };

    let win_btn = |id: &'static str, area: WindowControlArea, ic: &'static str, is_close: bool, cx: &mut Context<Viewer>| {
        let mut btn = div()
            .id(id)
            .w(px(46.0))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .window_control_area(area)
            .cursor(CursorStyle::PointingHand)
            .hover(move |s| {
                if is_close {
                    s.bg(rgb(0xC42B1C))
                } else {
                    s.bg(theme.surface_hover)
                }
            })
            .child(icon(ic, px(13.0), theme.ink_muted));
        if cfg!(target_os = "linux") {
            btn = btn.on_click(cx.listener(move |this, _, window, cx| match area {
                WindowControlArea::Min => window.minimize_window(),
                WindowControlArea::Max => window.zoom_window(),
                WindowControlArea::Close => {
                    if this.can_close_window(cx) {
                        window.remove_window();
                    }
                }
                WindowControlArea::Drag => {}
            }));
        }
        btn
    };

    let controls = show_win_controls.then(|| {
        let wc = window.window_controls();
        let mut row = div().h_full().flex().flex_row().items_center().flex_shrink_0();
        if !cfg!(target_os = "linux") || wc.minimize {
            row = row.child(win_btn("win-min", WindowControlArea::Min, icons::WIN_MIN, false, cx));
        }
        if !cfg!(target_os = "linux") || wc.maximize {
            row = row.child(win_btn(
                "win-max",
                WindowControlArea::Max,
                if maximized { icons::WIN_RESTORE } else { icons::WIN_MAX },
                false,
                cx,
            ));
        }
        row.child(win_btn("win-close", WindowControlArea::Close, icons::WIN_CLOSE, true, cx))
    });

    let mac_spacer = || {
        div()
            .w(px(74.0))
            .h_full()
            .flex_shrink_0()
            .window_control_area(WindowControlArea::Drag)
    };

    if !show_tabs {
        let mut drag = div()
            .flex_1()
            .h_full()
            .px(px(14.0))
            .flex()
            .items_center()
            .window_control_area(WindowControlArea::Drag)
            .font_family(FONT_UI)
            .text_size(px(12.0))
            .text_color(theme.ink_muted)
            .child("fpdf");
        if cfg!(target_os = "linux") {
            drag = drag.on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move());
        }
        let mut bar = div()
            .w_full()
            .h(px(34.0))
            .bg(theme.chrome)
            .border_b_1()
            .border_color(theme.hairline)
            .flex()
            .flex_row()
            .items_center();
        if is_macos {
            bar = bar.child(mac_spacer());
        }
        bar = bar.child(drag);
        if let Some(c) = controls {
            bar = bar.child(c);
        }
        return bar;
    }

    let showing_home = viewer.home.is_showing();
    let active_idx = viewer.tabs.active_index();
    let mut tab_strip = div()
        .flex()
        .flex_row()
        .items_end()
        .h_full()
        .gap(px(3.0))
        .pl(px(8.0));

    // Home tab button on far left (always visible, highlighted like Chrome's Home/New Tab)
    let mut home_btn = div()
        .id("tabbar-home")
        .relative()
        .h(px(33.0))
        .px(px(11.0))
        .mr(px(3.0))
        .rounded_t(px(9.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .cursor(CursorStyle::PointingHand)
        .bg(if showing_home { theme.toolbar } else { rgba(0x00000000) })
        .hover(|s| if showing_home { s.bg(theme.toolbar) } else { s.bg(theme.surface_hover) })
        .when(showing_home, |el| el.border_t_1().border_l_1().border_r_1().border_color(theme.hairline))
        .tooltip(tooltip("Home e documenti recenti", Some("Alt+Home")))
        .on_click(cx.listener(|this, _, window, cx| {
            cx.stop_propagation();
            this.overlays.popover = None;
            if this.home.is_showing() {
                if let Some(idx) = this.tabs.iter().position(|t| t.doc.is_some()) {
                    if this.tab().doc.is_none() {
                        this.switch_tab(idx, window, cx);
                    } else {
                        home::show_document(this);
                        this.sync_after_view_change(window, cx);
                    }
                }
            } else {
                home::show(this);
                cx.notify();
            }
        }))
        .child(icon(icons::HOME, px(14.5), if showing_home { theme.accent } else { theme.ink_muted }))
        .when(showing_home, |el| {
            el.child(
                div()
                    .font_family(FONT_UI)
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.ink)
                    .child("Home"),
            )
        });
    if showing_home {
        home_btn = home_btn.child(
            div()
                .absolute()
                .top_0()
                .left(px(8.0))
                .right(px(8.0))
                .h(px(2.0))
                .rounded_full()
                .bg(theme.accent),
        );
    }
    tab_strip = tab_strip.child(home_btn);

    for (i, t) in viewer.tabs.iter().enumerate() {
        // Hide companion split clones and idle blank tabs so the tab strip stays crisp and honest.
        if t.clone_of.is_some() || (t.is_empty() && !viewer.split.is_split()) {
            continue;
        }
        let id = t.id;
        let active = !showing_home && i == active_idx;
        let pane_pos = viewer.split.pane_of(id);
        let clone_pane = viewer
            .split
            .shown()
            .into_iter()
            .enumerate()
            .find(|(_, sid)| viewer.tabs.get(*sid).is_some_and(|ct| ct.clone_of == Some(id)))
            .map(|(p, _)| p);
        let beside = !showing_home && !active && (pane_pos.is_some() || clone_pane.is_some());
        let failed = t.error.is_some() && t.doc.is_none();
        let unsaved = viewer.sign.placed_count(id, t.generation);
        let mark_color = if failed {
            theme.danger
        } else if active || beside {
            theme.accent
        } else {
            theme.ink_subtle
        };

        let pane_badge: Option<&'static str> = if viewer.split.is_split() {
            match (viewer.split.layout, pane_pos, clone_pane) {
                (SplitLayout::Vertical, Some(_), Some(_)) => Some("S+D"),
                (SplitLayout::Horizontal, Some(_), Some(_)) => Some("\u{2191}+\u{2193}"),
                (SplitLayout::Vertical, Some(0), None) => Some("S"),
                (SplitLayout::Vertical, Some(1), None) => Some("D"),
                (SplitLayout::Horizontal, Some(0), None) => Some("\u{2191}"),
                (SplitLayout::Horizontal, Some(1), None) => Some("\u{2193}"),
                _ => None,
            }
        } else {
            None
        };

        let mut chip = div()
            .id(SharedString::from(format!("tab-{id}")))
            .relative()
            .h(px(33.0))
            .w(px(214.0))
            .max_w(px(228.0))
            .min_w(px(124.0))
            .px(px(10.0))
            .rounded_t(px(9.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .cursor(CursorStyle::PointingHand)
            .bg(if active { theme.toolbar } else { rgba(0x00000000) })
            .hover(|s| if active { s.bg(theme.toolbar) } else { s.bg(theme.surface_hover) })
            .when(active, |el| el.border_t_1().border_l_1().border_r_1().border_color(theme.hairline))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.switch_tab_id(id, window, cx);
                    this.split.snap_begin(id);
                    this.drag_mode = DragMode::SnapTab {
                        tab_id: id,
                        start_mouse: (f32::from(ev.position.x), f32::from(ev.position.y)),
                    };
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_tab_id(id, window, cx);
                }),
            )
            .child(icon(icons::FILE_TEXT, px(13.0), mark_color))
            .when(unsaved > 0, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("tab-dirty-{id}")))
                        .size(px(7.0))
                        .rounded_full()
                        .bg(theme.warning)
                        .flex_shrink_0()
                        .tooltip(tooltip(
                            if unsaved == 1 {
                                "1 firma non salvata".to_string()
                            } else {
                                format!("{unsaved} firme non salvate")
                            },
                            None,
                        )),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(FONT_UI)
                    .text_size(px(12.0))
                    .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if active { theme.ink } else { theme.ink_muted })
                    .child(t.title()),
            )
            .when_some(pane_badge, |el, badge| {
                el.child(
                    div()
                        .px(px(4.5))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(if active { theme.accent_soft } else { theme.well })
                        .font_family(FONT_UI)
                        .text_size(px(9.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(if active { theme.accent } else { theme.ink_muted })
                        .child(badge),
                )
            })
            .child(
                div()
                    .id(SharedString::from(format!("tab-x-{id}")))
                    .size(px(18.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(theme.surface_active))
                    .tooltip(tooltip("Chiudi scheda", Some("Ctrl+W")))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_tab_id(id, window, cx);
                    }))
                    .child(icon(icons::X, px(11.0), theme.ink_muted)),
            );

        if active || beside {
            chip = chip.child(
                div()
                    .absolute()
                    .top_0()
                    .left(px(10.0))
                    .right(px(10.0))
                    .h(px(2.0))
                    .rounded_full()
                    .bg(if active { theme.accent } else { theme.accent_border }),
            );
        }

        tab_strip = tab_strip.child(chip);
    }

    // New tab "+" (unified with Home so users open another PDF cleanly)
    tab_strip = tab_strip.child(
        div()
            .id("tab-new")
            .mb(px(6.0))
            .ml(px(2.0))
            .size(px(26.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::PointingHand)
            .hover(|s| s.bg(theme.surface_hover))
            .tooltip(tooltip("Apri un altro documento (Home)", Some("Ctrl+T")))
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.new_tab(window, cx);
            }))
            .child(icon(icons::PLUS, px(14.0), theme.ink_muted)),
    );

    let mut drag = div()
        .flex_1()
        .h_full()
        .min_w(px(40.0))
        .window_control_area(WindowControlArea::Drag);
    if cfg!(target_os = "linux") {
        drag = drag.on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move());
    }

    let mut bar = div()
        .w_full()
        .h(px(TITLEBAR_H))
        .bg(theme.chrome)
        .border_b_1()
        .border_color(theme.hairline)
        .flex()
        .flex_row()
        .items_center();
    if is_macos {
        bar = bar.child(mac_spacer());
    }
    bar = bar.child(tab_strip).child(drag);
    if let Some(upd) = render_update_pill(viewer, theme, cx) {
        bar = bar.child(upd);
    }
    if let Some(c) = controls {
        bar = bar.child(c);
    }
    bar
}

fn render_update_pill(
    viewer: &Viewer,
    theme: &Theme,
    cx: &mut Context<Viewer>,
) -> Option<gpui::AnyElement> {
    let (label, tip, ic, fg, bg, border, hover_bg, clickable, dot, progress_frac) = match &viewer.updater.status {
        UpdateStatus::Idle | UpdateStatus::Checking => return None,
        UpdateStatus::Available(rel) => (
            format!("Aggiorna {}", rel.display_version()),
            format!(
                "Nuova versione {} disponibile (attuale v{}) \u{2014} clicca per aggiornare",
                rel.display_version(),
                updater::CURRENT_VERSION
            ),
            icons::DOWNLOAD,
            theme.accent,
            theme.accent_soft,
            theme.accent_border,
            theme.accent_border,
            true,
            true,
            None,
        ),
        UpdateStatus::ReadyToApply { release, .. } => (
            format!("Installa {}", release.display_version()),
            format!(
                "Aggiornamento {} pronto e verificato \u{2014} clicca per installare e riavviare",
                release.display_version()
            ),
            icons::CHECK,
            theme.good,
            theme.good_soft,
            theme.good,
            theme.good_soft,
            true,
            false,
            None,
        ),
        UpdateStatus::Downloading { release, downloaded, total } => {
            let (lbl, frac) = match *total {
                Some(tot) if tot > 0 => {
                    let pct = ((downloaded.saturating_mul(100)) / tot).min(100);
                    (format!("Download {pct}%\u{2026}"), Some((*downloaded as f32 / tot as f32).clamp(0.04, 1.0)))
                }
                _ => (format!("Download {:.1} MB\u{2026}", *downloaded as f64 / 1_048_576.0), None),
            };
            (
                lbl,
                format!("Scaricamento di {} in corso\u{2026}", release.display_version()),
                icons::DOWNLOAD,
                theme.accent,
                theme.accent_soft,
                theme.accent_border,
                theme.accent_soft,
                false,
                false,
                frac,
            )
        }
        UpdateStatus::Verifying(rel) => (
            "Verifica\u{2026}".to_string(),
            format!("Verifica integrit\u{00E0} SHA-256 di {} in corso\u{2026}", rel.display_version()),
            icons::LOCK,
            theme.accent,
            theme.accent_soft,
            theme.accent_border,
            theme.accent_soft,
            false,
            false,
            Some(1.0),
        ),
        UpdateStatus::Installing(rel) => (
            "Installazione\u{2026}".to_string(),
            format!("Installazione di {} e riavvio in corso\u{2026}", rel.display_version()),
            icons::DOWNLOAD,
            theme.accent,
            theme.accent_soft,
            theme.accent_border,
            theme.accent_soft,
            false,
            false,
            Some(1.0),
        ),
        UpdateStatus::Failed { release, error } => (
            format!("Riprova {}", release.display_version()),
            format!("Aggiornamento non riuscito: {error} \u{2014} clicca per riprovare"),
            icons::ALERT,
            theme.warning,
            theme.warning_soft,
            theme.warning,
            theme.warning_soft,
            true,
            false,
            None,
        ),
    };

    let mut pill = div()
        .id("tb-update-btn")
        .relative()
        .h(px(25.0))
        .mr(px(10.0))
        .px(px(10.0))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .flex_shrink_0()
        .tooltip(tooltip(tip, None))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

    if clickable {
        pill = pill
            .cursor(CursorStyle::PointingHand)
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.trigger_update(window, cx);
            }));
    }

    if dot {
        pill = pill.child(div().size(px(6.0)).rounded_full().bg(fg).flex_shrink_0());
    }

    pill = pill
        .child(icon(ic, px(12.5), fg))
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg)
                .whitespace_nowrap()
                .child(label),
        );

    if let Some(frac) = progress_frac {
        pill = pill.child(
            div()
                .absolute()
                .left_0()
                .bottom_0()
                .h(px(2.5))
                .w(gpui::relative(frac))
                .bg(fg),
        );
    }

    Some(pill.into_any_element())
}

pub(super) fn save_dialog_dir(doc_path: &str) -> PathBuf {
    std::path::Path::new(doc_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn file_url_to_path(url: &str) -> Option<String> {
    single_instance::decode_file_url(url)
}

fn toolbar_icon_btn(
    theme: &Theme,
    id: &'static str,
    ic: &'static str,
    tip: &'static str,
    shortcut: Option<&'static str>,
    active: bool,
    action: impl Fn(&mut Viewer, &mut Window, &mut Context<Viewer>) + 'static,
    cx: &mut Context<Viewer>,
) -> impl IntoElement {
    let accent_soft = theme.accent_soft;
    let surface_hover = theme.surface_hover;
    div()
        .id(id)
        .size(px(30.0))
        .rounded(px(7.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor(CursorStyle::PointingHand)
        .bg(if active { accent_soft } else { rgba(0x00000000) })
        .hover(move |s| if active { s.bg(accent_soft) } else { s.bg(surface_hover) })
        .tooltip(tooltip(tip, shortcut))
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            action(this, window, cx);
        }))
        .child(icon(ic, px(15.0), if active { theme.accent } else { theme.ink_muted }))
}

fn toolbar_fit_btn(
    theme: &Theme,
    id: &'static str,
    label: &'static str,
    tip: &'static str,
    shortcut: Option<&'static str>,
    active: bool,
    action: impl Fn(&mut Viewer, &mut Window, &mut Context<Viewer>) + 'static,
    cx: &mut Context<Viewer>,
) -> impl IntoElement {
    let surface = theme.surface;
    let surface_hover = theme.surface_hover;
    div()
        .id(id)
        .h(px(26.0))
        .px(px(9.0))
        .rounded(px(5.5))
        .flex()
        .items_center()
        .cursor(CursorStyle::PointingHand)
        .bg(if active { surface } else { rgba(0x00000000) })
        .hover(move |s| if active { s.bg(surface) } else { s.bg(surface_hover) })
        .tooltip(tooltip(tip, shortcut))
        .font_family(FONT_UI)
        .text_size(px(12.0))
        .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
        .text_color(if active { theme.ink } else { theme.ink_muted })
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            action(this, window, cx);
        }))
        .child(label)
}

fn render_toolbar(viewer: &Viewer, theme: &Theme, window: &Window, cx: &mut Context<Viewer>) -> impl IntoElement {
    let tab = viewer.tab();
    let has_doc = tab.doc.is_some();
    let encrypted = sign::doc_encrypted(tab);
    let total_pages = tab.page_count();
    let page_err = viewer.overlays.page_error_until.is_some();
    let zoom_menu_open = matches!(viewer.overlays.popover, Some(Popover::ZoomMenu));

    // Left zone: Sidebar toggle + Open PDF + Search in document
    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(toolbar_icon_btn(
            theme,
            "tb-sidebar",
            icons::SIDEBAR,
            "Mostra o nascondi miniature",
            Some("Ctrl+B"),
            viewer.sidebar,
            |this, w, cx| this.toggle_sidebar(w, cx),
            cx,
        ))
        .child(
            div()
                .id("tb-open")
                .h(px(30.0))
                .px(px(11.0))
                .rounded(px(7.0))
                .bg(theme.surface)
                .border_1()
                .border_color(theme.border)
                .hover(|s| s.bg(theme.surface_hover))
                .cursor(CursorStyle::PointingHand)
                .tooltip(tooltip("Apri un file PDF dal computer", Some("Ctrl+O")))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_dialog(cx);
                }))
                .child(icon(icons::FOLDER_OPEN, px(14.0), theme.ink_muted))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.ink)
                        .child("Apri"),
                ),
        );

    if has_doc {
        let sel_on = viewer.text_sel.tool == text_select::ToolMode::Select;
        let hand_on = viewer.text_sel.tool == text_select::ToolMode::Hand;
        let tool_group = div()
            .h(px(32.0))
            .px(px(3.0))
            .rounded(px(8.0))
            .bg(theme.well)
            .border_1()
            .border_color(theme.hairline)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .child(
                div()
                    .id("tb-tool-select")
                    .size(px(26.0))
                    .rounded(px(5.5))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .bg(if sel_on { theme.surface } else { rgba(0x00000000) })
                    .hover(move |s| if sel_on { s.bg(theme.surface) } else { s.bg(theme.surface_hover) })
                    .tooltip(tooltip("Seleziona testo da copiare", Some("V")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        text_select::set_tool(this, text_select::ToolMode::Select, cx);
                    }))
                    .child(icon(icons::TEXT_CURSOR, px(14.0), if sel_on { theme.accent } else { theme.ink_muted })),
            )
            .child(
                div()
                    .id("tb-tool-hand")
                    .size(px(26.0))
                    .rounded(px(5.5))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .bg(if hand_on { theme.surface } else { rgba(0x00000000) })
                    .hover(move |s| if hand_on { s.bg(theme.surface) } else { s.bg(theme.surface_hover) })
                    .tooltip(tooltip("Strumento mano (trascina per scorrere)", Some("H")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        text_select::set_tool(this, text_select::ToolMode::Hand, cx);
                    }))
                    .child(icon(icons::HAND, px(14.0), if hand_on { theme.accent } else { theme.ink_muted })),
            );

        left = left
            .child(toolbar_icon_btn(
                theme,
                "tb-search",
                icons::SEARCH,
                "Cerca testo nel documento",
                Some("Ctrl+F"),
                viewer.overlays.search.open,
                |this, w, cx| {
                    if this.overlays.search.open {
                        overlays::close_doc_search(this, w, cx);
                    } else {
                        overlays::open_doc_search(this, w, cx);
                    }
                },
                cx,
            ))
            .child(tool_group);
    }

    // Center zone: Page navigation + Zoom dropdown + Fit toggles (zero duplicate 100% button!)
    let page_box_focused = viewer.page_input.read(cx).is_focused(window);
    let page_border = if page_err {
        theme.danger
    } else if page_box_focused {
        theme.accent
    } else {
        theme.border
    };
    let center = div()
        .h(px(34.0))
        .px(px(5.0))
        .rounded(px(9.0))
        .bg(theme.well)
        .border_1()
        .border_color(theme.hairline)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(toolbar_icon_btn(
            theme,
            "tb-prev",
            icons::CHEVRON_LEFT,
            "Pagina precedente",
            Some("\u{2190}"),
            false,
            |this, w, cx| this.step_page(-1, w, cx),
            cx,
        ))
        .child(
            div()
                .w(px(42.0))
                .h(px(24.0))
                .px(px(4.0))
                .rounded(px(5.5))
                .bg(theme.surface)
                .border_1()
                .border_color(page_border)
                .flex()
                .items_center()
                .child(viewer.page_input.clone()),
        )
        .child(
            div()
                .px(px(3.0))
                .font_family(FONT_UI)
                .text_size(px(12.0))
                .text_color(theme.ink_muted)
                .whitespace_nowrap()
                .child(format!("/ {}", total_pages.max(1))),
        )
        .child(toolbar_icon_btn(
            theme,
            "tb-next",
            icons::CHEVRON_RIGHT,
            "Pagina successiva",
            Some("\u{2192}"),
            false,
            |this, w, cx| this.step_page(1, w, cx),
            cx,
        ))
        .child(div().mx(px(3.0)).w(px(1.0)).h(px(16.0)).bg(theme.border))
        .child(toolbar_icon_btn(
            theme,
            "tb-zout",
            icons::MINUS,
            "Riduci zoom",
            Some("\u{2212}"),
            false,
            |this, w, cx| this.zoom_step(-1, w, cx),
            cx,
        ))
        .child(
            div()
                .id("tb-zoom-menu")
                .h(px(26.0))
                .px(px(8.0))
                .rounded(px(5.5))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .cursor(CursorStyle::PointingHand)
                .bg(if zoom_menu_open { theme.surface } else { rgba(0x00000000) })
                .hover(|s| s.bg(theme.surface_hover))
                .tooltip(tooltip("Scegli livello di zoom", Some("Ctrl+0 per 100%")))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.overlays.popover = if matches!(this.overlays.popover, Some(Popover::ZoomMenu)) {
                        None
                    } else {
                        Some(Popover::ZoomMenu)
                    };
                    cx.notify();
                }))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.ink)
                        .child(format!("{:.0}%", tab.zoom * 100.0)),
                )
                .child(icon(icons::CHEVRON_DOWN, px(11.5), theme.ink_subtle)),
        )
        .child(toolbar_icon_btn(
            theme,
            "tb-zin",
            icons::PLUS,
            "Ingrandisci zoom",
            Some("+"),
            false,
            |this, w, cx| this.zoom_step(1, w, cx),
            cx,
        ))
        .child(div().mx(px(3.0)).w(px(1.0)).h(px(16.0)).bg(theme.border))
        .child(toolbar_fit_btn(
            theme,
            "tb-fit-w",
            "Larghezza",
            "Adatta alla larghezza del foglio",
            Some("W"),
            tab.fit == Fit::Width,
            |this, w, cx| this.set_fit(Fit::Width, w, cx),
            cx,
        ))
        .child(toolbar_fit_btn(
            theme,
            "tb-fit-p",
            "Pagina",
            "Mostra l\u{2019}intera pagina",
            Some("P"),
            tab.fit == Fit::Page,
            |this, w, cx| this.set_fit(Fit::Page, w, cx),
            cx,
        ));

    // Right zone: Sign, Protect, stable Split selector (never jumps!), Shortcuts (F1), Theme
    let mut split_group = div()
        .h(px(32.0))
        .px(px(3.0))
        .rounded(px(8.0))
        .bg(theme.well)
        .border_1()
        .border_color(theme.hairline)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0));

    for (layout, id, ic, sc) in [
        (SplitLayout::Single, "sp-single", icons::SPLIT_SINGLE, None),
        (SplitLayout::Vertical, "sp-vert", icons::SPLIT_VERTICAL, Some("Ctrl+\\")),
        (SplitLayout::Horizontal, "sp-horiz", icons::SPLIT_HORIZONTAL, Some("Ctrl+Maiusc+\\")),
    ] {
        let on = viewer.split.layout == layout;
        let tip = match layout {
            SplitLayout::Single => "Vista singola",
            SplitLayout::Vertical => "Affianca due viste (sinistra / destra)",
            SplitLayout::Horizontal => "Impila due viste (sopra / sotto)",
        };
        split_group = split_group.child(
            div()
                .id(id)
                .size(px(26.0))
                .rounded(px(5.5))
                .flex()
                .items_center()
                .justify_center()
                .cursor(CursorStyle::PointingHand)
                .bg(if on { theme.surface } else { rgba(0x00000000) })
                .hover(|s| if on { s.bg(theme.surface) } else { s.bg(theme.surface_hover) })
                .tooltip(tooltip(tip, sc))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.set_split(layout, window, cx);
                }))
                .child(icon(ic, px(14.0), if on { theme.accent } else { theme.ink_muted })),
        );
    }

    let mut right = div().flex().flex_row().items_center().gap(px(8.0));

    if has_doc {
        let sign_on = viewer.sign.active;
        let placed_n = viewer.sign.placed_count(tab.id, tab.generation);
        let mut sign_btn = div()
            .id("tb-sign")
            .h(px(30.0))
            .px(px(11.0))
            .rounded(px(7.0))
            .bg(if encrypted {
                theme.well
            } else if sign_on {
                theme.accent_soft
            } else {
                theme.surface
            })
            .border_1()
            .border_color(if encrypted {
                theme.hairline
            } else if sign_on {
                theme.accent
            } else {
                theme.border
            })
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .tooltip(tooltip(
                if encrypted {
                    "PDF protetto da password: non pu\u{00F2} essere firmato"
                } else if sign_on {
                    "Esci dalla modalit\u{00E0} Firma"
                } else {
                    "Apponi la tua firma sul documento"
                },
                if sign_on { Some("Esc") } else { None },
            ))
            .child(icon(
                icons::PEN,
                px(14.0),
                if encrypted {
                    theme.ink_subtle
                } else if sign_on {
                    theme.accent
                } else {
                    theme.ink_muted
                },
            ))
            .child(
                div()
                    .font_family(FONT_UI)
                    .text_size(px(12.5))
                    .font_weight(if sign_on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                    .text_color(if encrypted {
                        theme.ink_subtle
                    } else if sign_on {
                        theme.accent
                    } else {
                        theme.ink
                    })
                    .child("Firma"),
            )
            .when(placed_n > 0, |el| {
                el.child(
                    div()
                        .h(px(17.0))
                        .px(px(5.0))
                        .rounded_full()
                        .bg(theme.accent)
                        .flex()
                        .items_center()
                        .font_family(FONT_UI)
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xFFFFFF))
                        .child(format!("{placed_n}")),
                )
            });

        if !encrypted {
            sign_btn = sign_btn
                .cursor(CursorStyle::PointingHand)
                .hover(move |s| if sign_on { s.bg(theme.accent_soft) } else { s.bg(theme.surface_hover) })
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    sign::toggle(this);
                    cx.notify();
                }));
        }

        right = right.child(sign_btn).child(
            div()
                .id("tb-protect")
                .h(px(30.0))
                .px(px(11.0))
                .rounded(px(7.0))
                .bg(theme.surface)
                .border_1()
                .border_color(theme.border)
                .hover(|s| s.bg(theme.surface_hover))
                .cursor(CursorStyle::PointingHand)
                .tooltip(tooltip("Esporta una copia protetta da password", None))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .on_click(cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    password::open_protect(this, window, cx);
                }))
                .child(icon(icons::LOCK, px(14.0), theme.ink_muted))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.ink)
                        .child("Proteggi"),
                ),
        );
    }

    right = right
        .child(split_group)
        .child(toolbar_icon_btn(
            theme,
            "tb-shortcuts",
            icons::KEYBOARD,
            "Scorciatoie da tastiera",
            Some("F1"),
            viewer.overlays.shortcuts_open,
            |this, _, cx| {
                this.overlays.shortcuts_open = !this.overlays.shortcuts_open;
                cx.notify();
            },
            cx,
        ))
        .child(toolbar_icon_btn(
            theme,
            "tb-theme",
            match theme.mode {
                ThemeMode::Light => icons::MOON,
                ThemeMode::Dark => icons::SUN,
            },
            match theme.mode {
                ThemeMode::Light => "Passa al tema scuro",
                ThemeMode::Dark => "Passa al tema chiaro",
            },
            None,
            false,
            |this, _, cx| this.toggle_theme(cx),
            cx,
        ));

    div()
        .w_full()
        .h(px(TOOLBAR_H))
        .px(px(14.0))
        .bg(theme.toolbar)
        .border_b_1()
        .border_color(theme.hairline)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(left)
        .child(center)
        .child(right)
}

impl Focusable for Viewer {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_start = Instant::now();
        gfx::flush_dropped_images(window);
        self.diag.record_frame();
        if self.apply_measured_geometry(window) {
            self.refresh();
            sign::sync(self);
        }

        let theme = Theme::of(self.theme_mode);
        let show_tabs = !self.home.is_tour();

        // Keep `track_focus` strictly on the content area below the titlebar so clicking or
        // dragging the custom Windows titlebar (`WindowControlArea::Drag/Min/Max/Close`) does
        // not trigger `window.prevent_default()`, allowing native Windows drag, Aero Snap,
        // double-click maximize/restore, and Windows 11 Snap Layouts to work seamlessly.
        let mut content = div()
            .id("fpdf-content")
            .track_focus(&self.focus_handle)
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden();

        if let Some(screen) = home::render(self, &theme, window, cx) {
            content = content.child(screen);
        } else {
            let mut body = div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden();

            if self.sidebar && (self.tab().doc.is_some() || self.split.is_split()) {
                body = body.child(sidebar::render_sidebar(self, &theme, cx));
            }
            body = body.child(viewport::render_workspace(self, &theme, cx));

            content = content.child(render_toolbar(self, &theme, window, cx));
            if let Some(sign_bar) = sign::render_bar(self, &theme, cx) {
                content = content.child(sign_bar);
            }
            if let Some(split_bar) = viewport::render_split_bar(self, &theme, cx) {
                content = content.child(split_bar);
            }
            content = content.child(body);
        }

        let mut root = div()
            .id("fpdf-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.canvas)
            .font_family(FONT_UI)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                let pdfs = home::pdf_paths(paths.paths());
                if !pdfs.is_empty() {
                    this.open_paths(&pdfs, window, cx);
                }
            }))
            .child(render_titlebar_chrome(self, &theme, window, show_tabs, cx))
            .child(content);

        // Floating in-document search bar (`Ctrl+F`)
        if let Some(search_bar) = overlays::render_doc_search(self, &theme, window, cx) {
            root = root.child(search_bar);
        }

        // Popover menus (Zoom, Pane document picker, Right-click context menu)
        if let Some(pop) = overlays::render_popover(self, &theme, window, cx) {
            root = root.child(pop);
        }

        // Signature creator modal
        if let Some(sign_modal) = sign::render_modal(self, &theme, cx) {
            root = root.child(sign_modal);
        }

        // Password modals (unlock / protect)
        if let Some(pw_modal) = password::render_overlay(self, &theme, window, cx) {
            root = root.child(pw_modal);
        }

        // Keyboard shortcuts cheat-sheet (`F1`)
        if let Some(shortcuts) = overlays::render_shortcuts(self, &theme, cx) {
            root = root.child(shortcuts);
        }

        // Unsaved-work confirmation dialog
        if let Some(confirm) = overlays::render_confirm(self, &theme, cx) {
            root = root.child(confirm);
        }

        // Global toast notifications (Undo / Reveal in Explorer / Warnings)
        if let Some(toast) = overlays::render_toast(self, &theme, cx) {
            root = root.child(toast);
        }

        // Separated Developer Diagnostics Overlay (`F12` / `Ctrl+Shift+D`)
        if let Some(diag_hud) = diagnostics::render_overlay(self, cx) {
            root = root.child(diag_hud);
        }

        self.diag.record_render_us(render_start.elapsed().as_micros() as u64);
        let _ = (DIVIDER, PANE_HEADER_H);
        root
    }
}

pub fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cfg = LaunchConfig::from_args_slice(&args);
    let (win_w, win_h) = cfg.size;
    let open_urls = ExternalOpenQueue::new();

    // Normal GUI launches participate in single-instance forwarding so opening another PDF
    // adds a tab in the existing window instead of spawning a second window. Headless
    // snapshot/scene runs (`--snap`, `--scene`) stay isolated and can run in parallel.
    let _instance_guard = if single_instance::should_use_single_instance(&args) {
        let resolved_pdfs = single_instance::resolve_launch_paths(&cfg.pdfs);
        cfg.pdfs = resolved_pdfs.clone();
        let queue_for_ipc = open_urls.clone();
        match single_instance::acquire_default(&resolved_pdfs, move |req| {
            queue_for_ipc.push(req.paths, req.activate);
        }) {
            Ok(AcquireOutcome::Forwarded) => return,
            Ok(AcquireOutcome::Primary(guard)) => Some(guard),
            Err(err) => {
                eprintln!("fpdf: single-instance IPC unavailable ({err}); continuing standalone");
                None
            }
        }
    } else {
        None
    };

    let app = Application::new().with_assets(icons::Icons);
    let url_queue = open_urls.clone();
    app.on_open_urls(move |urls| {
        let paths: Vec<String> = urls.iter().filter_map(|u| file_url_to_path(u)).collect();
        if paths.is_empty() {
            return;
        }
        url_queue.push(paths, true);
    });

    app.run(move |cx: &mut App| {
        cx.set_global(ActiveTheme(ThemeMode::Light));
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(win_w), px(win_h)), cx)),
            titlebar: Some(TitlebarOptions {
                title: Some(APP_TITLE.into()),
                appears_transparent: true,
                traffic_light_position: if cfg!(target_os = "macos") {
                    Some(point(px(12.0), px(12.0)))
                } else {
                    None
                },
            }),
            window_min_size: Some(size(px(860.0), px(520.0))),
            focus: true,
            show: true,
            app_id: Some(APP_TITLE.into()),
            ..Default::default()
        };

        let launch = cfg.clone();
        let urls = open_urls.clone();
        cx.open_window(opts, move |window, cx| cx.new(|cx| Viewer::new(launch, urls, window, cx)))
            .expect("open GPUI window");
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{ExternalOpenQueue, LaunchConfig, file_url_to_path};

    #[test]
    fn decodes_local_file_urls_for_macos_open_with() {
        assert_eq!(
            file_url_to_path("file:///Users/luca/Contratto%202026%20gi%C3%A0.pdf").as_deref(),
            Some("/Users/luca/Contratto 2026 gi\u{E0}.pdf")
        );
        assert_eq!(
            file_url_to_path("file://localhost/tmp/doc.pdf").as_deref(),
            Some("/tmp/doc.pdf")
        );
        assert_eq!(file_url_to_path("https://example.com/a.pdf"), None);
        assert_eq!(file_url_to_path("file://remote-host/share/a.pdf"), None);
    }

    #[test]
    fn external_open_queue_buffers_before_waker_and_wakes_after_attach() {
        let queue = ExternalOpenQueue::new();
        queue.push(vec!["early.pdf".into()], true);

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = wakes.clone();
        let initial = queue.attach_waker_and_take_initial(Some(Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::SeqCst);
        })));
        assert_eq!(initial, vec!["early.pdf".to_string()]);
        assert_eq!(wakes.load(Ordering::SeqCst), 0);

        // Subsequent IPC push wakes Viewer immediately and sets activate flag.
        queue.push(vec!["second.pdf".into(), "third.pdf".into()], true);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        let (paths, activate) = queue.take();
        assert_eq!(paths, vec!["second.pdf".to_string(), "third.pdf".to_string()]);
        assert!(activate);

        // Empty-path activation still wakes Viewer and requests focus.
        queue.push(Vec::new(), true);
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        let (paths, activate) = queue.take();
        assert!(paths.is_empty());
        assert!(activate);
    }

    #[test]
    fn launch_config_parses_pdfs_urls_and_snap_scene_flags() {
        let s = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let cfg = LaunchConfig::from_args_slice(&s(&[
            "one.pdf",
            "TWO.PDF",
            "file:///tmp/three%20doc.pdf",
            "--size",
            "1280x720",
        ]));
        assert_eq!(cfg.pdfs, vec!["one.pdf", "TWO.PDF", "/tmp/three doc.pdf"]);
        assert_eq!(cfg.size, (1280.0, 720.0));
        assert!(cfg.snap_out.is_none());
        assert!(cfg.scene.is_none());

        let snap = LaunchConfig::from_args_slice(&s(&["--snap=out.png", "--scene=home"]));
        assert_eq!(snap.snap_out.as_deref(), Some("out.png"));
        assert_eq!(snap.scene.as_deref(), Some("home"));
    }
}
