//! Gallery tiles.

use super::toolbar::segment;
use super::*;
use table::{failure_badge, finding_chip, warning_badge};

/// The same words the list columns and the column picker use. The gallery used
/// to call the pixel count "Pixels" and the density "Bytes/pixel", so switching
/// view renamed two of the five things you can sort by.
const GALLERY_SORTS: [(Column, &str); 5] = [
    (Column::Name, "Name"),
    (Column::Format, "Format"),
    (Column::Pixels, "Size"),
    (Column::Density, "Bytes per pixel"),
    (Column::Weight, "File size"),
];

impl Audit {
    pub(super) fn gallery_sort_bar(&self, width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| "gallery-sort".into())
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(cx.theme().muted_foreground)
                    .child("SORT"),
            )
            .child(
                ButtonGroup::new("gallery-sort")
                    .small()
                    .compact()
                    .children(GALLERY_SORTS.iter().map(|(column, label)| {
                        let selected = self.sort.column == *column;
                        let label = if selected {
                            format!("{label} {}", if self.sort.descending { "↓" } else { "↑" })
                        } else {
                            (*label).to_string()
                        };
                        segment(format!("gallery-sort-{label}"), label, selected)
                            .disabled(self.converting)
                    }))
                    .on_click(cx.listener(|audit, clicked: &Vec<usize>, _, cx| {
                        if audit.converting {
                            return;
                        }
                        let Some((column, _)) =
                            clicked.first().and_then(|index| GALLERY_SORTS.get(*index))
                        else {
                            return;
                        };
                        audit.set_sort(*column, cx);
                    })),
            )
            .when(self.view == AuditView::WeightMap && width >= 550., |bar| {
                bar.child(div().flex_1()).child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .text_size(px(11.))
                        .child(if self.visible.len() > weight_map::BAND {
                            format!("File size · groups of {}", weight_map::BAND)
                        } else {
                            "Area by file size".into()
                        }),
                )
            })
    }

    pub(super) fn image_tick(&self, index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let entry = &self.entries[index];
        let ticked = self.selected.contains(&index);
        div()
            .debug_selector(move || format!("grid-checkbox-{index}"))
            .on_key_down(cx.listener(|_, event, _, cx| {
                if is_checkbox_activation_key(event) {
                    cx.stop_propagation();
                }
            }))
            .child(
                Checkbox::new(("tile-tick", index))
                    .accessibility_label(entry_label(&self.root, self.show_parent(), entry))
                    .checked(ticked)
                    .on_click(cx.listener(move |audit, _: &bool, _, cx| {
                        cx.stop_propagation();
                        if audit.converting {
                            return;
                        }
                        if !audit.selected.remove(&index) {
                            audit.selected.insert(index);
                        }
                        audit.selection_changed(cx);
                    })),
            )
    }

    /// One gallery tile: the picture, with its name and weight under it.
    pub(super) fn tile(
        &self,
        row: usize,
        index: usize,
        tile_size: f32,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let Some(entry) = self.entries.get(index) else {
            return div().id(("tile", row)).into_any_element();
        };
        let thumb = self.thumbs.get(&index).cloned();
        let ticked = self.selected.contains(&index);
        let has_result = self.results.contains_key(&index);
        let busy = self.media_commit_actions_disabled();
        let audit = cx.weak_entity();
        let selection_bounds = self.selection_bounds.clone();

        div()
            .id(("tile", row))
            .w(px(tile_size))
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded_lg()
            .bg(cx.theme().secondary)
            // Always bordered, in nothing, so arrowing onto a tile does not shunt
            // its contents a pixel down and right.
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .when(ticked, |tile| {
                tile.bg(cx.theme().list_active)
                    .border_color(cx.theme().list_active_border)
            })
            .when(row == self.cursor, |tile| {
                tile.border_color(cx.theme().muted_foreground)
            })
            .on_prepaint(move |bounds, _, _| {
                selection_bounds.borrow_mut().insert(index, bounds);
            })
            .hover(|style| style.bg(cx.theme().list_hover))
            .on_click(
                cx.listener(move |audit, event: &gpui_kit::ClickEvent, _, cx| {
                    if let Some(position) = audit.row_of(index) {
                        audit.click_row(position, event, cx);
                    }
                }),
            )
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(tile_size - 68.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .overflow_hidden()
                    .bg(cx.theme().background)
                    // A static file mark until the decode lands. Same rule as
                    // the list slot: loading reads as loading, not as a gap.
                    .when(thumb.is_none(), |slot| {
                        slot.child(
                            div()
                                .debug_selector(move || format!("thumb-placeholder-{index}"))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::File)
                                        .size_5()
                                        .text_color(cx.theme().muted_foreground.opacity(0.45)),
                                ),
                        )
                    })
                    .when_some(thumb, |slot, image| {
                        slot.child(
                            img(image)
                                .max_w(px(tile_size - 16.))
                                .max_h(px(tile_size - 68.)),
                        )
                    })
                    // The grid had no way to tick anything; the keyboard was the
                    // only route to a selection you could see in the list.
                    .child(
                        div()
                            .absolute()
                            .top(px(4.))
                            .left(px(4.))
                            .p_0p5()
                            .rounded_sm()
                            .bg(cx.theme().background.opacity(0.9))
                            .border_1()
                            .border_color(cx.theme().border)
                            .child(self.image_tick(index, cx)),
                    )
                    // One row owns the bottom of the picture. Both of these used
                    // to be positioned into the same band from opposite sides,
                    // and on a narrow tile the button was painted over the
                    // badge, hiding the word "extension".
                    .child(
                        div()
                            .absolute()
                            .bottom(px(4.))
                            .left(px(4.))
                            .right(px(4.))
                            .flex()
                            .items_end()
                            .justify_between()
                            .gap_1()
                            .when(entry.extension_lies(), |slot| {
                                slot.child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(cx.theme().background.opacity(0.9))
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(cx.theme().yellow)
                                        .child(format!(
                                            "actual {} ≠ extension",
                                            format_name(entry.format)
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .ml_auto()
                                    .debug_selector(move || format!("grid-compare-{index}"))
                                    .child(
                                        Button::new(("tile-compare", index))
                                            .small()
                                            .label("Compare")
                                            .tooltip("Compare this image with the current settings")
                                            .disabled(self.converting)
                                            .on_click(cx.listener(move |audit, _, _, cx| {
                                                cx.stop_propagation();
                                                if !audit.converting {
                                                    audit.open_compare(index, cx);
                                                }
                                            })),
                                    ),
                            ),
                    )
                    // The same word the table's Sirv column uses. The gallery used to
                    // show nothing at all, so switching to grid lost the diff.
                    .children(self.sync_label(entry, cx).map(|(label, colour)| {
                        div().absolute().top(px(4.)).right(px(4.)).child(
                            div()
                                .px_1()
                                .rounded_sm()
                                .bg(cx.theme().background.opacity(0.8))
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_size(px(10.))
                                .text_color(colour)
                                .child(label),
                        )
                    })),
            )
            .child(
                div()
                    .w_full()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(12.))
                    .text_color(cx.theme().foreground)
                    .child(entry_label(&self.root, self.show_parent(), entry)),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(cx.theme().muted_foreground)
                            // A converted tile prints before → after and drops
                            // the pixel count. All three plus a finding chip
                            // did not fit a 168px tile, and the ellipsis fell
                            // on the new size, which is the one thing the run
                            // was for.
                            .child(match self.results.get(&index) {
                                Some(result) => format!(
                                    "{} → {}",
                                    format_bytes(result.source_bytes),
                                    format_bytes(result.bytes)
                                ),
                                None => {
                                    format!(
                                        "{}×{} · {}",
                                        entry.width,
                                        entry.height,
                                        format_bytes(entry.bytes)
                                    )
                                }
                            }),
                    )
                    // The same verdict the list's Result column gives, in the
                    // same three colours. A tile printed the two byte figures
                    // and left the reader to divide them.
                    .children(self.results.get(&index).map(|converted| {
                        let grew = converted.grew();
                        let percent = converted.saving_percent();
                        let unchanged = !grew && percent < 0.5;
                        div()
                            .flex_shrink_0()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if grew {
                                cx.theme().yellow
                            } else if unchanged {
                                cx.theme().muted_foreground
                            } else {
                                cx.theme().green
                            })
                            .child(if grew {
                                "larger".to_string()
                            } else if unchanged {
                                "0%".to_string()
                            } else {
                                format!("−{percent:.0}%")
                            })
                    }))
                    // The same word the list uses. A tile showing `0.14 B/px`
                    // asked you to know the bands by heart, and it was taking
                    // the room the file size needed to print in full.
                    .children(
                        Finding::Heavy
                            .holds(entry)
                            .then(|| finding_chip("heavy", cx)),
                    )
                    .children(
                        entry
                            .extension_lies()
                            .then(|| finding_chip("mislabelled", cx)),
                    )
                    .children(
                        self.warnings
                            .get(&index)
                            .map(|reason| warning_badge(index, reason, cx)),
                    )
                    // A tile has no result column, so the run's verdict for this
                    // file goes where its size does. Only the word fits here; the
                    // reason is on hover.
                    .children(
                        self.failures
                            .get(&index)
                            .map(|reason| failure_badge(index, reason, false, cx)),
                    ),
            )
            .context_menu(move |menu, _, _| {
                media::image_context_menu(audit.clone(), index, has_result, busy, menu)
            })
            .into_any_element()
    }
}
