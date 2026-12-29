//! Each virtual band has its own weight scale. Keeping the partitions in sort
//! order lets the gallery's cursor, range selection and scrolling work unchanged.

use super::*;
pub(super) const BAND: usize = 12;

#[derive(Clone, Copy, Debug)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

fn partition(rect: Rect, weights: &[f64], cells: &mut Vec<Rect>) {
    if weights.len() <= 1 {
        if !weights.is_empty() {
            cells.push(rect);
        }
        return;
    }
    let total: f64 = weights.iter().sum();
    let mut left = weights[0];
    let mut split = 1;
    while split < weights.len() - 1 && left + weights[split] * 0.5 < total * 0.5 {
        left += weights[split];
        split += 1;
    }
    // Keep a small file reachable beside a huge outlier.
    let extent = rect.w.max(rect.h);
    let min = 48_f32.min(extent / 2.);
    let cut = (extent * (left / total) as f32)
        .round()
        .clamp(min, extent - min);
    let (a, b) = if rect.w >= rect.h {
        (
            Rect { w: cut, ..rect },
            Rect {
                x: rect.x + cut,
                w: rect.w - cut,
                ..rect
            },
        )
    } else {
        (
            Rect { h: cut, ..rect },
            Rect {
                y: rect.y + cut,
                h: rect.h - cut,
                ..rect
            },
        )
    };
    partition(a, &weights[..split], cells);
    partition(b, &weights[split..], cells);
}

impl Audit {
    pub(super) fn weight_band(
        &mut self,
        rows: Range<usize>,
        w: f32,
        h: f32,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let weights = rows
            .clone()
            .map(|row| self.entries[self.visible[row]].bytes.max(1) as f64)
            .collect::<Vec<_>>();
        let mut cells = Vec::with_capacity(weights.len());
        partition(
            Rect {
                x: 0.,
                y: 0.,
                w,
                h: h - 6.,
            },
            &weights,
            &mut cells,
        );
        div()
            .relative()
            .w(px(w))
            .h(px(h))
            .children(rows.zip(cells).map(|(row, rect)| {
                let index = self.visible[row];
                self.request_thumb(index, cx);
                self.weight_tile(row, index, rect, cx)
            }))
    }

    fn weight_tile(
        &self,
        row: usize,
        index: usize,
        rect: Rect,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let entry = &self.entries[index];
        let name = entry_label(&self.root, self.show_parent(), entry);
        let result = self.results.get(&index);
        let size = result.map_or_else(
            || format_bytes(entry.bytes),
            |out| {
                format!(
                    "{} → {}",
                    format_bytes(out.source_bytes),
                    format_bytes(out.bytes)
                )
            },
        );
        let mut tooltip = format!("{name} · {size}");
        if let Some(warning) = self.warnings.get(&index) {
            tooltip.push_str(&format!(" · {warning}"));
        }
        let selected = self.selected.contains(&index);
        let bounds = self.selection_bounds.clone();
        let audit = cx.weak_entity();
        let busy = self.media_commit_actions_disabled();
        let written = result.is_some();
        div()
            .id(("weight", index))
            .debug_selector(move || format!("weight-{index}"))
            .absolute()
            .left(px(rect.x))
            .top(px(rect.y))
            .w(px((rect.w - 3.).max(1.)))
            .h(px((rect.h - 3.).max(1.)))
            .rounded_md()
            .overflow_hidden()
            .bg(cx.theme().secondary)
            .on_prepaint(move |area, _, _| {
                bounds.borrow_mut().insert(index, area);
            })
            .on_click(cx.listener(move |audit, event, window, cx| {
                window.focus(&audit.focus, cx);
                if let Some(row) = audit.row_of(index) {
                    audit.click_row(row, event, cx);
                }
            }))
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .when_some(self.thumbs.get(&index), |tile, thumb| {
                tile.child(
                    img(thumb.clone())
                        .size_full()
                        .object_fit(gpui_kit::ObjectFit::Cover),
                )
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded_md()
                    .border_2()
                    .border_color(if selected {
                        cx.theme().primary
                    } else if self.cursor == row {
                        cx.theme().foreground
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.border_color(cx.theme().primary.opacity(0.85))),
            )
            .when(rect.w >= 35. && rect.h >= 36., |tile| {
                tile.child(
                    div()
                        .absolute()
                        .top(px(6.))
                        .left(px(6.))
                        .p_0p5()
                        .rounded_sm()
                        .bg(cx.theme().background.opacity(0.92))
                        .child(self.image_tick(index, cx)),
                )
            })
            .when_some(
                self.warnings.get(&index).filter(|_| rect.w >= 120.),
                |tile, reason| {
                    tile.child(
                        div()
                            .absolute()
                            .top_2()
                            .right_2()
                            .rounded_sm()
                            .px_1()
                            .bg(rgba(0x101218de))
                            .child(table::warning_badge(index, reason, cx)),
                    )
                },
            )
            .when_some(self.failures.get(&index), |tile, reason| {
                tile.child(
                    div()
                        .absolute()
                        .right_2()
                        .top_2()
                        .child(table::failure_badge(index, reason, false, cx)),
                )
            })
            .when(rect.w >= 65. && rect.h >= 58., |tile| {
                tile.child(
                    div()
                        .absolute()
                        .left(px(5.))
                        .bottom(px(5.))
                        .max_w(px(rect.w - 13.))
                        .rounded_sm()
                        .bg(rgba(0x101218de))
                        .flex()
                        .flex_col()
                        .px_1p5()
                        .py_0p5()
                        .text_color(rgb(0xffffff))
                        .text_size(px(11.))
                        .when(rect.w > 150. && rect.h > 88., |caption| {
                            caption.child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(name),
                            )
                        })
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .when_some(result, |label, out| {
                                    label.text_color(if out.grew() {
                                        cx.theme().yellow
                                    } else {
                                        cx.theme().green
                                    })
                                })
                                .child(size),
                        ),
                )
            })
            .context_menu(move |menu, _, _| {
                media::image_context_menu(audit.clone(), index, written, busy, menu)
            })
            .into_any_element()
    }
}

#[test]
fn weight_map_fills_the_band_in_order_and_keeps_outliers_reachable() {
    let area = Rect {
        x: 0.,
        y: 0.,
        w: 800.,
        h: 400.,
    };
    for weights in [
        vec![3., 1.],
        vec![1., 1e18, 1., 1., 1., 1., 1., 1., 1., 1., 1., 1.],
    ] {
        let mut cells = vec![];
        partition(area, &weights, &mut cells);
        assert_eq!(cells.len(), weights.len());
        assert_eq!(
            cells.iter().map(|c| c.w * c.h).sum::<f32>(),
            area.w * area.h
        );
        if weights.len() == 2 {
            assert_eq!(cells[0].w, 600.);
        }
        for (i, c) in cells.iter().enumerate() {
            assert!(c.w >= 32. && c.h >= 32.);
            for d in &cells[..i] {
                assert!(
                    c.x + c.w <= d.x || d.x + d.w <= c.x || c.y + c.h <= d.y || d.y + d.h <= c.y
                );
            }
        }
    }
}
