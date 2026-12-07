//! Continuous tiled PDF viewport, Windows-style split workspace, pane headers, draggable
//! split divider, snap-zone drag overlay, and interactive scrollbars.

use gpui::{
    Bounds, Context, CursorStyle, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent,
    ObjectFit, ScrollDelta, ScrollWheelEvent, SharedString, canvas, div, img, prelude::*, px, rgb,
    rgba,
};

use super::icons;
use super::overlays::Popover;
use super::sign;
use super::text_select;
use super::theme::{FONT_UI, Theme, icon, tooltip};
use super::{DragMode, Viewer};
use crate::engine::TILE;
use crate::split::{self, DIVIDER, PANE_HEADER_H, SnapZone, SplitLayout};
use crate::tab::{DocTab, Fit};

pub const SPLIT_BAR_H: f32 = 34.0;

/// Header strip of a split pane: side badge, clickable document picker dropdown, readout, and explicit close.
fn pane_header(viewer: &Viewer, theme: &Theme, pane_idx: usize, tab: &DocTab, cx: &mut Context<Viewer>) -> impl IntoElement {
    let focused = pane_idx == viewer.split.focused;
    let title = if tab.clone_of.is_some() {
        format!("{} (vista 2)", tab.title())
    } else {
        tab.title()
    };
    let side_label = match (viewer.split.layout, pane_idx) {
        (SplitLayout::Horizontal, 0) => "Sopra",
        (SplitLayout::Horizontal, _) => "Sotto",
        (_, 0) => "Sinistra",
        _ => "Destra",
    };
    let failed = tab.error.is_some() && tab.doc.is_none();
    let mark_color = if failed {
        theme.danger
    } else if focused && tab.doc.is_some() {
        theme.accent
    } else {
        theme.ink_subtle
    };

    let mut header = div()
        .id(SharedString::from(format!("pane-head-{pane_idx}")))
        .relative()
        .w_full()
        .h(px(PANE_HEADER_H + 6.0))
        .px(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .bg(if focused { theme.toolbar } else { theme.chrome })
        .border_b_1()
        .border_color(theme.hairline)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                this.focus_pane(pane_idx, window, cx);
            }),
        )
        .child(
            div()
                .px(px(6.0))
                .py(px(1.5))
                .rounded(px(4.5))
                .bg(if focused { theme.accent_soft } else { theme.well })
                .font_family(FONT_UI)
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if focused { theme.accent } else { theme.ink_subtle })
                .whitespace_nowrap()
                .child(side_label),
        )
        .child(
            div()
                .id(SharedString::from(format!("pane-pick-{pane_idx}")))
                .h(px(24.0))
                .max_w(px(300.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .bg(theme.surface)
                .border_1()
                .border_color(theme.hairline)
                .hover(|s| s.border_color(theme.accent_border).bg(theme.surface_hover))
                .cursor(CursorStyle::PointingHand)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .tooltip(tooltip("Scegli quale documento mostrare in questo pannello", None))
                .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.focus_pane(pane_idx, window, cx);
                    let pos = ev.position();
                    let next = Popover::PanePicker {
                        pane: pane_idx,
                        x: f32::from(pos.x) - 24.0,
                        y: f32::from(pos.y) + 16.0,
                    };
                    this.overlays.popover = if matches!(this.overlays.popover, Some(Popover::PanePicker { pane, .. }) if pane == pane_idx) {
                        None
                    } else {
                        Some(next)
                    };
                    cx.notify();
                }))
                .child(icon(icons::FILE_TEXT, px(12.5), mark_color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(FONT_UI)
                        .text_size(px(12.0))
                        .font_weight(if focused { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                        .text_color(if focused { theme.ink } else { theme.ink_muted })
                        .child(title),
                )
                .child(icon(icons::CHEVRON_DOWN, px(12.0), theme.ink_subtle)),
        )
        .child(div().flex_1());

    if tab.doc.is_some() {
        header = header.child(
            div()
                .font_family(FONT_UI)
                .text_size(px(11.0))
                .text_color(theme.ink_muted)
                .whitespace_nowrap()
                .child(format!("Pag. {} / {}  \u{00B7}  {:.0}%", tab.current + 1, tab.page_count().max(1), tab.zoom * 100.0)),
        );
    }

    header = header.child(
        div()
            .id(SharedString::from(format!("pane-close-{pane_idx}")))
            .h(px(23.0))
            .px(px(7.0))
            .rounded(px(5.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .cursor(CursorStyle::PointingHand)
            .hover(|s| s.bg(theme.surface_hover))
            .tooltip(tooltip("Chiudi questo pannello (il file resta aperto nelle schede)", None))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.close_pane(pane_idx, window, cx);
            }))
            .child(icon(icons::X, px(12.0), theme.ink_muted))
            .child(
                div()
                    .font_family(FONT_UI)
                    .text_size(px(11.0))
                    .text_color(theme.ink_muted)
                    .whitespace_nowrap()
                    .child("Chiudi pannello"),
            ),
    );

    if focused {
        header = header.child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(px(2.0))
                .bg(theme.accent),
        );
    }

    header
}

/// Interactive PDF viewport of pane `pane_idx`.
fn pane_viewport(viewer: &Viewer, theme: &Theme, pane_idx: usize, tab: &DocTab, cx: &mut Context<Viewer>) -> impl IntoElement {
    let slot = &viewer.split.panes[pane_idx];
    let dpr = tab.layout.dpr.max(0.25);
    let can_pan = tab.layout.w as f32 / dpr > slot.vw + 1.0 || tab.layout.h as f32 / dpr > slot.vh + 1.0;

    let vp_cursor = sign::viewport_cursor(viewer, tab)
        .or_else(|| text_select::viewport_cursor(viewer, pane_idx, tab))
        .unwrap_or_else(|| {
            if matches!(viewer.drag_mode, DragMode::Pan { pane, .. } if pane == pane_idx) {
                CursorStyle::ClosedHand
            } else if can_pan && tab.doc.is_some() {
                CursorStyle::OpenHand
            } else {
                CursorStyle::Arrow
            }
        });

    let bounds_cell = viewer.pane_bounds[pane_idx].clone();
    let measure = canvas(
        move |bounds: Bounds<gpui::Pixels>, _, _| {
            bounds_cell.set(bounds);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0();

    let mut vp = div()
        .id(SharedString::from(format!("viewport-{pane_idx}")))
        .relative()
        .w_full()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .bg(theme.canvas)
        .overflow_hidden()
        .cursor(vp_cursor)
        .on_scroll_wheel(cx.listener(move |this, ev: &ScrollWheelEvent, window, cx| {
            cx.stop_propagation();
            this.focus_pane(pane_idx, window, cx);
            let ctrl = ev.modifiers.control || ev.modifiers.platform;
            let bounds = this.pane_bounds[pane_idx].get();
            let lx = (f32::from(ev.position.x) - f32::from(bounds.origin.x)).max(0.0);
            let ly = (f32::from(ev.position.y) - f32::from(bounds.origin.y)).max(0.0);
            if ctrl {
                let (dy, precise) = match ev.delta {
                    ScrollDelta::Pixels(p) => (f32::from(p.y), true),
                    ScrollDelta::Lines(l) => (l.y, false),
                };
                if dy != 0.0 {
                    let f = if precise { (dy * 0.004).exp() } else { 1.12f32.powf(dy.signum()) };
                    this.zoom_pane_by_factor(pane_idx, f, Some((lx, ly)), window, cx);
                }
            } else {
                let (dx, dy) = match ev.delta {
                    ScrollDelta::Pixels(p) => (-f32::from(p.x), -f32::from(p.y)),
                    ScrollDelta::Lines(l) => (-l.x * 56.0, -l.y * 56.0),
                };
                if ev.modifiers.shift && dx == 0.0 && dy != 0.0 {
                    this.scroll_pane_by(pane_idx, dy, 0.0, window, cx);
                } else {
                    this.scroll_pane_by(pane_idx, dx, dy, window, cx);
                }
            }
        }))
        .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
            let bounds = this.pane_bounds[pane_idx].get();
            let lx = f32::from(ev.position.x) - f32::from(bounds.origin.x);
            let ly = f32::from(ev.position.y) - f32::from(bounds.origin.y);
            let mut changed = sign::on_viewport_hover(this, pane_idx, lx, ly);
            changed |= text_select::on_viewport_hover(this, pane_idx, lx, ly);
            if changed {
                cx.notify();
            }
        }))
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.overlays.popover = None;
                if matches!(this.drag_mode, DragMode::SelectText { .. }) {
                    text_select::on_drag_up(this);
                }
                this.focus_pane(pane_idx, window, cx);
                let Some(tab) = this.tabs.get(this.split.panes[pane_idx].tab_id) else { return };
                if tab.doc.is_none() {
                    return;
                }
                this.drag_mode = DragMode::Pan {
                    pane: pane_idx,
                    start_mouse: (f32::from(ev.position.x), f32::from(ev.position.y)),
                    start_scroll: (tab.sx, tab.sy),
                };
                cx.notify();
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.focus_pane(pane_idx, window, cx);
                let bounds = this.pane_bounds[pane_idx].get();
                let lx = f32::from(ev.position.x) - f32::from(bounds.origin.x);
                let ly = f32::from(ev.position.y) - f32::from(bounds.origin.y);
                let hit_page = this
                    .tabs
                    .get(this.split.panes[pane_idx].tab_id)
                    .and_then(|t| text_select::page_point(t, lx, ly, true))
                    .map(|(p, _, _)| p);
                this.overlays.popover = Some(Popover::ContextMenu {
                    pane: pane_idx,
                    page: hit_page,
                    x: f32::from(ev.position.x),
                    y: f32::from(ev.position.y),
                });
                cx.notify();
            }),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                this.overlays.popover = None;
                this.focus_root(window);
                this.focus_pane(pane_idx, window, cx);
                let bounds = this.pane_bounds[pane_idx].get();
                let lx = f32::from(ev.position.x) - f32::from(bounds.origin.x);
                let ly = f32::from(ev.position.y) - f32::from(bounds.origin.y);
                let mx = f32::from(ev.position.x);
                let my = f32::from(ev.position.y);

                if sign::on_viewport_mouse_down(this, pane_idx, lx, ly, mx, my, cx) {
                    return;
                }
                if text_select::on_viewport_mouse_down(
                    this,
                    pane_idx,
                    lx,
                    ly,
                    ev.click_count,
                    ev.modifiers.shift,
                    cx,
                ) {
                    return;
                }

                let pane = this.pane_at(pane_idx);
                let Some(tab) = this.tabs.get_mut(this.split.panes[pane_idx].tab_id) else { return };
                if tab.doc.is_none() {
                    return;
                }
                if ev.click_count == 2 {
                    if tab.fit != Fit::None || tab.zoom < 1.4 {
                        tab.fit = Fit::None;
                        tab.zoom_to(&pane, (tab.zoom * 1.75).clamp(1.25, 3.0), Some((lx, ly)));
                    } else {
                        tab.set_fit(&pane, Fit::Width);
                    }
                    this.sync_after_view_change(window, cx);
                    return;
                }
                this.drag_mode = DragMode::Pan {
                    pane: pane_idx,
                    start_mouse: (mx, my),
                    start_scroll: (tab.sx, tab.sy),
                };
                cx.notify();
            }),
        )
        .child(measure);

    if tab.doc.is_none() {
        let (title_msg, sub_msg, is_err) = match (&tab.loading, &tab.error) {
            (_, Some(e)) => ("Impossibile aprire il documento".to_string(), e.clone(), true),
            (Some(name), _) => (format!("Apertura di {name}\u{2026}"), "Preparazione delle pagine in corso".to_string(), false),
            _ if viewer.split.is_split() => (
                "Pannello disponibile".to_string(),
                "Scegli una scheda aperta, trascinala qui oppure apri un altro PDF.".to_string(),
                false,
            ),
            _ => (
                "Nessun documento aperto".to_string(),
                "Apri un file PDF dal computer o trascinalo direttamente in questa finestra.".to_string(),
                false,
            ),
        };

        let mut empty = div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.0))
            .px(px(28.0))
            .child(
                div()
                    .size(px(52.0))
                    .rounded(px(14.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if is_err { theme.danger_soft } else { theme.surface })
                    .border_1()
                    .border_color(if is_err { theme.danger } else { theme.hairline })
                    .child(icon(icons::FILE_TEXT, px(22.0), if is_err { theme.danger } else { theme.accent })),
            )
            .child(
                div()
                    .font_family(FONT_UI)
                    .text_size(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if is_err { theme.danger } else { theme.ink })
                    .child(title_msg),
            )
            .child(
                div()
                    .max_w(px(380.0))
                    .text_center()
                    .font_family(FONT_UI)
                    .text_size(px(13.0))
                    .text_color(theme.ink_muted)
                    .child(sub_msg),
            );

        if tab.loading.is_none() {
            let is_split = viewer.split.is_split();
            empty = empty.child(
                div()
                    .id(SharedString::from(format!("empty-open-{pane_idx}")))
                    .mt(px(4.0))
                    .h(px(34.0))
                    .px(px(16.0))
                    .rounded(px(8.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .cursor(CursorStyle::PointingHand)
                    .bg(theme.accent)
                    .hover(|s| s.bg(theme.accent_hover))
                    .font_family(FONT_UI)
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xFFFFFF))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if is_split {
                            this.open_dialog_in(pane_idx, window, cx);
                        } else {
                            this.open_dialog(cx);
                        }
                    }))
                    .child(icon(icons::FOLDER_OPEN, px(15.0), rgb(0xFFFFFF)))
                    .child(if is_split { "Apri PDF in questo pannello" } else { "Apri un PDF" }),
            );
        }

        return vp.child(empty);
    }

    let sx = tab.sx;
    let sy = tab.sy;
    let s_px = tab.layout.scale_q as f32 / 1000.0;
    let tile = TILE as f32;
    let mut layer: Vec<gpui::AnyElement> = Vec::with_capacity(tab.show.len() + tab.old.len() + (tab.vis.1 - tab.vis.0) + 8);

    // 1. Page paper sheets + low-res preview fallback
    for n in tab.vis.0..tab.vis.1 {
        let Some(b) = tab.layout.pages.get(n) else { continue };
        let x = b.x as f32 / dpr - sx;
        let y = b.y as f32 / dpr - sy;
        let w = b.w as f32 / dpr;
        let h = b.h as f32 / dpr;
        let preview = tab.previews.get(n).and_then(|o| o.as_ref());

        let mut page_el = div()
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(w))
            .h(px(h))
            .rounded(px(2.0))
            .overflow_hidden()
            .bg(if preview.is_some() { rgba(0x00000000) } else { theme.page_placeholder })
            .border_1()
            .border_color(theme.border)
            .shadow(theme.page_shadow());

        if let Some(p_img) = preview {
            page_el = page_el.child(
                img(p_img.render_image())
                    .size_full()
                    .object_fit(ObjectFit::Fill),
            );
        }
        layer.push(page_el.into_any_element());
    }

    // 2. Previous-zoom stand-in tiles while new zoom tiles rasterize
    for o in &tab.old {
        let Some(b) = tab.layout.pages.get(o.page) else { continue };
        let x = (b.x as f32 + o.rect[0] * s_px) / dpr - sx;
        let y = (b.y as f32 + o.rect[1] * s_px) / dpr - sy;
        let w = o.rect[2] * s_px / dpr;
        let h = o.rect[3] * s_px / dpr;
        layer.push(
            div()
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(w))
                .h(px(h))
                .child(
                    img(o.pixels.render_image())
                        .size_full()
                        .object_fit(ObjectFit::Fill),
                )
                .into_any_element(),
        );
    }

    // 3. Crisp 512px GPU tiles at exact current scale
    for st in &tab.show {
        let Some(b) = tab.layout.pages.get(st.page as usize) else { continue };
        let x = (b.x as f32 + st.tx as f32 * tile) / dpr - sx;
        let y = (b.y as f32 + st.ty as f32 * tile) / dpr - sy;
        let w = st.w as f32 / dpr;
        let h = st.h as f32 / dpr;
        layer.push(
            div()
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(w))
                .h(px(h))
                .child(
                    img(st.pixels.render_image())
                        .size_full()
                        .object_fit(ObjectFit::Fill),
                )
                .into_any_element(),
        );
    }

    // 4. Placed signatures on visible pages
    sign::append_page_overlays(viewer, theme, tab, sx, sy, &mut layer, cx);

    // 4b. Text selection highlights + floating quick-copy pill
    text_select::append_page_overlays(viewer, theme, pane_idx, tab, sx, sy, &mut layer, cx);

    // 5. Sleek vertical scrollbar for effortless long-document scrubbing
    let content_h = tab.layout.h as f32 / dpr;
    let vh = slot.vh.max(1.0);
    let max_sy = (content_h - vh).max(0.0);
    if max_sy > 1.0 && content_h > 0.0 {
        let track_h = (vh - 16.0).max(24.0);
        let thumb_h = ((vh / content_h) * track_h).clamp(32.0, track_h);
        let thumb_y = 8.0 + (sy.clamp(0.0, max_sy) / max_sy) * (track_h - thumb_h);
        layer.push(
            div()
                .id(SharedString::from(format!("vp-scroll-v-{pane_idx}")))
                .absolute()
                .right(px(5.0))
                .top(px(thumb_y))
                .w(px(7.0))
                .h(px(thumb_h))
                .rounded_full()
                .bg(rgba(0x5A637355))
                .hover(|s| s.bg(rgba(0x5A637399)))
                .cursor(CursorStyle::PointingHand)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        let start_sy = this.tabs.get(this.split.panes[pane_idx].tab_id).map(|t| t.sy).unwrap_or(0.0);
                        this.drag_mode = DragMode::ScrollbarV {
                            pane: pane_idx,
                            start_mouse_y: f32::from(ev.position.y),
                            start_sy,
                        };
                        cx.notify();
                    }),
                )
                .into_any_element(),
        );
    }

    vp = vp.children(layer);
    vp
}

fn pane_column(viewer: &Viewer, theme: &Theme, pane_idx: usize, frame: [f32; 4], cx: &mut Context<Viewer>) -> impl IntoElement {
    let mut col = div()
        .id(SharedString::from(format!("pane-{pane_idx}")))
        .flex()
        .flex_col()
        .min_w_0()
        .min_h_0()
        .overflow_hidden();

    col = match (viewer.split.layout, pane_idx) {
        (SplitLayout::Vertical, 0) => col.w(px(frame[2])).h_full().flex_shrink_0(),
        (SplitLayout::Horizontal, 0) => col.h(px(frame[3])).w_full().flex_shrink_0(),
        (SplitLayout::Horizontal, _) => col.flex_1().w_full(),
        _ => col.flex_1().h_full(),
    };

    let Some(tab) = viewer.tabs.get(viewer.split.panes[pane_idx].tab_id) else {
        return col;
    };

    if viewer.split.is_split() {
        col = col.child(pane_header(viewer, theme, pane_idx, tab, cx));
    }
    col.child(pane_viewport(viewer, theme, pane_idx, tab, cx))
}

fn split_divider(viewer: &Viewer, theme: &Theme, cx: &mut Context<Viewer>) -> impl IntoElement {
    let vertical = viewer.split.layout == SplitLayout::Vertical;
    let grabbed = viewer.split.resizing();

    let mut handle = div()
        .id("split-divider")
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .bg(if grabbed { theme.accent } else { theme.hairline })
        .hover(|s| s.bg(if grabbed { theme.accent } else { theme.accent_border }))
        .cursor(if vertical { CursorStyle::ResizeLeftRight } else { CursorStyle::ResizeUpDown })
        .tooltip(tooltip("Trascina per ridimensionare \u{00B7} Doppio clic per 50/50", None))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                if ev.click_count >= 2 {
                    if this.split.reset_ratio() {
                        this.tabs.mark_refit();
                        this.sync_after_view_change(window, cx);
                    }
                    return;
                }
                this.split.resize_begin();
                this.drag_mode = DragMode::SplitDivider {
                    start_mouse: (f32::from(ev.position.x), f32::from(ev.position.y)),
                };
                cx.notify();
            }),
        );

    if vertical {
        handle = handle
            .w(px(DIVIDER))
            .h_full()
            .child(div().w(px(2.0)).h(px(32.0)).rounded_full().bg(if grabbed { rgb(0xFFFFFF) } else { theme.border }));
    } else {
        handle = handle
            .h(px(DIVIDER))
            .w_full()
            .child(div().h(px(2.0)).w(px(32.0)).rounded_full().bg(if grabbed { rgb(0xFFFFFF) } else { theme.border }));
    }

    handle
}

fn snap_overlay(viewer: &Viewer, theme: &Theme, hover: Option<SnapZone>) -> impl IntoElement {
    let [_, _, w, h] = viewer.split.area;
    let zones = match hover {
        Some(SnapZone::Top | SnapZone::Bottom) => [SnapZone::Top, SnapZone::Bottom],
        _ => [SnapZone::Left, SnapZone::Right],
    };
    let inset = 12.0;

    let mut overlay = div()
        .id("snap-overlay")
        .absolute()
        .inset_0()
        .bg(theme.scrim)
        .child(
            div()
                .absolute()
                .top(px(16.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .px(px(14.0))
                        .py(px(6.0))
                        .rounded_full()
                        .bg(theme.surface)
                        .border_1()
                        .border_color(theme.border)
                        .shadow(theme.card_shadow())
                        .font_family(FONT_UI)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.ink)
                        .child("Rilascia su un lato per affiancare il documento"),
                ),
        );

    for zone in zones {
        let [x, y, zw, zh] = split::zone_frame(zone, w, h);
        let hot = hover == Some(zone);
        overlay = overlay.child(
            div()
                .absolute()
                .left(px(x + inset))
                .top(px(y + inset))
                .w(px((zw - 2.0 * inset).max(0.0)))
                .h(px((zh - 2.0 * inset).max(0.0)))
                .rounded(px(12.0))
                .flex()
                .items_center()
                .justify_center()
                .bg(if hot { rgba(0x1E5AA838) } else { rgba(0x1E5AA812) })
                .border_2()
                .border_color(if hot { theme.accent } else { theme.accent_border })
                .child(
                    div()
                        .px(px(14.0))
                        .py(px(6.0))
                        .rounded_full()
                        .bg(if hot { theme.accent } else { theme.surface })
                        .border_1()
                        .border_color(if hot { theme.accent } else { theme.border })
                        .font_family(FONT_UI)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if hot { rgb(0xFFFFFF) } else { theme.ink })
                        .child(zone.label()),
                ),
        );
    }

    overlay
}

/// Slim split-view control strip shown above split panes so the main toolbar never jumps.
pub fn render_split_bar(viewer: &Viewer, theme: &Theme, cx: &mut Context<Viewer>) -> Option<impl IntoElement> {
    if !viewer.split.is_split() {
        return None;
    }
    let sync_on = viewer.split.sync_scroll;
    let layout_lbl = viewer.split.layout.label();

    Some(
        div()
            .id("split-control-bar")
            .w_full()
            .h(px(SPLIT_BAR_H))
            .px(px(14.0))
            .bg(theme.chrome)
            .border_b_1()
            .border_color(theme.hairline)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon(
                        if viewer.split.layout == SplitLayout::Vertical {
                            icons::SPLIT_VERTICAL
                        } else {
                            icons::SPLIT_HORIZONTAL
                        },
                        px(13.5),
                        theme.accent,
                    ))
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.ink)
                            .child(format!("Vista {layout_lbl}")),
                    )
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(11.5))
                            .text_color(theme.ink_muted)
                            .child("Usa il menu sul nome del pannello per scegliere quale PDF mostrare"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("sp-swap")
                            .h(px(24.0))
                            .px(px(9.0))
                            .rounded(px(6.0))
                            .bg(theme.surface)
                            .border_1()
                            .border_color(theme.hairline)
                            .hover(|s| s.bg(theme.surface_hover))
                            .cursor(CursorStyle::PointingHand)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .tooltip(tooltip("Scambia i documenti tra i due pannelli", None))
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.swap_panes(window, cx);
                            }))
                            .child(icon(icons::SWAP, px(12.5), theme.ink_muted))
                            .child(div().font_family(FONT_UI).text_size(px(11.5)).text_color(theme.ink).child("Scambia")),
                    )
                    .child(
                        div()
                            .id("sp-sync")
                            .h(px(24.0))
                            .px(px(9.0))
                            .rounded(px(6.0))
                            .bg(if sync_on { theme.accent_soft } else { theme.surface })
                            .border_1()
                            .border_color(if sync_on { theme.accent } else { theme.hairline })
                            .hover(|s| if sync_on { s.bg(theme.accent_soft) } else { s.bg(theme.surface_hover) })
                            .cursor(CursorStyle::PointingHand)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .tooltip(tooltip("Scorri entrambi i pannelli insieme", None))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.split.toggle_sync();
                                cx.notify();
                            }))
                            .child(icon(icons::LINK, px(12.5), if sync_on { theme.accent } else { theme.ink_muted }))
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(11.5))
                                    .font_weight(if sync_on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                    .text_color(if sync_on { theme.accent } else { theme.ink })
                                    .child("Sincronizza"),
                            ),
                    )
                    .child(
                        div()
                            .id("sp-exit")
                            .h(px(24.0))
                            .px(px(9.0))
                            .rounded(px(6.0))
                            .bg(theme.surface)
                            .border_1()
                            .border_color(theme.hairline)
                            .hover(|s| s.bg(theme.surface_hover))
                            .cursor(CursorStyle::PointingHand)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .tooltip(tooltip("Torna a vista singola", Some("Ctrl+\\")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.set_split(SplitLayout::Single, window, cx);
                            }))
                            .child(icon(icons::SPLIT_SINGLE, px(12.5), theme.ink_muted))
                            .child(div().font_family(FONT_UI).text_size(px(11.5)).text_color(theme.ink).child("Vista singola")),
                    ),
            ),
    )
}

/// Renders the workspace area (single or split panes + divider + snap-zone overlay).
pub fn render_workspace(viewer: &Viewer, theme: &Theme, cx: &mut Context<Viewer>) -> impl IntoElement {
    let frames = viewer.split.frames();
    let stacked = viewer.split.layout == SplitLayout::Horizontal;

    let bounds_cell = viewer.workspace_bounds.clone();
    let measure = canvas(
        move |bounds: Bounds<gpui::Pixels>, _, _| {
            bounds_cell.set(bounds);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0();

    let mut ws = div()
        .id("workspace")
        .relative()
        .flex()
        .flex_1()
        .h_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .child(measure);

    ws = if stacked { ws.flex_col() } else { ws.flex_row() };
    ws = ws.child(pane_column(viewer, theme, 0, frames.panes[0], cx));

    if viewer.split.is_split() {
        ws = ws
            .child(split_divider(viewer, theme, cx))
            .child(pane_column(viewer, theme, 1, frames.panes[1], cx));
    }

    if let Some(hover) = viewer.split.snap_overlay() {
        ws = ws.child(snap_overlay(viewer, theme, hover));
    }

    ws
}
