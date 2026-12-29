//! The conversion job: one sliding window of decodes bounded by worker count.

use super::*;
use crate::manifest;

/// One file's whole plan: which row it is, what to read, where the output goes,
/// and where its original moves first when the run is replacing them.
struct Planned {
    index: usize,
    source: PathBuf,
    written: Result<PathBuf, convert::Failure>,
    backup: Option<convert::Backup>,
}

/// This is filesystem work, even though it does not encode: loading the run
/// record and proving name ownership can stat every recorded output. Call it
/// on the background executor, never from a click handler.
fn plan_sources(
    root: &Path,
    destination: &convert::Destination,
    sources: &[(usize, PathBuf)],
    audited: &[PathBuf],
    format: Format,
    names: &HashMap<PathBuf, Vec<String>>,
) -> Vec<Planned> {
    // One row per output. Keep a source's role names together so that a
    // missing copy can be repaired without rewriting the other roles.
    let mut indices = Vec::with_capacity(sources.len());
    let mut paths = Vec::with_capacity(sources.len());
    let mut chosen = Vec::with_capacity(sources.len());
    for (index, source) in sources {
        let mut push = |stem| {
            indices.push(*index);
            paths.push(source.clone());
            chosen.push(stem);
        };
        match names.get(source) {
            Some(stems) => stems.iter().for_each(|stem| push(Some(stem.clone()))),
            None => push(None),
        }
    }
    let planned = convert::plan_outputs_named(root, &paths, audited, destination, format, &chosen);
    indices
        .into_iter()
        .zip(paths)
        .zip(planned)
        .map(|((index, source), written)| Planned {
            backup: destination.backup(root, &source),
            index,
            source,
            written,
        })
        .collect()
}

/// A dataset may start another job without changing folders. The cancellation
/// token identifies the run as well as the dataset, including during preflight.
fn conversion_landing_applies(
    current_generation: u64,
    current_cancel: Option<&Arc<AtomicBool>>,
    dataset_generation: u64,
    cancel: &Arc<AtomicBool>,
) -> bool {
    current_generation == dataset_generation
        && current_cancel.is_some_and(|current| Arc::ptr_eq(current, cancel))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunMode {
    All,
    Update,
}

/// Resolve collisions across the full selection before skipping any outputs.
/// A planning failure must reach the normal per-file report. Dropping it here
/// would turn a refused write into “up to date”.
fn pending_outputs(
    planned: Vec<Planned>,
    root: &Path,
    destination: &convert::Destination,
    stamp: &manifest::Stamp,
    cancel: &AtomicBool,
) -> Vec<Planned> {
    let index = destination.manifest.index(root, destination.out_dir);
    planned
        .into_iter()
        .take_while(|_| !cancel.load(Ordering::Acquire))
        .filter(|plan| {
            let Ok(written) = &plan.written else {
                return true;
            };
            !index.get(&plan.source, written).is_some_and(|record| {
                record.recipe.as_deref() == Some(stamp.recipe())
                    && record.output_hash.is_some()
                    && record.installed(written)
                    && record.source_matches(&plan.source) == Some(true)
            })
        })
        .collect()
}

/// Progress counts planned outputs. One source can have several role names,
/// and a later delivery has its own settings and starts its own count.
#[derive(Clone, Copy)]
pub(super) struct PassProgress {
    pub(super) done: usize,
    pub(super) total: usize,
    pub(super) format: Format,
    pub(super) quality: Quality,
}

/// One pass of a run: a folder to write into and the settings to write with.
///
/// A folder with no delivery targets makes exactly one of these, which is the
/// run Press has always done. A product-set job with targets makes one per
/// target, and they run one after another inside the same conversion.
struct Delivery {
    id: String,
    /// The namespace under the run's output root. Empty is the root itself.
    out: PathBuf,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    stamp: manifest::Stamp,
}

/// What one delivery wrote, for the row that configured it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DeliveryOutcome {
    pub(super) written: usize,
    pub(super) failed: usize,
}

impl Audit {
    /// The passes this run will make.
    ///
    /// Every target resolves its recipe now, against the library as it stands,
    /// exactly as `press convert --target` does. A target that names a recipe
    /// nobody saved any more stops the run by name rather than silently
    /// delivering the folder's current settings.
    fn delivery_runs(&self) -> Result<Vec<Delivery>, String> {
        let speed = crate::avif::configured_speed();
        if self.work_job.targets.is_empty() {
            return Ok(vec![Delivery {
                id: String::new(),
                out: PathBuf::new(),
                format: self.format,
                quality: self.quality,
                max_edge: self.max_edge,
                stamp: manifest::Stamp::with_speed(self.format, self.quality, self.max_edge, speed),
            }]);
        }
        if self.output == Output::Replace {
            return Err(
                "Delivery targets write into folders of their own, which Replace has none of. \
                 Choose an output folder, or remove the targets."
                    .into(),
            );
        }
        crate::job::validate_target_namespaces(&self.work_job.targets)?;
        // The same library the command line resolves a target against: the
        // personal recipes this window loaded, plus the built-ins, which live in
        // the model rather than on disk.
        let mut library = self.recipes.clone();
        library.extend(crate::recipe::Recipe::builtins());
        crate::job::prepare_targets(&self.work_job.targets, &library)?
            .into_iter()
            .map(|target| {
                let (format, quality, max_edge, pinned) = target.recipe.as_ref().map_or(
                    (self.format, self.quality, self.max_edge, None),
                    crate::recipe::Recipe::effective,
                );
                Ok(Delivery {
                    id: target.id,
                    out: target.out,
                    format,
                    quality,
                    max_edge,
                    stamp: manifest::Stamp::with_speed(format, quality, max_edge, pinned.or(speed)),
                })
            })
            .collect()
    }

    pub(super) fn start_conversion(&mut self, cx: &mut Context<Self>) {
        self.start_conversion_with(None, RunMode::All, cx);
    }

    pub(super) fn update_changed(&mut self, cx: &mut Context<Self>) {
        if self.output != Output::Replace && self.work_job.targets.is_empty() {
            self.start_conversion_with(None, RunMode::Update, cx);
        }
    }

    pub(super) fn run_delivery_target(&mut self, id: &str, cx: &mut Context<Self>) {
        self.start_conversion_with(Some(id), RunMode::All, cx);
    }

    pub(super) fn regenerate_delivery_target(&mut self, id: &str, cx: &mut Context<Self>) {
        self.start_conversion_with(Some(id), RunMode::Update, cx);
    }

    fn finish_conversion(&mut self) {
        self.converting = false;
        self.active_pass = None;
        self.convert_cancel = None;
    }

    fn start_conversion_with(
        &mut self,
        target: Option<&str>,
        mode: RunMode,
        cx: &mut Context<Self>,
    ) {
        if self.files_in_motion()
            || self.local_ai_busy()
            || self.studio_busy()
            || self.scan_blocks_delivery()
        {
            return;
        }
        let mut deliveries = match self.delivery_runs() {
            Ok(deliveries) => deliveries,
            Err(message) => {
                self.notify_error("conversion", "Couldn’t start the delivery", message, cx);
                return;
            }
        };
        if let Some(id) = target {
            deliveries.retain(|delivery| !id.is_empty() && delivery.id == id);
            if deliveries.is_empty() {
                return;
            }
        }
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        // Image-menu conversion also needs the live controls and Stop in view.
        self.open_rail(Rail::Convert, cx);
        self.clear_error("conversion", cx);
        let mut target_count = targets.len();
        let mut unchanged = 0;
        let dataset_generation = self.dataset_generation;
        self.converting = true;
        self.active_pass = None;
        let cancel = Arc::new(AtomicBool::new(false));
        self.convert_cancel = Some(cancel.clone());
        // The run wants every byte the samples are sitting on: it holds a decoded
        // image per worker of its own.
        self.estimate_decodes.lock().clear();
        cx.notify();

        let root = self.root.clone();
        let output = self.output.clone();
        // Replace mode is the only run that moves an original, and it moves it
        // into one mirror of the audited tree that the scan steps over.
        let replace = self.output == Output::Replace;
        let sources: Vec<(usize, PathBuf)> = targets
            .into_iter()
            .filter_map(|index| Some((index, self.entries.get(index)?.path.clone())))
            .collect();
        // Every audited image is protected, not only the ticked ones: writing into a
        // subfolder of the audited tree would otherwise land on an original nobody
        // selected, and this run would never see it.
        let audited: Vec<PathBuf> = self
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        // Passes share the immutable request. Cloning every path for every
        // target would put the cost of the folder back on the UI thread.
        let sources = Arc::new(sources);
        let audited = Arc::new(audited);
        let whole_job = deliveries.len() > 1;
        let primary_format = deliveries[0].format;
        let plan_root = root.clone();
        // Replace converts each original where it stands: a product name
        // would move the file, not just re-encode it.
        let names = Arc::new(if self.output == Output::Replace {
            HashMap::new()
        } else {
            crate::job::output_names(&self.work_job)
        });
        let proof_root = root.clone();
        let proof_output = output.clone();
        cx.spawn(async move |this, cx| {
            // Filesystem proof off the click handler: a slow or revoked
            // destination must not hang the window. Prior results stay on
            // screen until a destination proves itself.
            let proof = cx
                .background_executor()
                .spawn(async move { proof_output.context(&proof_root) })
                .await;
            let context = match proof {
                Ok(context) => context,
                Err(message) => {
                    let _ = this.update(cx, |audit, cx| {
                        if !conversion_landing_applies(
                            audit.dataset_generation,
                            audit.convert_cancel.as_ref(),
                            dataset_generation,
                            &cancel,
                        ) {
                            return;
                        }
                        audit.finish_conversion();
                        audit.notify_error(
                            "conversion",
                            "Couldn’t use the output folder",
                            format!("{}: {message}", output.label()),
                            cx,
                        );
                    });
                    return;
                }
            };
            let current = this
                .update(cx, |audit, cx| {
                    if !conversion_landing_applies(
                        audit.dataset_generation,
                        audit.convert_cancel.as_ref(),
                        dataset_generation,
                        &cancel,
                    ) {
                        return false;
                    }
                    // An ordinary run reports a stop even before the first
                    // write. An update still checking for work preserves the
                    // previous report, including its delivery tallies.
                    if mode == RunMode::All {
                        audit.clear_results();
                        if whole_job {
                            audit.delivery_progress.clear();
                        } else {
                            audit.delivery_progress.remove(&deliveries[0].id);
                        }
                    } else if cancel.load(Ordering::Acquire) {
                        audit.finish_conversion();
                        cx.notify();
                        return false;
                    }
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !current {
                return;
            }
            let root_out_dir = context.output_root().to_path_buf();
            // The destination the results view describes is the first pass. The
            // others report on their own rows: one row of the list has one
            // output here, and a second target's copy of it would take the
            // first one's place in compare, restore and the saved bytes.
            let mut primary_out_dir = None;
            for (position, delivery) in deliveries.into_iter().enumerate() {
                // A stop between passes is a stop: the pass in flight is seen
                // through, and the next target never starts.
                if mode == RunMode::All && cancel.load(Ordering::Acquire) {
                    break;
                }
                let primary = position == 0;
                let out_dir = root_out_dir.join(&delivery.out);
                let format = delivery.format;
                let quality = delivery.quality;
                let max_edge = delivery.max_edge;
                let stamp = delivery.stamp;
                let plan_stamp = stamp.clone();
                let plan_root = plan_root.clone();
                let sources = sources.clone();
                let audited = audited.clone();
                let names = names.clone();
                if primary {
                    primary_out_dir = Some(out_dir.clone());
                }

                let plan_out_dir = out_dir.clone();
                let backups = replace.then(|| manifest::backup_root(&out_dir));
                let planning_cancel = cancel.clone();
                let (sources, pending_rows, skipped) = cx
                    .background_executor()
                    .spawn(async move {
                        if planning_cancel.load(Ordering::Acquire) {
                            return (Vec::new(), 0, 0);
                        }
                        let recorded = manifest::load(&plan_out_dir);
                        let destination = convert::Destination {
                            out_dir: &plan_out_dir,
                            backups: backups.as_deref(),
                            manifest: &recorded,
                        };
                        let planned = plan_sources(
                            &plan_root,
                            &destination,
                            &sources,
                            &audited,
                            format,
                            &names,
                        );
                        if mode == RunMode::All {
                            return (planned, sources.len(), 0);
                        }
                        let total = planned.len();
                        let pending = pending_outputs(
                            planned,
                            &plan_root,
                            &destination,
                            &plan_stamp,
                            &planning_cancel,
                        );
                        let rows = pending.chunk_by(|a, b| a.index == b.index).count();
                        let skipped = total - pending.len();
                        (pending, rows, skipped)
                    })
                    .await;
                // A replaced dataset or run must not start writing after a slow plan
                // lands. A stopped current run falls through to normal stop reporting;
                // its queue will not start even one encode.
                let current = this
                    .update(cx, |audit, cx| {
                        if !conversion_landing_applies(
                            audit.dataset_generation,
                            audit.convert_cancel.as_ref(),
                            dataset_generation,
                            &cancel,
                        ) {
                            return false;
                        }
                        if mode == RunMode::Update {
                            // Keep the previous report until there is work to do.
                            if cancel.load(Ordering::Acquire) || sources.is_empty() {
                                audit.finish_conversion();
                                if !cancel.load(Ordering::Acquire) {
                                    audit.notify_success(
                                        "conversion",
                                        "Up to date",
                                        "All selected outputs match the sources and settings.",
                                        cx,
                                    );
                                }
                                cx.notify();
                                return false;
                            }
                            target_count = pending_rows;
                            unchanged = skipped;
                            audit.clear_results();
                            audit.delivery_progress.remove(&delivery.id);
                        }
                        audit.active_pass = Some(PassProgress {
                            done: 0,
                            total: sources.len(),
                            format,
                            quality,
                        });
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !current {
                    return;
                }

                // A sliding window rather than batches. Batching waited for all eight of a
                // chunk before starting the ninth, so one 40MB photo held seven workers
                // idle; here a finished file is replaced immediately. The window is what
                // bounds memory: every file in flight holds a fully decoded image.
                let workers = convert::workers(format);
                type Landed = (usize, Result<convert::Converted, convert::Failure>);
                let mut inflight: Vec<gpui_kit::Task<Landed>> = Vec::new();
                let mut queued = sources.into_iter();
                let mut completed = Vec::with_capacity(workers);

                loop {
                    // A stop closes the queue, not the window. Abandoning an encode
                    // half way would leave a partial file where the folder expects a
                    // whole one, so the files already in flight are seen through and
                    // nothing after them is started.
                    let stopped = cancel.load(Ordering::Acquire);
                    while !stopped && inflight.len() < workers {
                        let Some(planned) = queued.next() else {
                            break;
                        };
                        let Planned {
                            index,
                            source,
                            written,
                            backup,
                        } = planned;
                        let out_dir = out_dir.clone();
                        let root = root.clone();
                        let stamp = stamp.clone();
                        inflight.push(cx.background_executor().spawn(async move {
                            // The record and the backup move belong to the write, one
                            // file at a time: a run killed here has a record for every
                            // original it moved and moved none it has no record for.
                            let mut recording = convert::Recording::for_source(
                                &root,
                                &out_dir,
                                &stamp,
                                backup.as_ref(),
                            );
                            if mode == RunMode::Update {
                                recording.ownership = convert::Ownership::Recorded;
                            }
                            let converted = match written {
                                Ok(written) => convert::convert_to(
                                    &out_dir,
                                    &source,
                                    &written,
                                    Some(&recording),
                                    format,
                                    quality,
                                    max_edge,
                                ),
                                Err(failure) => Err(failure),
                            };
                            (index, converted)
                        }));
                    }
                    if inflight.is_empty() {
                        break;
                    }
                    // Take whichever file finishes first. Waiting for source order here
                    // quietly turns one slow image back into a batch barrier.
                    let ((index, result), _, remaining) = select_all(inflight).await;
                    inflight = remaining;
                    completed.push((index, result));

                    // Publishing once per file made a 6,000-image conversion rebuild the
                    // same window 6,000 times. One worker-window keeps progress live while
                    // cutting UI invalidations by 87.5% for WebP.
                    let work_remaining =
                        !inflight.is_empty() || (!stopped && !queued.as_slice().is_empty());
                    if !progress_batch_ready(completed.len(), workers, work_remaining) {
                        continue;
                    }
                    let batch = std::mem::take(&mut completed);

                    if this
                        .update(cx, |audit, cx| {
                            if !conversion_landing_applies(
                                audit.dataset_generation,
                                audit.convert_cancel.as_ref(),
                                dataset_generation,
                                &cancel,
                            ) {
                                return;
                            }
                            if let Some(pass) = &mut audit.active_pass {
                                pass.done += batch.len();
                            }
                            for (index, result) in batch {
                                match result {
                                    Ok(converted) => {
                                        if primary {
                                            audit.record_result(index, format, converted);
                                        }
                                        audit.record_delivery(&delivery.id, true);
                                    }
                                    Err(error) => {
                                        // Keyed by row, so the badge, the Failed chip and
                                        // the report all read one map. The fallback is the
                                        // word `--json` uses for a failure with no reason.
                                        if primary {
                                            audit.failures.insert(
                                                index,
                                                error.reason().unwrap_or_else(|| {
                                                    "conversion failed".to_string()
                                                }),
                                            );
                                        }
                                        audit.record_delivery(&delivery.id, false);
                                    }
                                }
                            }
                            if !audit.failures.is_empty() {
                                audit.failure_summary = named(audit.failure_names().into_iter());
                            }
                            if !audit.warnings.is_empty() {
                                audit.warning_summary = named(audit.warning_names().into_iter());
                            }
                            cx.notify();
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }

            // Each file recorded itself as it landed, so this only has to read
            // back how many originals the folder can now put back.
            let restorable = cx
                .background_executor()
                .spawn({
                    let root = root.clone();
                    async move { manifest::restorable(&root) }
                })
                .await;

            let _ = this.update(cx, |audit, cx| {
                if conversion_landing_applies(
                    audit.dataset_generation,
                    audit.convert_cancel.as_ref(),
                    dataset_generation,
                    &cancel,
                ) {
                    audit.restorable = restorable;
                    // The run cleared results when its destination proved out, so
                    // anything recorded now was written at this destination. An
                    // all-failed run recorded nothing and erases neither field.
                    if !audit.results.is_empty()
                        && let Some(out_dir) = primary_out_dir.as_ref()
                    {
                        audit.conversion_destination = Some((output.clone(), out_dir.clone()));
                        audit.latest_output_root = Some(out_dir.clone());
                    }
                    audit.finish_conversion();
                    audit.after_conversion(cx);
                    // A stop clicked as the last file lands converted everything
                    // it was asked to, so it reports like any other finished run.
                    let stopped = cancel.load(Ordering::Acquire)
                        && audit.results.len() + audit.failures.len() < target_count;
                    audit.stopped_run = stopped.then_some(target_count);
                    if !audit.failures.is_empty() {
                        // Counted against what the run actually attempted. A
                        // stopped run never opened the files it did not start,
                        // and they are not failures of anything.
                        let attempted = audit.results.len() + audit.failures.len();
                        // The toast has room for three names. Once there are more
                        // than that, it has to say where the rest of them are.
                        let rest = if audit.failures.len() > 3 {
                            " · the Failed chip shows them all"
                        } else {
                            ""
                        };
                        audit.notify_error(
                            "conversion",
                            "Conversion incomplete",
                            format!(
                                "{} of {attempted} failed: {}{rest}",
                                audit.failures.len(),
                                audit.failure_summary
                            ),
                            cx,
                        );
                    } else {
                        audit.clear_error("conversion", cx);
                        // A clean run toasts the same sentence the lane bar
                        // carries, so the outcome survives the bar scrolling by.
                        // A stopped run stays silent: stopping is a request to
                        // stop, not a completion worth announcing.
                        if !stopped && !audit.results.is_empty() {
                            let mut summary = audit.conversion_summary(primary_format);
                            if unchanged > 0 {
                                summary.push_str(&format!(" · {unchanged} already up to date"));
                            }
                            if !audit.warnings.is_empty() {
                                audit.notify_warning(
                                    "conversion",
                                    "Converted with warnings",
                                    format!("{summary} · {}", audit.warning_summary),
                                    cx,
                                );
                            } else {
                                audit.notify_success(
                                    "conversion",
                                    "Conversion complete",
                                    summary,
                                    cx,
                                );
                            }
                        }
                    }
                    // The list stays. Taking the window to a full-screen
                    // comparison of the first output hid the very report the
                    // run had just produced: the per-file column, the totals in
                    // the panel and the way to the output folder. The panel's
                    // "Compare results" opens the same view, when it is asked
                    // for.
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Ask the running conversion to stop. The loop checks between files, so the
    /// files in flight finish and nothing after them starts. The run stays busy
    /// until it acknowledges, which is what keeps the controls it owns disabled
    /// until the last write is on disk.
    pub(super) fn cancel_conversion(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.convert_cancel.as_ref() {
            cancel.store(true, Ordering::Release);
            cx.notify();
        }
    }

    /// A stop has been asked for and the last files are still landing.
    pub(super) fn convert_stopping(&self) -> bool {
        self.convert_cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversion_completion_belongs_to_its_dataset_and_run() {
        let cancel = Arc::new(AtomicBool::new(false));
        let replacement = Arc::new(AtomicBool::new(false));
        assert!(conversion_landing_applies(7, Some(&cancel), 7, &cancel));
        assert!(!conversion_landing_applies(8, Some(&cancel), 7, &cancel));
        assert!(!conversion_landing_applies(
            7,
            Some(&replacement),
            7,
            &cancel
        ));
        assert!(!conversion_landing_applies(7, None, 7, &cancel));
        // Stop reporting still belongs to the current job after its flag is set.
        cancel.store(true, Ordering::Release);
        assert!(conversion_landing_applies(7, Some(&cancel), 7, &cancel));
    }

    #[test]
    fn background_planning_preserves_row_identity_and_collision_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let out_dir = root.join("optimized");
        let png = root.join("shot.png");
        let jpeg = root.join("shot.jpg");
        let audited = vec![png.clone(), jpeg.clone()];
        let planned = plan_sources(
            root,
            &convert::Destination {
                out_dir: &out_dir,
                backups: None,
                manifest: &manifest::Manifest::default(),
            },
            &[(42, png.clone()), (3, jpeg.clone())],
            &audited,
            Format::WebP,
            &HashMap::new(),
        );
        assert_eq!(planned.len(), 2);
        assert_eq!((planned[0].index, &planned[0].source), (42, &png));
        assert_eq!((planned[1].index, &planned[1].source), (3, &jpeg));
        assert_eq!(planned[0].written, Ok(out_dir.join("shot-png.webp")));
        assert_eq!(planned[1].written, Ok(out_dir.join("shot.webp")));
        assert!(planned.iter().all(|plan| plan.backup.is_none()));
        assert!(
            !out_dir.exists(),
            "planning must not write outputs or a manifest"
        );
    }

    #[test]
    fn background_planning_protects_an_unselected_original() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = root.join("shot.png");
        let untouched = root.join("shot.webp");
        let planned = plan_sources(
            root,
            &convert::Destination {
                out_dir: root,
                backups: None,
                manifest: &manifest::Manifest::default(),
            },
            &[(4, source.clone())],
            &[source, untouched],
            Format::WebP,
            &HashMap::new(),
        );
        assert_eq!(planned[0].written, Err(convert::Failure::OverwritesSource));
    }

    #[test]
    fn background_planning_retains_replace_backups_without_moving_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = root.join("shot.png");
        let backups = manifest::backup_root(root);
        std::fs::write(&source, b"untouched source").unwrap();
        let planned = plan_sources(
            root,
            &convert::Destination {
                out_dir: root,
                backups: Some(&backups),
                manifest: &manifest::Manifest::default(),
            },
            &[(9, source.clone())],
            std::slice::from_ref(&source),
            Format::WebP,
            &HashMap::new(),
        );
        assert_eq!(
            planned[0].backup,
            Some(convert::Backup {
                path: backups.join("shot.png"),
                moved: true,
            })
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"untouched source");
        assert!(!backups.exists());
        assert!(!manifest::path(root).exists());
    }
}
