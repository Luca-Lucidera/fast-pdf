//! Virtualized thumbnail sidebar for the active document.
//!
//! Only renders cards intersecting the visible rail window (+ overscan), follows the current
//! page automatically, supports smooth mouse-wheel scrolling and a draggable scrollbar thumb.

use gpui::{
    Bounds, Context, CursorStyle, FontWeight, MouseButton, MouseDownEvent, ObjectFit,
    ScrollDelta, ScrollWheelEvent, SharedString, canvas, div, img, prelude::*, px,
};

use super::theme::{FONT_UI, SIDEBAR_W, THUMB_CARD_W, Theme};
use super::{DragMode, Viewer};
use crate::tab::{THUMB_LABEL_GAP, THUMB_LABEL_H, THUMB_PAD_TOP, THUMB_W};

pub fn render_sidebar(viewer: &Viewer, theme: &Theme, cx: &mut Context<Viewer>) -> impl IntoElement {
    let tab = viewer.tab();
    let rail_h = f32::from(viewer.sidebar_bounds.get().size.height).max(viewer.pane().vh).max(200.0);
    let max_ty = (tab.thumbs_h - rail_h).max(0.0);
    let ty = viewer.thumbs_y.clamp(0.0, max_ty);

    let a = tab.thumbs.partition_point(|tb| tb.y + tb.card_h < ty - 320.0);
    let mut i = a;
    let card_x = (SIDEBAR_W - 10.0 - THUMB_CARD_W) * 0.5;
    let img_x = (THUMB_CARD_W - THUMB_W) * 0.5;

    let mut cards = Vec::new();
    while i < tab.thumbs.len() && tab.thumbs[i].y < ty + rail_h + 420.0 {
        let tb = tab.thumbs[i];
        let selected = i == tab.current;
        let preview = tab.previews.get(i).and_then(|o| o.as_ref());
        let page_idx = i;

        let mut frame = div()
            .absolute()
            .left(px(img_x))
            .top(px(THUMB_PAD_TOP))
            .w(px(THUMB_W))
            .h(px(tb.img_h))
            .rounded(px(4.0))
            .overflow_hidden()
            .bg(if preview.is_some() { theme.surface } else { theme.page_placeholder })
            .border_color(if selected { theme.accent } else { theme.border });

        if selected {
            frame = frame.border_2();
        } else {
            frame = frame.border_1();
        }

        if let Some(px_img) = preview {
            frame = frame.child(
                img(px_img.render_image())
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            );
        }

        let num = div()
            .absolute()
            .left(px(0.0))
            .top(px(THUMB_PAD_TOP + tb.img_h + THUMB_LABEL_GAP))
            .w(px(THUMB_CARD_W))
            .h(px(THUMB_LABEL_H))
            .flex()
            .items_center()
            .justify_center()
            .font_family(FONT_UI)
            .text_size(px(11.0))
            .font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
            .text_color(if selected { theme.accent } else { theme.ink_muted })
            .child(format!("{}", i + 1));

        let card = div()
            .id(SharedString::from(format!("thumb-{i}")))
            .absolute()
            .left(px(card_x))
            .top(px(tb.y - ty))
            .w(px(THUMB_CARD_W))
            .h(px(tb.card_h))
            .rounded(px(8.0))
            .cursor(CursorStyle::PointingHand)
            .bg(if selected { theme.accent_soft } else { gpui::rgba(0x00000000) })
            .hover(|s| {
                if selected {
                    s.bg(theme.accent_soft)
                } else {
                    s.bg(theme.surface_hover)
                }
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.goto_page(page_idx, window, cx);
            }))
            .child(frame)
            .child(num);

        cards.push(card);
        i += 1;
    }

    // Optional slim scrollbar along the right edge of the rail.
    let scrollbar = if max_ty > 1.0 && tab.thumbs_h > 0.0 {
        let track_h = (rail_h - 12.0).max(20.0);
        let thumb_h = ((rail_h / tab.thumbs_h) * track_h).clamp(28.0, track_h);
        let thumb_y = 6.0 + (ty / max_ty) * (track_h - thumb_h);
        Some(
            div()
                .id("thumbs-scrollbar")
                .absolute()
                .right(px(3.0))
                .top(px(thumb_y))
                .w(px(5.0))
                .h(px(thumb_h))
                .rounded_full()
                .bg(theme.border)
                .hover(|s| s.bg(theme.ink_subtle))
                .cursor(CursorStyle::PointingHand)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.drag_mode = DragMode::ThumbScrollbar {
                            start_mouse_y: f32::from(ev.position.y),
                            start_ty: this.thumbs_y,
                        };
                        cx.notify();
                    }),
                ),
        )
    } else {
        None
    };

    let bounds_cell = viewer.sidebar_bounds.clone();
    let measure = canvas(
        move |bounds: Bounds<gpui::Pixels>, _, _| {
            bounds_cell.set(bounds);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0();

    let mut rail = div()
        .id("thumbnail-sidebar")
        .relative()
        .w(px(SIDEBAR_W))
        .h_full()
        .flex_shrink_0()
        .bg(theme.chrome)
        .border_r_1()
        .border_color(theme.hairline)
        .overflow_hidden()
        .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _, cx| {
            cx.stop_propagation();
            let dy = match ev.delta {
                ScrollDelta::Pixels(p) => -f32::from(p.y),
                ScrollDelta::Lines(l) => -l.y * 48.0,
            };
            this.scroll_sidebar_by(dy, cx);
        }))
        .child(measure)
        .children(cards);

    if let Some(sb) = scrollbar {
        rail = rail.child(sb);
    }

    rail
}
