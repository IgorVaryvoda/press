//! Test encodes only live for the inspected row. The worker shares a single
//! prepared source across qualities and publishes the current setting first.
use super::*;
use convert::Failure;
use futures::channel::mpsc;

const QUALITIES: [Quality; 4] = [
    Quality(Some(40.)),
    Quality(Some(60.)),
    Quality(Some(80.)),
    Quality(Some(90.)),
];
const DISPLAY_EDGE: u32 = 2048;

#[derive(PartialEq, Clone)]
struct Request {
    dataset: u64,
    index: usize,
    format: Format,
    edge: MaxEdge,
    speed: u8,
    custom: Option<Quality>,
    replaced: bool,
}

struct Picture {
    image: Arc<RenderImage>,
    bytes: u64,
    width: f32,
    height: f32,
    scaled: bool,
    warning: Option<convert::Warning>,
}

impl Picture {
    // Limit resident display textures, never the pixels sent to the encoder.
    fn new(image: &image::DynamicImage, bytes: u64, warning: Option<convert::Warning>) -> Self {
        let scaled = image.width().max(image.height()) > DISPLAY_EDGE;
        let rgba = if scaled {
            image.thumbnail(DISPLAY_EDGE, DISPLAY_EDGE).into_rgba8()
        } else {
            image.to_rgba8()
        };
        Self {
            bytes,
            scaled,
            warning,
            width: rgba.width() as f32,
            height: rgba.height() as f32,
            image: thumbs::drawable(rgba),
        }
    }
}

enum Update {
    Source(Picture, Format),
    Sample(Quality, Result<Picture, Failure>),
    Failed(Failure),
}

#[derive(Default)]
pub(super) struct Strip {
    pub(super) previous_sidebar: bool,
    request: Option<Request>,
    running: Option<Arc<AtomicBool>>,
    original: Option<Picture>,
    resolved: Option<Format>,
    error: Option<Failure>,
    samples: Vec<(Quality, Result<Picture, Failure>)>,
    zoom: usize,
    pan: (f32, f32),
    drag: Option<(f32, f32)>,
    pane: Rc<Cell<gpui_kit::Size<gpui_kit::Pixels>>>,
}

fn encode_strip(
    request: Request,
    path: PathBuf,
    selected: Quality,
    stop: &AtomicBool,
    tx: &mpsc::UnboundedSender<Update>,
) -> Result<(), Failure> {
    let source = convert::prepare(&path, request.edge)?;
    let format = convert::resolve_prepared(&source, &path, request.format)?;
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    let original = Picture::new(&source.image, source.identity.bytes, None);
    if !source.identity.matches_path(&path) {
        return Err(Failure::SourceChanged);
    }
    if tx.unbounded_send(Update::Source(original, format)).is_err() {
        return Ok(());
    }
    for q in std::iter::once(selected).chain(QUALITIES.into_iter().filter(|q| *q != selected)) {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let sample = compare::preview_prepared(&source, &path, request.format, q, request.speed)
            .map(|preview| Picture::new(&preview.image, preview.bytes, preview.warning));
        if !source.identity.matches_path(&path) {
            return Err(Failure::SourceChanged);
        }
        if tx.unbounded_send(Update::Sample(q, sample)).is_err() || format == Format::Png {
            break;
        }
    }
    Ok(())
}

impl Audit {
    fn strip_request(&self) -> Option<Request> {
        if self.view != AuditView::TestStrip
            || self.compare.is_some()
            || self.sirv_split_shown()
            || self.media_commit_actions_disabled()
            || self.restoring
        {
            return None;
        }
        let index = self.entry_at(self.cursor)?;
        Some(Request {
            index,
            dataset: self.dataset_generation,
            format: self.format,
            edge: self.max_edge,
            speed: crate::avif::speed(),
            custom: (!QUALITIES.contains(&self.quality)).then_some(self.quality),
            replaced: self.results.contains_key(&index)
                && matches!(self.conversion_destination, Some((Output::Replace, _))),
        })
    }

    pub(super) fn sync_strip(&mut self, cx: &mut Context<Self>) {
        let request = self.strip_request();
        if self.strip.request != request {
            if let Some(stop) = &self.strip.running {
                stop.store(true, Ordering::Relaxed);
            }
            if self
                .strip
                .request
                .as_ref()
                .map(|r| (r.dataset, r.index, r.edge))
                != request.as_ref().map(|r| (r.dataset, r.index, r.edge))
            {
                self.strip.pan = (0., 0.);
                self.strip.drag = None;
            }
            self.strip.request = request;
            self.strip.original = None;
            self.strip.resolved = None;
            self.strip.samples.clear();
            self.strip.error = None;
        }
        // A cancelled encoder may still own a large decode. Wait for its
        // channel to close before scheduling the latest cursor position.
        if self.strip.running.is_some()
            || self.strip.original.is_some()
            || self.strip.error.is_some()
        {
            return;
        }
        let Some(request) = self.strip.request.clone() else {
            return;
        };
        let Some(path) = self.comparison_source(request.index, request.replaced) else {
            return;
        };
        let selected = self.quality;
        let stop = Arc::new(AtomicBool::new(false));
        self.strip.running = Some(stop.clone());
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(110))
                .await;
            let (tx, mut rx) = mpsc::unbounded();
            let token = stop.clone();
            cx.background_executor()
                .spawn(async move {
                    if !token.load(Ordering::Relaxed)
                        && let Err(error) = encode_strip(request, path, selected, &token, &tx)
                    {
                        let _ = tx.unbounded_send(Update::Failed(error));
                    }
                })
                .detach();
            while let Some(update) = rx.next().await {
                if stop.load(Ordering::Relaxed) {
                    continue;
                }
                if this
                    .update(cx, |audit, cx| {
                        let strip = &mut audit.strip;
                        match update {
                            Update::Source(picture, format) => {
                                strip.original = Some(picture);
                                strip.resolved = Some(format);
                            }
                            Update::Sample(q, picture) => strip.samples.push((q, picture)),
                            Update::Failed(error) => {
                                strip.original = None;
                                strip.samples.clear();
                                strip.error = Some(error);
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    stop.store(true, Ordering::Relaxed);
                    return;
                }
            }
            let _ = this.update(cx, |audit, cx| {
                audit.strip.running = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_quality(&mut self, quality: Quality, window: &mut Window, cx: &mut Context<Self>) {
        if self.converting || self.quality == quality {
            return;
        }
        self.quality = quality;
        if let Some(value) = quality.0 {
            self.slider_quality = value;
            self.quality_slider
                .update(cx, |slider, cx| slider.set_value(value, window, cx));
        }
        self.clear_results();
        self.schedule_estimate(cx);
        cx.notify();
    }

    fn strip_row(&self, row: usize, index: usize, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let entry = &self.entries[index];
        let name = entry_label(&self.root, self.show_parent(), entry);
        let detail = format!(
            "{}  ·  {} × {}{}",
            format_name(entry.format),
            entry.width,
            entry.height,
            if entry.extension_lies() {
                "  ·  mislabelled"
            } else if Finding::Heavy.holds(entry) {
                "  ·  heavy"
            } else {
                ""
            }
        );
        let selected = self.selected.contains(&index);
        let audit = cx.weak_entity();
        let busy = self.media_commit_actions_disabled();
        let written = self.results.contains_key(&index);
        div()
            .id(("strip-row", index))
            .w_full()
            .debug_selector(move || format!("strip-row-{index}"))
            .flex()
            .items_center()
            .gap_2()
            .h(px(62.))
            .overflow_hidden()
            .px_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(if row == self.cursor {
                cx.theme().list_active
            } else if selected {
                cx.theme().secondary
            } else {
                cx.theme().table
            })
            .hover(|s| s.bg(cx.theme().list_hover))
            .on_click(cx.listener(move |audit, event, window, cx| {
                window.focus(&audit.focus, cx);
                if let Some(row) = audit.row_of(index) {
                    audit.click_row(row, event, cx);
                }
            }))
            .child(div().flex_shrink_0().child(self.image_tick(index, cx)))
            .child(
                div()
                    .size(px(44.))
                    .flex_shrink_0()
                    .rounded_md()
                    .overflow_hidden()
                    .bg(cx.theme().background)
                    .when_some(self.thumbs.get(&index), |slot, thumb| {
                        slot.child(img(thumb.clone()).size_full())
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        line(name)
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .child(
                        line(detail)
                            .text_color(cx.theme().muted_foreground)
                            .text_size(px(11.)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .text_size(px(11.))
                    .child(format_bytes(entry.bytes))
                    .when_some(self.results.get(&index), |cell, out| {
                        cell.child(
                            div()
                                .text_color(if out.grew() {
                                    cx.theme().yellow
                                } else {
                                    cx.theme().green
                                })
                                .child(format_bytes(out.bytes)),
                        )
                    })
                    .when_some(self.warnings.get(&index), |cell, reason| {
                        cell.child(table::warning_badge(index, reason, cx))
                    })
                    .when_some(self.failures.get(&index), |cell, reason| {
                        cell.child(table::failure_badge(index, reason, false, cx))
                    }),
            )
            .context_menu(move |menu, _, _| {
                media::image_context_menu(audit.clone(), index, written, busy, menu)
            })
            .into_any_element()
    }

    fn strip_pane(&self, original: bool, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let strip = &self.strip;
        let sample = strip.sample(self.quality);
        let picture = if original {
            strip.original.as_ref()
        } else {
            sample.and_then(|s| s.as_ref().ok())
        };
        let label = if original {
            "Original".to_string()
        } else {
            format!(
                "{} · {}",
                strip.resolved.unwrap_or(self.format).display(),
                self.quality.label()
            )
        };
        let error = strip
            .error
            .as_ref()
            .or_else(|| sample.and_then(|s| s.as_ref().err()).filter(|_| !original));
        let zoom = strip.zoom;
        let pane = strip.pane.clone();
        let bounds = Rc::new(Cell::new(gpui_kit::Bounds::default()));
        let hit = bounds.clone();
        div()
            .id(if original {
                "strip-original"
            } else {
                "strip-encoded"
            })
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .rounded_md()
            .bg(cx.theme().table)
            .on_prepaint(move |area, _, _| {
                pane.set(area.size);
                bounds.set(area);
            })
            .when(zoom > 0, |pane| {
                pane.cursor(gpui_kit::CursorStyle::OpenHand)
            })
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(move |audit, event: &gpui_kit::MouseDownEvent, window, cx| {
                    window.focus(&audit.focus, cx);
                    if event.click_count == 2 {
                        let strip = &mut audit.strip;
                        if zoom == 0
                            && let Some(p) = strip.original.as_ref()
                        {
                            let center = hit.get().center();
                            let scale = (f32::from(hit.get().size.width) / p.width)
                                .min(f32::from(hit.get().size.height) / p.height);
                            strip.zoom = 1;
                            strip.pan = strip.clamp_pan(
                                f32::from(center.x - event.position.x) / scale,
                                f32::from(center.y - event.position.y) / scale,
                            );
                        } else {
                            strip.zoom = 0;
                            strip.pan = (0., 0.);
                        }
                        strip.drag = None;
                        cx.notify();
                    } else if zoom > 0 {
                        audit.strip.drag = Some((
                            f32::from(event.position.x) - audit.strip.pan.0 * zoom as f32,
                            f32::from(event.position.y) - audit.strip.pan.1 * zoom as f32,
                        ));
                    }
                }),
            )
            .when_some(picture, |pane, p| pane.child(strip.image(p, zoom)))
            .when_some(picture.and_then(|p| p.warning), |pane, warning| {
                pane.child(
                    div().absolute().top_2().left_2().right_2().flex().child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().yellow)
                            .bg(rgba(0x101218de))
                            .rounded_md()
                            .px_2()
                            .py_1()
                            .child(warning.reason()),
                    ),
                )
            })
            .when(picture.is_none(), |pane| {
                pane.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p_3()
                        .text_center()
                        .text_size(px(12.))
                        .text_color(cx.theme().muted_foreground)
                        .child(if let Some(error) = error {
                            error
                                .reason()
                                .unwrap_or_else(|| "Preview unavailable".into())
                        } else if self.converting {
                            "Converting…".into()
                        } else if strip.request.is_none() {
                            "Preview paused".into()
                        } else if original {
                            "Preparing…".into()
                        } else {
                            "Encoding…".into()
                        }),
                )
            })
            .child(
                div().absolute().bottom_2().left_2().right_2().flex().child(
                    line(match picture {
                        Some(p) => {
                            let mut caption = format!("{label}   {}", format_bytes(p.bytes));
                            if !original
                                && let Some(before) =
                                    strip.original.as_ref().map(|p| p.bytes).filter(|b| *b > 0)
                            {
                                let delta = before.abs_diff(p.bytes) as f64 * 100. / before as f64;
                                if delta >= 0.5 {
                                    caption.push_str(&format!(
                                        "   {}{delta:.0}%",
                                        if p.bytes > before { "+" } else { "−" }
                                    ));
                                }
                            }
                            caption
                        }
                        None => label,
                    })
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgba(0x101218de))
                    .text_color(rgb(0xffffff))
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM),
                ),
            )
            .into_any_element()
    }

    fn quality_tile(
        &self,
        q: Quality,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let sample = self.strip.sample(q);
        let active = self.quality == q;
        let label = q.label();
        let size = match sample {
            Some(Ok(p)) => format_bytes(p.bytes),
            Some(Err(_)) => "Failed".into(),
            None => "…".into(),
        };
        div()
            .id(("strip-q", q.0.unwrap_or_default() as usize))
            .debug_selector(move || format!("strip-{}", q.label()))
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .rounded_md()
            .overflow_hidden()
            .bg(if active {
                cx.theme().list_active
            } else {
                cx.theme().secondary
            })
            .border_2()
            .border_color(if active {
                cx.theme().primary
            } else {
                cx.theme().border
            })
            .hover(|s| s.border_color(cx.theme().primary))
            .cursor_pointer()
            .on_click(cx.listener(move |audit, _, window, cx| {
                window.focus(&audit.focus, cx);
                audit.choose_quality(q, window, cx);
            }))
            .child(
                div()
                    .relative()
                    .overflow_hidden()
                    .flex_1()
                    .w_full()
                    .when_some(sample.and_then(|s| s.as_ref().ok()), |tile, p| {
                        tile.child(self.strip.image(p, 2))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_1p5()
                    .py_1()
                    .text_size(px(11.))
                    .when(narrow, |d| d.flex_col())
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
                    .child(line(size).text_color(cx.theme().muted_foreground)),
            )
            .into_any_element()
    }

    pub(super) fn test_strip(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let Some(index) = self.entry_at(self.cursor) else {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child("No images match this filter")
                .into_any_element();
        };
        let width = f32::from(window.viewport_size().width)
            - self.browser_width(window)
            - self.rail_width();
        let list_width = if width < 690. {
            0.
        } else {
            (width * 0.34).clamp(245., 410.)
        };
        let panel_width = width - list_width;
        let name = entry_label(&self.root, self.show_parent(), &self.entries[index]);
        let zoom = self.strip.zoom;
        let mut choices = QUALITIES.to_vec();
        if !choices.contains(&self.quality) {
            choices.push(self.quality);
        }
        let narrow = panel_width < choices.len() as f32 * 112.;
        let scaled = self.strip.original.as_ref().is_some_and(|p| p.scaled);
        let png = self.strip.resolved == Some(Format::Png);
        if self.gallery_columns.is_none() {
            self.gallery_scroll
                .scroll_to_item(self.cursor, ScrollStrategy::Nearest);
        }
        self.gallery_columns = Some(1);
        let list = uniform_list(
            "strip-list",
            self.visible.len(),
            cx.processor(|audit, range: Range<usize>, _, cx| {
                audit.gallery_visible = range.clone();
                range
                    .filter_map(|row| {
                        let index = audit.entry_at(row)?;
                        audit.request_thumb(index, cx);
                        Some(audit.strip_row(row, index, cx))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.gallery_scroll)
        .size_full();
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .pb(px(panel::BAR_CLEARANCE))
            .when(list_width > 0., |d| {
                d.child(
                    div()
                        .w(px(list_width))
                        .overflow_hidden()
                        .flex_shrink_0()
                        .h_full()
                        .border_r_1()
                        .border_color(cx.theme().border)
                        .relative()
                        .child(list)
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .right_0()
                                .w(Scrollbar::width())
                                .child(
                                    Scrollbar::vertical(&self.gallery_scroll)
                                        .id("strip-scrollbar")
                                        .viewport_from_layout(),
                                ),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px_3()
                    .gap_2()
                    .on_mouse_move(
                        cx.listener(|audit, event: &gpui_kit::MouseMoveEvent, _, cx| {
                            let strip = &mut audit.strip;
                            if let Some((x, y)) = strip.drag
                                && event.dragging()
                                && strip.zoom > 0
                            {
                                strip.pan = strip.clamp_pan(
                                    (f32::from(event.position.x) - x) / strip.zoom as f32,
                                    (f32::from(event.position.y) - y) / strip.zoom as f32,
                                );
                                cx.notify();
                            }
                        }),
                    )
                    .on_mouse_up(
                        gpui_kit::MouseButton::Left,
                        cx.listener(|audit, _, _, _| audit.strip.drag = None),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pt_2()
                            .child(
                                line(name)
                                    .flex_1()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(13.)),
                            )
                            .child(
                                ButtonGroup::new("strip-zoom")
                                    .small()
                                    .compact()
                                    .outline()
                                    .children(["Fit", "100%", "200%"].into_iter().enumerate().map(
                                        |(i, label)| {
                                            toolbar::segment(("strip-zoom", i), label, zoom == i)
                                        },
                                    ))
                                    .on_click(cx.listener(
                                        |audit, clicked: &Vec<usize>, window, cx| {
                                            window.focus(&audit.focus, cx);
                                            audit.strip.zoom =
                                                clicked.first().copied().unwrap_or(0);
                                            if audit.strip.zoom == 0 {
                                                audit.strip.pan = (0., 0.);
                                            }
                                            cx.notify();
                                        },
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_h_0()
                            .gap_1()
                            .child(self.strip_pane(true, cx))
                            .child(self.strip_pane(false, cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Quality"),
                            )
                            .child(
                                line(if png {
                                    "PNG uses lossless compression"
                                } else if scaled {
                                    "200% detail · scaled preview"
                                } else if zoom > 0 {
                                    "200% detail · Drag to pan"
                                } else {
                                    "200% detail · Double-click to zoom"
                                })
                                .flex_1()
                                .text_size(px(12.))
                                .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                ButtonGroup::new("strip-format")
                                    .small()
                                    .compact()
                                    .outline()
                                    .children([Format::WebP, Format::Avif].into_iter().map(|f| {
                                        toolbar::segment(f.label(), f.display(), self.format == f)
                                            .disabled(self.converting)
                                    }))
                                    .on_click(cx.listener(
                                        |audit, clicked: &Vec<usize>, window, cx| {
                                            window.focus(&audit.focus, cx);
                                            if let Some(&f) = clicked
                                                .first()
                                                .and_then(|&i| [Format::WebP, Format::Avif].get(i))
                                            {
                                                audit.apply_format(f, cx);
                                            }
                                        },
                                    )),
                            ),
                    )
                    .when(!png, |panel| {
                        panel.child(
                            div()
                                .flex()
                                .gap_2()
                                .flex_shrink_0()
                                .h(px(if narrow { 135. } else { 146. }))
                                .children(
                                    choices
                                        .into_iter()
                                        .map(|q| self.quality_tile(q, narrow, cx)),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }
}

fn line(text: impl Into<gpui_kit::SharedString>) -> gpui_kit::Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .child(text.into())
}

impl Strip {
    fn clamp_pan(&self, x: f32, y: f32) -> (f32, f32) {
        let Some(p) = &self.original else {
            return (0., 0.);
        };
        let pane = self.pane.get();
        let zoom = self.zoom.max(1) as f32;
        let dx = (p.width - f32::from(pane.width) / zoom).max(0.) / 2.;
        let dy = (p.height - f32::from(pane.height) / zoom).max(0.) / 2.;
        (x.clamp(-dx, dx), y.clamp(-dy, dy))
    }

    fn sample(&self, q: Quality) -> Option<&Result<Picture, Failure>> {
        self.samples
            .iter()
            .find(|(quality, _)| *quality == q)
            .map(|(_, sample)| sample)
    }

    fn image(&self, p: &Picture, zoom: usize) -> gpui_kit::AnyElement {
        if zoom == 0 {
            return img(p.image.clone()).size_full().into_any_element();
        }
        let scale = zoom as f32;
        div()
            .absolute()
            .left(gpui_kit::relative(0.5))
            .top(gpui_kit::relative(0.5))
            .child(
                img(p.image.clone())
                    .absolute()
                    .left(px((self.pan.0 - p.width / 2.) * scale))
                    .top(px((self.pan.1 - p.height / 2.) * scale))
                    .w(px(p.width * scale))
                    .h(px(p.height * scale)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui_kit::test]
    fn changing_rows_and_leaving_the_strip_cancel_superseded_samples(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (audit, cx) = super::super::tests::convertible_audit(2, cx);
        let first = audit.update(cx, |audit, cx| {
            audit.set_view(AuditView::TestStrip, cx);
            audit.cursor = 0;
            audit.sync_strip(cx);
            audit.strip.running.clone().unwrap()
        });
        audit.update(cx, |audit, cx| {
            audit.cursor = 1;
            audit.sync_strip(cx);
            assert!(first.load(Ordering::Relaxed));
            assert!(audit.strip.samples.is_empty());
            assert_eq!(
                audit.strip.request.as_ref().unwrap().index,
                audit.visible[1]
            );
        });
        for _ in 0..3 {
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(150));
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        audit.update(cx, |audit, cx| {
            assert_eq!(audit.strip.samples.len(), 4);
            audit.set_view(AuditView::List, cx);
            audit.sync_strip(cx);
            assert!(audit.strip.original.is_none());
            assert!(audit.strip.samples.is_empty());
            assert!(audit.strip.request.is_none());
        });
    }

    #[test]
    fn jpeg_strip_warns_on_every_flattened_sample() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("transparent.png");
        image::RgbaImage::new(32, 32).save(&path).unwrap();
        let request = Request {
            dataset: 0,
            index: 0,
            format: Format::Jpeg,
            edge: MaxEdge::FULL,
            speed: 6,
            custom: None,
            replaced: false,
        };
        let (tx, mut rx) = mpsc::unbounded();
        encode_strip(
            request,
            path,
            Quality::lossy(80.),
            &AtomicBool::new(false),
            &tx,
        )
        .unwrap();
        assert!(matches!(rx.try_recv(), Ok(Update::Source(_, Format::Jpeg))));
        for _ in QUALITIES {
            let Update::Sample(_, Ok(picture)) = rx.try_recv().unwrap() else {
                panic!("missing JPEG sample")
            };
            assert_eq!(picture.warning, Some(convert::Warning::FlattenedOntoWhite));
        }
    }

    #[test]
    fn strip_samples_match_the_writer_at_the_requested_size_and_current_quality_comes_first() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("source.png");
        convert::tests::photo(96, 64).save(&path).unwrap();
        let request = Request {
            dataset: 0,
            index: 0,
            format: Format::WebP,
            edge: MaxEdge(Some(48)),
            speed: 6,
            custom: None,
            replaced: false,
        };
        let (tx, mut rx) = mpsc::unbounded();
        let selected = Quality::lossy(80.);
        encode_strip(
            request.clone(),
            path.clone(),
            selected,
            &AtomicBool::new(false),
            &tx,
        )
        .unwrap();
        let Update::Source(picture, Format::WebP) = rx.try_recv().unwrap() else {
            panic!("source must come first")
        };
        assert_eq!((picture.width, picture.height), (48., 32.));
        for (i, expected) in [80., 40., 60., 90.].into_iter().enumerate() {
            let Update::Sample(q, Ok(picture)) = rx.try_recv().unwrap() else {
                panic!("sample {i} missing")
            };
            assert_eq!(q, Quality::lossy(expected));
            let trip =
                compare::round_trip(&path, request.format, q, request.edge, request.speed).unwrap();
            assert_eq!(picture.bytes, trip.converted_bytes);
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(folder.path().read_dir().unwrap().count(), 1);
    }
}
