//! Selection, cursor, sort/filter, targets, and estimate scheduling.

use super::*;

impl Audit {
    /// Something is moving or overwriting the folder's files right now: a
    /// conversion (replace mode moves originals), a restore, or a Sirv transfer.
    /// Only one may run, or two of them act on the same names at once.
    pub(super) fn files_in_motion(&self) -> bool {
        self.converting || self.restoring || self.sirv_busy()
    }

    /// Applying can exit the process on Windows, so guard before installation too.
    #[cfg(any(test, feature = "updater"))]
    pub(crate) fn update_can_restart(&self) -> bool {
        !self.scan_blocks_delivery()
            && !self.converting
            && !self.restoring
            && !self.local_ai_busy()
            && !self.studio_busy()
            && self.sirv_job.as_ref().is_none_or(|job| job.finished)
    }

    pub(crate) fn update_is_applying(&self) -> bool {
        #[cfg(feature = "updater")]
        {
            matches!(self.updater.state, super::updates::State::Applying)
        }
        #[cfg(not(feature = "updater"))]
        {
            false
        }
    }

    /// Store settings and schedule the write. The write is debounced: each
    /// change claims a newer revision and replaces the pending snapshot, so a
    /// whole resize drag needs one task and one write, and the delayed task
    /// can only land the newest revision it ever held.
    pub(super) fn remember_settings(
        &mut self,
        settings: settings::Settings,
        cx: &mut Context<Self>,
    ) {
        self.settings = settings.clone();
        self.clear_error("settings", cx);
        let revision = self.settings_writer.next_revision();
        let waiting = self.pending_settings.is_some();
        self.pending_settings = Some((revision, settings));
        if waiting {
            return;
        }
        let writer = self.settings_writer.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTINGS_SAVE_DELAY).await;
            let pending = this.update(cx, |audit, _| audit.pending_settings.take());
            let Ok(Some((revision, snapshot))) = pending else {
                return;
            };
            let outcome = cx
                .background_executor()
                .spawn(async move { writer.write_if_latest(revision, &snapshot) })
                .await;
            let _ = this.update(cx, |audit, cx| audit.note_settings_outcome(&outcome, cx));
        })
        .detach();
    }

    fn note_settings_outcome(&mut self, outcome: &settings::WriteOutcome, cx: &mut Context<Self>) {
        match outcome {
            settings::WriteOutcome::Written { warning, .. } => {
                if let Some(warning) = warning {
                    eprintln!("press: {warning}");
                }
                self.clear_error("settings", cx);
            }
            settings::WriteOutcome::Superseded => {}
            settings::WriteOutcome::Failed { error, .. } => self.notify_error(
                "settings",
                "Couldn’t save settings",
                format!("Your changes apply until Press closes: {error}"),
                cx,
            ),
        }
    }

    /// Write the settings now, cancelling the debounce, and say what happened.
    /// Every quit path runs through this; without it, quitting inside the
    /// 500 ms window silently forgets the last resize or folder change. A
    /// failed flush never cancels a quit, but the updater restart below treats
    /// it as a reason not to relaunch into a half-remembered window.
    pub(crate) fn flush_settings(&mut self) -> settings::WriteOutcome {
        self.pending_settings = None;
        self.settings_writer.flush(&self.settings)
    }

    /// The rows a conversion would touch. Opening a folder ticks every row in it and
    /// changing the Sirv scope clears the ticks; between those, the ticks are the
    /// user's. A filter only hides rows, so a tick the filter is hiding is not a
    /// target and becomes one again when the filter widens.
    pub(super) fn targets(&self) -> Vec<usize> {
        conversion_targets(&self.visible, &self.selected)
    }

    pub(super) fn target_count(&self) -> usize {
        self.selected_target_count
    }

    pub(super) fn conversion_action_label(&self) -> String {
        if self.converting {
            return "Converting…".into();
        }
        let target_count = self.target_count();
        if target_count == 0 {
            return "Select images to convert".into();
        }
        if self.keep_format_overwrites_sources() {
            return "Keep format needs a different output folder".into();
        }
        let scope = format!("{target_count} selected");
        // `write_output` atomically replaces an existing target on the supported
        // Unix builds; std's Windows rename does not.
        if !cfg!(windows)
            && self
                .conversion_destination
                .as_ref()
                .is_some_and(|(output, _)| *output == self.output)
            && self
                .visible
                .iter()
                .filter(|index| self.selected.contains(index))
                .all(|index| self.completed_outputs.contains(&(*index, self.format)))
        {
            let output = if target_count == 1 {
                "output"
            } else {
                "outputs"
            };
            // "Overwrite", not "Replace": the rail's own switch is called
            // "Replace originals in place", and the two sat 500px apart
            // meaning opposite things. Without "selected" the longer verb
            // still fits the panel it sits in.
            return format!(
                "Overwrite {target_count} {} {output}",
                self.format.display()
            );
        }
        format!("Convert {scope} to {}", self.format.display())
    }

    /// With the format kept, every output name is its source name, so an output
    /// folder that is the audited folder would refuse every file. Said once in the
    /// rail rather than three hundred times in the failure list. Compared by
    /// spelling: an aliased spelling of the same folder still meets the per-file
    /// guard in `plan_outputs`.
    pub(super) fn keep_format_overwrites_sources(&self) -> bool {
        self.format == Format::Same && self.output.root(&self.root) == self.root
    }

    pub(super) fn target_bytes(&self) -> u64 {
        self.selected_target_bytes
    }

    /// Bytes before and after, counting only the files actually converted. Comparing
    /// against the whole folder mid-run would report a fake saving.
    pub(super) fn converted_totals(&self) -> (u64, u64) {
        self.converted_totals
    }

    pub(super) fn clear_results(&mut self) {
        self.results.clear();
        self.larger_outputs = 0;
        self.stopped_run = None;
        self.converted_totals = (0, 0);
        self.published_results.clear();
        self.published_alts.clear();
        if let Some(job) = self.alt_job.take() {
            job.cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        // The failures and warnings go with the results. A warning about JPEG
        // flattening transparency is a fact about the run that said it, not about
        // the same folder aimed at WebP, and a badge left over from settings
        // nobody is using any more is a lie.
        self.failures.clear();
        self.failure_summary.clear();
        self.warnings.clear();
        self.warning_summary.clear();
        // Whatever narrowed the list to them has to go too: a filter with no chip
        // left to turn it off is a list gone empty for no stated reason.
        if matches!(self.finding, Some(Finding::Failed | Finding::Larger)) {
            self.finding = None;
            self.refresh_visible();
        }
    }

    /// The failed rows the way every summary says them: the file's own label, then
    /// why. Ordered by row rather than by hash, so the three names a toast has room
    /// for are the first three in the folder and not three the map happened to pick.
    pub(super) fn failure_names(&self) -> Vec<String> {
        let mut rows: Vec<(&usize, &String)> = self.failures.iter().collect();
        rows.sort_by_key(|(index, _)| **index);
        rows.into_iter()
            .filter_map(|(index, reason)| {
                let entry = self.entries.get(*index)?;
                Some(format!(
                    "{} ({reason})",
                    entry_label(&self.root, self.show_parent(), entry)
                ))
            })
            .collect()
    }

    /// Warned rows in list order, matching `failure_names`.
    pub(super) fn warning_names(&self) -> Vec<String> {
        let mut rows: Vec<(&usize, &String)> = self.warnings.iter().collect();
        rows.sort_by_key(|(index, _)| **index);
        rows.into_iter()
            .filter_map(|(index, reason)| {
                let entry = self.entries.get(*index)?;
                Some(format!(
                    "{} ({reason})",
                    entry_label(&self.root, self.show_parent(), entry)
                ))
            })
            .collect()
    }

    /// The finished outputs, in the order the list is showing their sources.
    /// The results view steps through them in this order, so it matches what
    /// you were looking at when the run started.
    pub(super) fn result_rows(&self) -> Vec<usize> {
        self.visible
            .iter()
            .copied()
            .filter(|index| self.results.contains_key(index))
            .collect()
    }

    /// One delivery's running tally, for the target row that configured it.
    /// A run with no delivery targets has no row to report to and no id to key.
    pub(super) fn record_delivery(&mut self, id: &str, written: bool) {
        if id.is_empty() {
            return;
        }
        let outcome = self.delivery_progress.entry(id.to_string()).or_default();
        if written {
            outcome.written += 1;
        } else {
            outcome.failed += 1;
        }
    }

    pub(super) fn remove_result(&mut self, index: usize) {
        if let Some(previous) = self.results.remove(&index) {
            self.converted_totals.0 -= previous.source_bytes;
            self.converted_totals.1 -= previous.bytes;
            self.larger_outputs -= usize::from(previous.grew());
        }
    }

    pub(super) fn record_result(
        &mut self,
        index: usize,
        format: Format,
        result: convert::Converted,
    ) {
        self.completed_outputs.insert((index, format));
        self.remove_result(index);
        self.converted_totals.0 += result.source_bytes;
        self.converted_totals.1 += result.bytes;
        self.larger_outputs += usize::from(result.grew());
        if let Some(warning) = result.warning {
            self.warnings.insert(index, warning.reason().to_string());
        } else {
            self.warnings.remove(&index);
        }
        self.results.insert(index, result);
    }

    pub(super) fn refresh_target_summary(&mut self) {
        (self.selected_target_count, self.selected_target_bytes) = self
            .visible
            .iter()
            .filter(|index| self.selected.contains(index))
            .filter_map(|index| self.entries.get(*index))
            .fold((0, 0), |(count, bytes), entry| {
                (count + 1, bytes + entry.bytes)
            });
    }

    /// The one image an operation would act on, if the selection names exactly
    /// one. The local models and Studio API work on a single file, and
    /// guessing which of five ticked files was meant is worse than saying no.
    pub(super) fn single_target(&self) -> Option<usize> {
        let mut ticked = self.visible.iter().filter(|ix| self.selected.contains(ix));
        let first = *ticked.next()?;
        ticked.next().is_none().then_some(first)
    }

    /// Choosing an operation opens its settings in the sidebar.
    pub(super) fn open_rail(&mut self, rail: Rail, cx: &mut Context<Self>) {
        self.studio_rail_opening(rail, cx);
        self.rail = rail;
        self.sidebar_open = true;
        self.browser_overlay = false;
        cx.notify();
    }

    pub(super) fn open_ai_operations(
        &mut self,
        index: usize,
        written: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.media_commit_actions_disabled() || index >= self.entries.len() {
            return;
        }
        self.selected.clear();
        self.selected.insert(index);
        if let Some(row) = self.row_of(index) {
            self.cursor = row;
        }
        self.studio_source = written.map(|path| (index, path));
        self.compare = None;
        self.studio_rail_opening(Rail::Studio, cx);
        self.rail = Rail::Studio;
        self.sidebar_open = true;
        self.selection_changed(cx);
    }

    /// The balance is worth a request only when the Studio rail comes into
    /// view, not on every click inside it.
    fn studio_rail_opening(&mut self, rail: Rail, cx: &mut Context<Self>) {
        if rail == Rail::Studio && !(self.sidebar_open && self.rail == Rail::Studio) {
            self.refresh_studio_credits(cx);
        }
    }

    /// Toggle the sidebar without losing the chosen tool. Never hide Stop mid-run.
    pub(super) fn toggle_rail_tab(&mut self, rail: Rail, cx: &mut Context<Self>) {
        if self.sidebar_open && self.rail == rail {
            if !self.converting {
                self.sidebar_open = false;
                cx.notify();
            }
            return;
        }
        self.open_rail(rail, cx);
    }

    pub(super) fn rail_width(&self) -> f32 {
        if self.sidebar_open {
            self.rail_size
        } else {
            0.
        }
    }

    /// Size the panel from the pointer while the grab edge is held. Past the
    /// minimum by a margin the panel collapses instead of jamming at it; the
    /// list always keeps a few hundred pixels whatever the window's width.
    pub(super) fn drag_rail(
        &mut self,
        event: &gpui_kit::MouseMoveEvent,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) {
        if !self.rail_drag {
            return;
        }
        if !event.dragging() {
            self.rail_drag = false;
            cx.notify();
            return;
        }
        let wanted = viewport_width - f32::from(event.position.x);
        if wanted < panel::RAIL_MIN - panel::RAIL_SNAP && !self.converting {
            self.sidebar_open = false;
            self.rail_drag = false;
        } else {
            let ceiling = (viewport_width - 320.).max(panel::RAIL_MIN);
            self.rail_size = wanted.clamp(panel::RAIL_MIN, panel::RAIL_MAX.min(ceiling));
        }
        cx.notify();
    }

    pub(super) fn end_rail_drag(&mut self, cx: &mut Context<Self>) {
        if self.rail_drag {
            self.rail_drag = false;
            cx.notify();
        }
    }

    pub(super) fn selection_changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_target_summary();
        self.schedule_estimate(cx);
        cx.notify();
    }
    /// Rebuild the filtered, sorted view. Nothing keyed by entry index is touched:
    /// a file keeps its thumbnail, its tick and its result through any re-ordering.
    pub(super) fn refresh_visible(&mut self) {
        let needle = self.filter.to_lowercase();
        let finding = self.finding;
        let failures = &self.failures;
        let sirv_scope = self.sirv_scope;
        let remote_files = self
            .sirv_pairing
            .as_ref()
            .and_then(|pairing| match &pairing.files {
                Listing::Ready(files) => Some(files),
                Listing::Walking | Listing::Failed => None,
            });
        let deep = self
            .sirv_pairing
            .as_ref()
            .is_some_and(|pairing| pairing.deep);
        let root = &self.root;
        let show_parent = self.show_parent();
        // One lowercased label per entry, shared by the filter and the Name
        // sort. Built only when one of them can run: otherwise it would be N
        // allocations the refresh never reads.
        let folded: Option<Vec<String>> = (!needle.is_empty() || self.sort.column == Column::Name)
            .then(|| {
                self.entries
                    .iter()
                    .map(|entry| folded_label(root, show_parent, entry))
                    .collect()
            });
        let mut visible: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                needle.is_empty()
                    || folded
                        .as_ref()
                        .is_some_and(|folded| folded[*index].contains(&needle))
            })
            .filter(|(index, entry)| match finding {
                None => true,
                Some(Finding::Larger) => self
                    .results
                    .get(index)
                    .is_some_and(convert::Converted::grew),
                Some(Finding::Failed) => failures.contains_key(index),
                Some(finding) => finding.holds(entry),
            })
            .filter(|(_, entry)| match sirv_scope {
                None => true,
                Some(SirvScope::OnlyRemote) => false,
                Some(SirvScope::OnlyLocal | SirvScope::Changed) => {
                    let Some(files) = remote_files else {
                        return false;
                    };
                    let Some(key) = sirv::paired_key(root, &entry.path, deep) else {
                        return false;
                    };
                    let state = sirv::classify(entry.bytes, files.get(&key));
                    matches!(
                        (sirv_scope, state),
                        (Some(SirvScope::OnlyLocal), sirv::SyncState::OnlyLocal)
                            | (Some(SirvScope::Changed), sirv::SyncState::DifferentSize)
                    )
                }
            })
            .map(|(index, _)| index)
            .collect();

        let entries = &self.entries;
        let sort = self.sort;
        let labels = show_parent.then(|| {
            entries
                .iter()
                .map(|entry| entry_label(root, true, entry))
                .collect::<Vec<_>>()
        });
        visible.sort_by(|a, b| {
            let a_entry = &entries[*a];
            let b_entry = &entries[*b];
            // `folded` exists exactly when the Name arm can run; otherwise its
            // arguments are dead and only the exact names break ties.
            let (a_folded, b_folded) = folded
                .as_ref()
                .map(|folded| (folded[*a].as_str(), folded[*b].as_str()))
                .unwrap_or_default();
            if let Some(labels) = &labels {
                compare_entries(
                    a_entry,
                    b_entry,
                    sort,
                    &labels[*a],
                    &labels[*b],
                    a_folded,
                    b_folded,
                )
            } else {
                compare_entries(
                    a_entry,
                    b_entry,
                    sort,
                    &a_entry.name_lossy(),
                    &b_entry.name_lossy(),
                    a_folded,
                    b_folded,
                )
            }
        });

        self.cursor = self.cursor.min(visible.len().saturating_sub(1));
        // Weight bars are drawn against the heaviest file on screen, so filtering
        // down to the small ones still spreads them across the column instead of
        // leaving every bar a stub.
        (self.heaviest, self.visible_bytes) = visible
            .iter()
            .filter_map(|index| self.entries.get(*index))
            .fold((0, 0), |(heaviest, total), entry| {
                (heaviest.max(entry.bytes), total + entry.bytes)
            });
        self.visible = visible;
        self.refresh_target_summary();
    }

    pub(super) fn set_sort(&mut self, column: Column, cx: &mut Context<Self>) {
        self.sort = if self.sort.column == column {
            Sort {
                column,
                descending: !self.sort.descending,
            }
        } else {
            // Numbers open largest-first; names open A to Z.
            Sort {
                column,
                descending: !matches!(column, Column::Name | Column::Format),
            }
        };
        self.refresh_visible();
        cx.notify();
    }

    pub(super) fn set_filter(&mut self, filter: String, cx: &mut Context<Self>) {
        if self.converting {
            return;
        }
        self.filter = filter;
        self.refresh_visible();
        self.schedule_estimate(cx);
        cx.notify();
    }

    /// Narrow the list to one finding, or widen it again if that finding already holds.
    /// A second click on a lit control has to turn it off, the way Lossless does.
    pub(super) fn set_finding(&mut self, finding: Finding, cx: &mut Context<Self>) {
        if self.converting {
            return;
        }
        self.finding = (self.finding != Some(finding)).then_some(finding);
        self.refresh_visible();
        self.schedule_estimate(cx);
        cx.notify();
    }

    /// Encode a handful of files in memory to project what a full run would produce.
    /// Nothing is written; this only exists so the quality slider means something
    /// before you commit to it.
    pub(super) fn schedule_estimate(&mut self, cx: &mut Context<Self>) {
        self.estimate_generation += 1;
        self.estimate = None;
        self.estimate_flattened = 0;
        if self.scanning.is_some() {
            return;
        }
        let generation = self.estimate_generation;
        let dataset_generation = self.dataset_generation;

        let targets = self.targets();
        if targets.is_empty() {
            return;
        }

        let (format, quality, max_edge) = (self.format, self.quality, self.max_edge);
        // Frozen with the rest of the recipe. A projection quoted at one speed and a
        // run written at another are two answers to one question.
        let avif_speed = crate::avif::speed();
        let slices = sample_size(format).min(targets.len());
        let weights: Vec<u64> = targets
            .iter()
            .map(|index| self.entries.get(*index).map_or(0, |entry| entry.bytes))
            .collect();
        let samples: Vec<Stratum> = strata(&weights, slices)
            .into_iter()
            .filter_map(|(sample, slice_bytes)| {
                let entry = self.entries.get(*targets.get(sample)?)?;
                Some(Stratum {
                    path: entry.path.clone(),
                    bytes: entry.bytes,
                    slice_bytes,
                })
            })
            .collect();

        // Prune to the sample about to be taken, so pixels belonging to a folder or
        // an output size the window has left behind go with it. That caps the count
        // at `sample_size`; what bounds the memory is the byte budget below.
        let decodes = self.estimate_decodes.clone();
        decodes.lock().retain(|(generation, path, edge), _| {
            *generation == dataset_generation
                && *edge == max_edge
                && samples.iter().any(|sample| sample.path == *path)
        });

        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ESTIMATE_DELAY).await;
            if this
                .read_with(cx, |audit, _| {
                    audit.estimate_generation != generation
                        || audit.dataset_generation != dataset_generation
                })
                .unwrap_or(true)
            {
                return;
            }

            // The samples are independent, so they run together, as many at once as a
            // conversion allows. That is what pays for a sample wide enough to trust:
            // 32 WebP samples of a 3.0GB folder take 0.9s, inside the wait the status
            // bar already shows as "Sizing it up…".
            let concurrency = convert::workers(format);
            let mut inflight: Vec<gpui_kit::Task<(u64, SampleOutcome)>> = Vec::new();
            let mut queued = samples.iter();
            let mut sampled = Vec::with_capacity(samples.len());

            loop {
                #[cfg(test)]
                {
                    let hook = ESTIMATE_HOOK.with(|hook| hook.borrow().clone());
                    if let Some(hook) = hook {
                        let completed = sampled.len();
                        let _ = this.update(cx, |audit, _| hook(audit, completed));
                    }
                }
                // Every folder click starts a burst of these. Re-checking here stops a
                // superseded one at its next slot, rather than decoding the rest of a
                // folder nobody is looking at any more.
                if this
                    .read_with(cx, |audit, _| {
                        audit.estimate_generation != generation
                            || audit.dataset_generation != dataset_generation
                    })
                    .unwrap_or(true)
                {
                    return;
                }
                while inflight.len() < concurrency {
                    let Some(stratum) = queued.next() else {
                        break;
                    };
                    let path = stratum.path.clone();
                    let (slice_bytes, bytes) = (stratum.slice_bytes, stratum.bytes);
                    let decodes = decodes.clone();
                    inflight.push(cx.background_executor().spawn(async move {
                        // Only the encode depends on quality, so a slider stop
                        // re-encodes the pixels the last one decoded rather than
                        // reading and decoding the same file again — but only after
                        // proving the file behind them is still the file they came
                        // from. A held decode is pixels with no timestamp; the
                        // identity it was read with is the only thing that can say
                        // so, and a mismatch prepares the bytes on disk now.
                        let key = (dataset_generation, path.clone(), max_edge);
                        // The lock is held for the clone and nothing else. Hashing
                        // the file is a bounded disk read, and the window prunes
                        // this map on the main thread: holding the guard across the
                        // read would let a slider drag wait on the filesystem.
                        let held: Option<SampledDecode> = {
                            let cache = decodes.lock();
                            cache.get(&key).cloned()
                        };
                        let cached = held.filter(|sample| sample.identity.matches_path(&path));
                        let prepared = match cached {
                            Some(sample) => Ok(sample),
                            None => convert::prepare(&path, max_edge).map(|prepared| {
                                let sample = Arc::new(prepared);
                                let mut cache = decodes.lock();
                                let resident: u64 = cache
                                    .iter()
                                    .filter(|(entry, _)| **entry != key)
                                    .map(|(_, sample)| decoded_bytes(sample))
                                    .sum();
                                if resident + decoded_bytes(&sample) <= ESTIMATE_DECODE_BYTES {
                                    cache.insert(key, sample.clone());
                                } else {
                                    // A stale hold for this key must not survive its
                                    // replacement just because the budget is full.
                                    cache.remove(&key);
                                }
                                sample
                            }),
                        };
                        // The same verdict the run would give, so the total never
                        // projects success across a file the recipe refuses. A
                        // backend failure is not a verdict — that sample stays
                        // unknown and borrows the average, as before, and so does a
                        // source that was rewritten while its sample encoded.
                        let outcome = match prepared {
                            Ok(sample) => {
                                sample_encode(&sample, &path, bytes, format, quality, avif_speed)
                            }
                            Err(convert::Failure::Failed) => SampleOutcome::Unknown,
                            Err(_) => SampleOutcome::Refused,
                        };
                        (slice_bytes, outcome)
                    }));
                }
                if inflight.is_empty() {
                    break;
                }
                let ((slice_bytes, outcome), _, remaining) = select_all(inflight).await;
                inflight = remaining;
                sampled.push((slice_bytes, outcome));
            }

            let Some((projected, counted, refused)) = project_total(&sampled) else {
                return;
            };
            let flattened = flattened_samples(&sampled);
            let _ = this.update(cx, |audit, cx| {
                // A newer change started while this was encoding.
                if audit.estimate_generation == generation
                    && audit.dataset_generation == dataset_generation
                {
                    audit.estimate = Some((projected, counted, refused));
                    audit.estimate_flattened = flattened;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Move the keyboard cursor, clamped to the list.
    fn move_cursor(&mut self, delta: isize) -> bool {
        if self.visible.is_empty() {
            return false;
        }
        let last = self.visible.len() - 1;
        let cursor = (self.cursor as isize + delta).clamp(0, last as isize) as usize;
        if cursor == self.cursor {
            return false;
        }
        self.cursor = cursor;
        true
    }

    fn schedule_cursor_redraw(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cursor_redraw_pending {
            return;
        }
        self.cursor_redraw_pending = true;
        cx.on_next_frame(window, |audit, _, cx| {
            audit.cursor_redraw_pending = false;
            audit.redraw_cursor(cx);
        });
    }

    fn redraw_cursor(&mut self, cx: &mut Context<Self>) {
        if self.view != AuditView::List {
            let columns = self.gallery_columns.unwrap_or(1).max(1);
            self.gallery_scroll
                .scroll_to_item_strict(self.cursor / columns, ScrollStrategy::Nearest);
            cx.notify();
        } else if let Some(table) = self.table.clone() {
            let visible = table.read(cx).visible_range().rows().clone();
            let cursor = self.cursor;
            table.update(cx, |table, cx| {
                if !visible.contains(&cursor) {
                    table.scroll_to_row(cursor, cx);
                }
                cx.notify();
            });
        } else {
            cx.notify();
        }
    }

    /// One keyboard step. With shift held, the run from the anchor to the new
    /// cursor becomes the selection and shrinks again when the cursor comes back.
    pub(super) fn step_cursor(
        &mut self,
        delta: isize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.move_cursor(delta) {
            return;
        }
        if extend {
            self.select_through_cursor(cx);
        } else {
            self.anchor = self.cursor;
            self.schedule_cursor_redraw(window, cx);
        }
    }

    /// Up and down: one row in either view, which is one item in the list and one
    /// full band in the gallery.
    pub(super) fn step_cursor_vertical(
        &mut self,
        direction: isize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stride = if self.view != AuditView::List {
            self.gallery_columns.unwrap_or(1).max(1) as isize
        } else {
            1
        };
        self.step_cursor(direction * stride, extend, window, cx);
    }

    /// Left and right remain one item apart; in the gallery that means the adjacent
    /// tile instead of accidentally jumping a whole row.
    pub(super) fn step_cursor_lateral(
        &mut self,
        direction: isize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.step_cursor(direction, extend, window, cx);
    }

    pub(super) fn select_through_cursor(&mut self, cx: &mut Context<Self>) {
        if self.converting {
            return;
        }
        let from = self.anchor.min(self.cursor);
        let to = self.anchor.max(self.cursor);
        self.selected.clear();
        self.selected.extend(
            self.visible
                .iter()
                .take(to.saturating_add(1))
                .skip(from)
                .copied(),
        );
        self.selection_changed(cx);
    }

    /// Plain click selects, Ctrl/Cmd toggles, Shift adds a range, double-click previews.
    pub(super) fn click_row(
        &mut self,
        row: usize,
        event: &gpui_kit::ClickEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.entry_at(row) else {
            return;
        };
        let modifiers = event.modifiers();

        if event.click_count() >= 2 {
            self.cursor = row;
            self.open_preview(entry, cx);
            return;
        }

        if self.converting {
            return;
        }

        if modifiers.platform || modifiers.control {
            if !self.selected.remove(&entry) {
                self.selected.insert(entry);
            }
        } else if modifiers.shift {
            let from = self.anchor.min(row);
            let to = self.anchor.max(row);
            self.selected.extend(
                self.visible
                    .iter()
                    .take(to.saturating_add(1))
                    .skip(from)
                    .copied(),
            );
        } else {
            self.selected.clear();
            self.selected.insert(entry);
            self.anchor = row;
        }

        self.cursor = row;
        self.selection_changed(cx);
    }

    pub(super) fn start_marquee(
        &mut self,
        event: &gpui_kit::MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        let surface = self.selection_surface.get();
        if self.converting
            || !surface.contains(&event.position)
            || event.position.x >= surface.right() - Scrollbar::width()
        {
            return;
        }
        let item_bounds = self.selection_bounds.borrow();
        let first_item_top = item_bounds
            .values()
            .map(|bounds| f32::from(bounds.origin.y))
            .fold(f32::INFINITY, f32::min);
        if item_bounds.is_empty()
            || (self.view == AuditView::List && f32::from(event.position.y) < first_item_top)
            || item_bounds
                .values()
                .any(|bounds| bounds.contains(&event.position))
        {
            return;
        }
        drop(item_bounds);

        let toggle = event.modifiers.control || event.modifiers.platform;
        let additive = toggle || event.modifiers.shift;
        if !additive {
            self.selected.clear();
        }
        let at = (f32::from(event.position.x), f32::from(event.position.y));
        self.marquee = Some(Marquee {
            start: at,
            current: at,
            base: self.selected.clone(),
            toggle,
        });
        self.refresh_target_summary();
        cx.notify();
    }

    pub(super) fn move_marquee(
        &mut self,
        event: &gpui_kit::MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        if !event.dragging() {
            self.finish_marquee(cx);
            return;
        }
        let surface = self.selection_surface.get();
        let Some(marquee) = self.marquee.as_mut() else {
            return;
        };
        marquee.current = (
            f32::from(event.position.x.clamp(surface.left(), surface.right())),
            f32::from(event.position.y.clamp(surface.top(), surface.bottom())),
        );
        let bounds = marquee.bounds();
        let mut selected = marquee.base.clone();
        let toggle = marquee.toggle;
        let item_bounds = self.selection_bounds.borrow();
        let hits = item_bounds
            .iter()
            .filter_map(|(index, item)| item.intersects(&bounds).then_some(*index));
        if toggle {
            for hit in hits {
                if !selected.insert(hit) {
                    selected.remove(&hit);
                }
            }
        } else {
            selected.extend(hits);
        }
        drop(item_bounds);
        if selected != self.selected {
            self.selected = selected;
            self.refresh_target_summary();
        }
        cx.notify();
    }

    pub(super) fn finish_marquee(&mut self, cx: &mut Context<Self>) {
        if self.marquee.take().is_some() {
            self.selection_changed(cx);
        }
    }

    pub(super) fn toggle_cursor_selection(&mut self, cx: &mut Context<Self>) {
        if self.converting {
            return;
        }
        let Some(entry) = self.entry_at(self.cursor) else {
            return;
        };
        if !self.selected.remove(&entry) {
            self.selected.insert(entry);
        }
        self.anchor = self.cursor;
        self.selection_changed(cx);
    }

    /// The entry a visible row points at.
    pub(super) fn entry_at(&self, row: usize) -> Option<usize> {
        self.visible.get(row).copied()
    }

    /// Where an entry currently sits in the view, if the filter has not hidden it.
    pub(super) fn row_of(&self, entry: usize) -> Option<usize> {
        self.visible.iter().position(|index| *index == entry)
    }

    pub(super) fn compare_target_from(&self, entry: usize, delta: isize) -> Option<(usize, usize)> {
        let row = self.row_of(entry)?;
        let next = row as isize + delta;
        if next < 0 {
            return None;
        }
        let next = next as usize;
        Some((next, self.entry_at(next)?))
    }

    /// Step to the next or previous image while the comparison is open.
    /// Throw away an AI model's output. It is one file this app wrote in its
    /// own output folder, named by it, and the view that offers this is showing
    /// you the file — so the delete is the answer to a question you just asked,
    /// not a background sweep.
    pub(super) fn discard_written(&mut self, cx: &mut Context<Self>) {
        let Some(written) = self
            .compare
            .as_ref()
            .filter(|comparison| comparison.produced_by.is_some())
            .and_then(|comparison| comparison.written.clone())
        else {
            return;
        };
        self.clear_error("discard-output", cx);
        // Only ever inside the destination this audit writes to. `written` came from
        // the established context, which canonicalizes; on Windows that is spelled
        // `\\?\C:\...` and never has the lexical root as a prefix.
        let output_root = self
            .output
            .context(&self.root)
            .map(|context| context.output_root().to_path_buf())
            .unwrap_or_else(|_| self.output.root(&self.root));
        if !written.starts_with(&output_root) {
            self.notify_error(
                "discard-output",
                "Press refused to discard this file",
                "The file is outside the selected output folder and was left untouched.",
                cx,
            );
            return;
        }
        if let Err(error) = std::fs::remove_file(&written)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            self.notify_error(
                "discard-output",
                "Couldn’t discard output",
                format!("{} is still on disk: {error}", written.display()),
                cx,
            );
            return;
        }
        self.existing_output = self.existing_output.saturating_sub(1);
        match self
            .compare
            .as_ref()
            .and_then(|comparison| comparison.produced_by)
        {
            Some(ProducedBy::Local(_)) => self.local_ai_job = None,
            Some(ProducedBy::Studio(_)) => self.studio_job = None,
            None => {}
        }
        self.compare = None;
        cx.notify();
    }

    /// The outputs the strip actually offers: a window around the one on
    /// screen. A run of two thousand files has a strip nobody can scroll and a
    /// thumbnail cache smaller than the strip, so it shows the neighbourhood.
    pub(super) fn strip_rows(&self, current: usize) -> Vec<usize> {
        const REACH: usize = 20;
        let rows = self.result_rows();
        let Some(at) = rows.iter().position(|row| *row == current) else {
            return rows.into_iter().take(REACH * 2).collect();
        };
        let from = at.saturating_sub(REACH);
        let to = (at + REACH + 1).min(rows.len());
        rows[from..to].to_vec()
    }

    /// Where this output sits among the run's outputs, if it is one.
    pub(super) fn result_position(&self, index: usize) -> Option<(usize, usize)> {
        let rows = self.result_rows();
        let at = rows.iter().position(|row| *row == index)?;
        Some((at + 1, rows.len()))
    }

    pub(super) fn step_compare(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(entry) = self.compare.as_ref().map(|comparison| comparison.index) else {
            return;
        };
        self.compare_step = delta.signum();
        // Looking at a result steps through the run's outputs, not through every
        // file in the folder: the other files are not what you came to check.
        if self
            .compare
            .as_ref()
            .is_some_and(|comparison| comparison.written.is_some())
        {
            let rows = self.result_rows();
            let Some(at) = rows.iter().position(|row| *row == entry) else {
                return;
            };
            let next = at as isize + delta;
            if next < 0 || next as usize >= rows.len() {
                return;
            }
            let target = rows[next as usize];
            if let Some(row) = self.row_of(target) {
                self.cursor = row;
            }
            self.open_result(target, cx);
            return;
        }
        // Step through what is on screen, not through the underlying scan order.
        let Some((row, entry)) = self.compare_target_from(entry, delta) else {
            return;
        };
        self.cursor = row;
        if self
            .compare
            .as_ref()
            .is_some_and(|comparison| comparison.mode == MediaMode::Compare)
        {
            self.open_compare(entry, cx);
        } else {
            self.open_preview(entry, cx);
        }
    }
}

/// A seam for the estimate's in-flight check. The test executor runs a whole burst
/// to completion inside one clock advance, so nothing outside the loop can land
/// between two of its slots; this runs at the top of each slot instead, with the
/// number of samples finished so far.
#[cfg(test)]
pub(super) type EstimateHook = std::rc::Rc<dyn Fn(&mut Audit, usize)>;

#[cfg(test)]
thread_local! {
    pub(super) static ESTIMATE_HOOK: std::cell::RefCell<Option<EstimateHook>> =
        const { std::cell::RefCell::new(None) };
}
