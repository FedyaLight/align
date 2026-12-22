//! Media import, analysis, refinement, and synchronization orchestration.
//!
//! Stages: expand inputs → inspect (backend, warnings
//! for unreadable files) → fingerprints (backend decode + content-addressed
//! cache + automatic multi-stream selection) → coarse match → fine refine
//! (via [`BackendWindowProvider`]) → graph solve → [`align_core::SyncResult`].
//!
//! Important implementation choices:
//! - inspection, fingerprinting and refinement use bounded workers with
//!   indexed deterministic results;
//! - ClipIDs hash `path\0duration-micros`, using the same units across backends;
//! - spanned-file, BWF/iXML/container/LTC timecode, FCP 7 XML and FCPXML
//!   evidence join the same waveform-first graph without overriding a
//!   confident audio match.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use align_core::{
    AudioAnalysisSource, AudioSummary, CacheSettings, Clip, ClipId, ClipPlacement, ClipTimingHints,
    FingerprintCache, FingerprintExtractor, MappingPoint, MatchSummary, MediaKind, MediaTime,
    RecordingTimestampSource, SyncConstraint, SyncIsland, SyncProject, SyncWarning, TimeMap,
    match_fingerprints, refine_forest, solve_graph,
};
use sha2::{Digest, Sha256};

use crate::backend::{BackendKind, MediaBackend, default_backend_kind};
use crate::provider::BackendWindowProvider;

const INSPECT_WORKERS: usize = 4;

/// Four workers can start costly native/sidecar reads. All workers can
/// drain the local queue. A speculative local job can yield to the normal
/// backend before publishing, including after a decoder failure mid-file.
fn map_media<T: Sync + Send, R: Send>(
    items: &[T],
    likely_local: impl Fn(&T) -> bool,
    run: impl Fn(&T, bool) -> Option<R> + Sync + Send,
) -> Vec<R> {
    use align_core::parallel::{par_map, worker_limit};
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, VecDeque};
    use std::sync::{Condvar, Mutex};
    let limit = worker_limit(8).min(items.len());
    let normal = |item: &T| run(item, false).expect("the unrestricted route returns an outcome");
    if limit <= INSPECT_WORKERS {
        return par_map(items, limit, normal);
    }
    struct QueueState {
        local: VecDeque<usize>,
        restricted: BinaryHeap<Reverse<usize>>,
        active_local: usize,
    }
    enum Job {
        Local(usize),
        Restricted(usize),
    }
    let mut state = QueueState {
        local: VecDeque::new(),
        restricted: BinaryHeap::new(),
        active_local: 0,
    };
    for (i, item) in items.iter().enumerate() {
        if likely_local(item) {
            state.local.push_back(i);
        } else {
            state.restricted.push(Reverse(i));
        }
    }
    let (queue, ready) = (Mutex::new(state), Condvar::new());
    let mut outcomes = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..limit.min(items.len()))
            .map(|worker_id| {
                let queue = &queue;
                let ready = &ready;
                let normal = &normal;
                let run = &run;
                scope.spawn(move || {
                    let mut batch = Vec::new();
                    loop {
                        let job = {
                            let mut state = queue.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if worker_id < INSPECT_WORKERS
                                    && let Some(Reverse(i)) = state.restricted.pop()
                                {
                                    break Job::Restricted(i);
                                }
                                if let Some(i) = state.local.pop_front() {
                                    state.active_local += 1;
                                    break Job::Local(i);
                                }
                                if worker_id < INSPECT_WORKERS && state.active_local > 0 {
                                    state = ready.wait(state).unwrap_or_else(|e| e.into_inner());
                                } else {
                                    return batch;
                                }
                            }
                        };
                        match job {
                            Job::Restricted(i) => batch.push((i, normal(&items[i]))),
                            Job::Local(i) => {
                                // A panicking local job must not strand waiting workers.
                                let result =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        run(&items[i], true)
                                    }));
                                let mut state = queue.lock().unwrap_or_else(|e| e.into_inner());
                                state.active_local -= 1;
                                match result {
                                    Ok(Some(result)) => batch.push((i, result)),
                                    Ok(None) => {
                                        state.restricted.push(Reverse(i));
                                        ready.notify_one();
                                    }
                                    Err(payload) => {
                                        ready.notify_all();
                                        drop(state);
                                        std::panic::resume_unwind(payload);
                                    }
                                }
                                if state.local.is_empty() && state.active_local == 0 {
                                    ready.notify_all();
                                }
                            }
                        }
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    outcomes.sort_unstable_by_key(|(i, _)| *i);
    outcomes.into_iter().map(|(_, r)| r).collect()
}

// ------------------------------------------------------------ types

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Inspect,
    Fingerprint,
    Match,
    Refine,
    Solve,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PipelineProgress {
    pub completed_stage: Option<align_core::SyncStageKind>,
    pub phase: Phase,
    pub completed: usize,
    pub total: usize,
    pub current: Option<PathBuf>,
    /// Newly inspected clip (inspect phase, mirrors `discovered`).
    pub discovered: Option<Clip>,
    /// Match lifecycle event (match/refine/solve phases).
    pub preview: Option<align_core::MatchPreview>,
    /// Session-only timeline waveform derived from the fingerprints already
    /// in memory. It is never written as a separate preview cache.
    pub waveform: Option<(ClipId, Vec<f32>)>,
}

impl PipelineProgress {
    fn basic(phase: Phase, completed: usize, total: usize, current: Option<PathBuf>) -> Self {
        Self {
            completed_stage: None,
            phase,
            completed,
            total,
            current,
            discovered: None,
            preview: None,
            waveform: None,
        }
    }
}

const WAVEFORM_PREVIEW_BINS: usize = 512;

struct WaveformPreview {
    energy: Vec<f64>,
    counts: Vec<u64>,
    sample: u64,
    total_samples: f64,
}

impl WaveformPreview {
    fn new(duration_seconds: f64) -> Self {
        Self {
            energy: vec![0.0; WAVEFORM_PREVIEW_BINS],
            counts: vec![0; WAVEFORM_PREVIEW_BINS],
            sample: 0,
            total_samples: (duration_seconds.max(0.0)
                * align_core::fingerprint::SAMPLE_RATE as f64)
                .max(1.0),
        }
    }

    fn consume(&mut self, samples: &[f32]) {
        for value in samples {
            let index = ((self.sample as f64 / self.total_samples) * WAVEFORM_PREVIEW_BINS as f64)
                .floor()
                .clamp(0.0, (WAVEFORM_PREVIEW_BINS - 1) as f64) as usize;
            self.energy[index] += f64::from(*value) * f64::from(*value);
            self.counts[index] += 1;
            self.sample += 1;
        }
    }

    fn finish(self) -> Vec<f32> {
        let rms: Vec<f32> = self
            .energy
            .into_iter()
            .zip(self.counts)
            .map(|(energy, count)| {
                if count == 0 {
                    0.0
                } else {
                    (energy / count as f64).sqrt() as f32
                }
            })
            .collect();
        let peak = rms.iter().copied().fold(0.0_f32, f32::max);
        if peak == 0.0 {
            return rms;
        }
        rms.into_iter().map(|value| (value / peak).sqrt()).collect()
    }
}

struct FingerprintRun {
    envelopes: Vec<(ClipId, Vec<u8>)>,
    features: Vec<align_core::ClipFingerprints>,
    selected_sources: HashMap<ClipId, AudioAnalysisSource>,
    /// Clips left out because their audio could not be read.
    warnings: Vec<SyncWarning>,
}

#[derive(Clone, Copy)]
enum DecodeRoute<'a> {
    Local,
    Normal(&'a crate::backend::PreparedAudio),
}

struct FingerprintRunOptions<'a> {
    prepared: &'a crate::backend::PreparedAudio,
    accuracy: align_core::SearchAccuracy,
    overrides: &'a HashMap<ClipId, align_core::SearchAccuracy>,
    generate_waveform_previews: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PipelineOptions {
    /// Emit and cache real amplitude envelopes for the interactive timeline.
    pub generate_waveform_previews: bool,
    pub search_accuracy: align_core::SearchAccuracy,
    pub search_overrides: HashMap<ClipId, align_core::SearchAccuracy>,
    pub source_search_overrides: HashMap<String, align_core::SearchAccuracy>,
    /// Default wave source before per-track/per-clip overrides.
    pub audio_source: AudioAnalysisSource,
    pub audio_sources: HashMap<ClipId, AudioAnalysisSource>,
    pub match_policy: align_core::MatchPolicy,
    pub clip_order: align_core::ClipOrderPolicy,
    pub track_content: align_core::TrackContentPolicy,
    /// Imported tracks selected for exact basic-edit preservation.
    pub preserve_editing_tracks: HashSet<String>,
    /// Temporal evidence overrides, round-tripped
    /// into the result for timeline assembly and export.
    pub temporal: align_core::TemporalPolicy,
    /// Saved + CLI path redirections for missing-media relink.
    pub redirects: Vec<align_core::redirect::PathRedirection>,
    /// Exact manual `filename = path` relink picks (one-shot).
    pub manual_relinks: Vec<(String, PathBuf)>,
    /// Timeline-referenced extensions skipped silently (Omit extensions).
    pub omit_extensions: Vec<String>,
    pub prefer_proxies: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PipelineInput {
    Media(PathBuf),
    Timeline(PathBuf),
    TimelineSequence(PathBuf, usize),
}

#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("No readable audio or video media was found.")]
    NoMedia,
    #[error("Cannot access {}{}.", .path.display(), .source.as_ref().map_or(String::new(), |e| format!(": {e}")))]
    Inaccessible {
        path: PathBuf,
        #[source]
        source: Option<std::io::Error>,
    },
    #[error("Add one timeline at a time.")]
    MultipleTimelines,
    #[error("Timeline import: {}.", .0.trim_end_matches('.'))]
    Timeline(String),
    #[error("Cancelled.")]
    Cancelled,
    #[error("Decode error: {0}.")]
    Decode(#[source] crate::DecodeError),
}

impl PipelineError {
    fn inaccessible(path: &Path) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.to_path_buf();
        move |error| Self::Inaccessible {
            path,
            source: Some(error),
        }
    }
}

impl From<crate::timeline::TimelineError> for PipelineError {
    fn from(error: crate::timeline::TimelineError) -> Self {
        match error {
            crate::timeline::TimelineError::Aaf(crate::aaf::AafError::Cancelled) => Self::Cancelled,
            crate::timeline::TimelineError::Cancelled => Self::Cancelled,
            error => Self::Timeline(error.to_string()),
        }
    }
}

fn cancelled(flag: &std::sync::atomic::AtomicBool) -> bool {
    flag.load(std::sync::atomic::Ordering::Relaxed)
}

pub struct Pipeline {
    backend: Box<dyn MediaBackend>,
    cache: Option<FingerprintCache>,
    /// Inspections and analyses kept for this pipeline's later runs, such
    /// as the other sequences of one batch, whether or not the disk cache
    /// is on.
    analyses: Option<std::sync::Mutex<Remembered>>,
}

#[derive(Default)]
struct Remembered {
    /// Each file's inspection, LTC included, by path and revision.
    inspections: HashMap<(PathBuf, String), Clip>,
    analyses: HashMap<AnalysisKey, Analysis>,
}

/// A file revision and the analysis asked of it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct AnalysisKey {
    path: PathBuf,
    revision: String,
    variant: String,
    flux: bool,
    waveform: bool,
}

struct Analysis {
    fingerprints: std::sync::Arc<Vec<align_core::Fingerprint>>,
    flux: Vec<u8>,
    waveform: Option<Vec<f32>>,
}

impl Pipeline {
    pub fn new(kind: BackendKind) -> Self {
        Self::new_in(kind, None)
    }

    /// An explicit directory uses an isolated cache without automatic pruning.
    pub fn new_in(kind: BackendKind, cache_dir: Option<PathBuf>) -> Self {
        let settings = if cache_dir.is_some() {
            CacheSettings {
                enabled: true,
                retention_days: None,
            }
        } else {
            CacheSettings::load()
        };
        Self::with_cache_settings(kind, cache_dir, settings)
    }

    fn with_cache_settings(
        kind: BackendKind,
        cache_dir: Option<PathBuf>,
        settings: CacheSettings,
    ) -> Self {
        let backend = crate::backend::create(kind);
        let cache = settings.enabled.then(|| {
            let cache = FingerprintCache::with_backend(cache_dir, backend.kind().cache_tag());
            if let Some(days) = settings.retention_days {
                cache.prune_older_than(std::time::Duration::from_secs(
                    days.saturating_mul(24 * 60 * 60),
                ));
            }
            cache
        });
        Self {
            backend,
            cache,
            analyses: None,
        }
    }

    pub fn default_backend() -> Self {
        Self::new(default_backend_kind())
    }

    /// The default backend for work that reads no analysis, such as export
    /// and path repair: the analysis cache is neither opened nor pruned.
    pub fn without_cache() -> Self {
        Self {
            backend: crate::backend::create(default_backend_kind()),
            cache: None,
            analyses: None,
        }
    }

    /// Keeps each file's inspection and analysis for later runs of this
    /// pipeline, so the sequences of one batch inspect and analyse media
    /// they share once. They stay in memory as long as the pipeline.
    pub fn remembering_analysis(mut self) -> Self {
        self.analyses = Some(Default::default());
        self
    }

    pub fn backend(&self) -> &dyn MediaBackend {
        &*self.backend
    }

    /// Apply this run's relink choices to every sequence in the imported
    /// project, then save those locations into a new XML, FCPXML, or AAF.
    pub fn write_fixed_timeline_copy(
        &self,
        inputs: &[PipelineInput],
        options: &PipelineOptions,
        destination: &Path,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<usize, PipelineError> {
        let expanded = expand(inputs)?;
        let timeline = expanded
            .timeline
            .ok_or_else(|| PipelineError::Timeline("No imported project was provided".into()))?;
        let summaries = crate::timeline::sequences(&timeline.path, cancel)?;
        let mut replacements = Vec::new();
        for summary in summaries {
            if cancelled(cancel) {
                return Err(PipelineError::Cancelled);
            }
            let draft = crate::timeline::read_with_proxies(
                &timeline.path,
                Some(summary.index),
                cancel,
                options.prefer_proxies,
            )?;
            let (_, paths) = draft.relinking_missing_media_with_replacements(
                &expanded.media,
                &options.redirects,
                &options.manual_relinks,
            );
            replacements.extend(paths);
        }
        replacements.sort();
        replacements.dedup();
        crate::timeline::write_relinked_copy(&timeline.path, destination, &replacements, cancel)?;
        Ok(replacements.len())
    }

    /// Inspect-only open: expand, inspect,
    /// spanned warnings, timeline relink/resolve — no matching.
    pub fn open(&self, inputs: &[PipelineInput]) -> Result<SyncProject, PipelineError> {
        self.open_with(inputs, &PipelineOptions::default())
    }

    /// [`Self::open`] with relink/omit overrides (saved redirections,
    /// manual picks, omitted timeline extensions).
    pub fn open_with(
        &self,
        inputs: &[PipelineInput],
        options: &PipelineOptions,
    ) -> Result<SyncProject, PipelineError> {
        let (draft, urls) =
            load_inputs(inputs, options, &std::sync::atomic::AtomicBool::new(false))?;
        let mut clips = Vec::new();
        let mut warnings = Vec::new();
        let inspected = self.inspect_all(
            &urls,
            None,
            &std::sync::atomic::AtomicBool::new(false),
            None,
        );
        for (url, outcome) in urls.iter().zip(inspected) {
            match outcome {
                Ok(clip) => clips.push(clip),
                Err(e) => warnings.push(SyncWarning {
                    url: url.clone(),
                    message: e.to_string(),
                }),
            }
        }
        if clips.is_empty() {
            return Err(PipelineError::NoMedia);
        }
        let spanned = align_core::analyze_spans(&clips);
        warnings.extend(spanned.warnings);
        if let Some(d) = &draft {
            // Import and relink findings belong to the session, not just
            // the draft: surface them next to decode warnings.
            d.validate_source_channels(&clips)
                .map_err(PipelineError::Timeline)?;
            warnings.extend(d.warnings.clone());
            warnings.extend(d.unresolved_warnings(&clips, &options.omit_extensions));
        }
        Ok(SyncProject {
            imported_timeline: draft.as_ref().map(|d| d.resolve(&clips)),
            clips,
            warnings,
        })
    }

    /// Full pipeline: media files/dirs (+ optional one timeline) →
    /// [`align_core::SyncResult`].
    ///
    /// Inspection, fingerprint decode and fine refine run on CPU-limited workers
    /// with deterministic indexed results; `progress`
    /// is shared across those threads, `cancel` is polled per clip,
    /// candidate and job.
    pub fn synchronize(
        &self,
        inputs: &[PipelineInput],
        constraints: &[SyncConstraint],
        options: &PipelineOptions,
        progress: Option<&(dyn Fn(PipelineProgress) + Send + Sync)>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<align_core::SyncResult, PipelineError> {
        let (draft, urls) = load_inputs(inputs, options, cancel)?;
        if urls.is_empty() {
            return Err(PipelineError::NoMedia);
        }

        let mut last = std::env::var_os("ALIGN_PHASE_TIMING")
            .filter(|v| v == "1")
            .map(|_| std::time::Instant::now());
        let mut end_phase = |phase: &str| {
            if let Some(start) = &mut last {
                let now = std::time::Instant::now();
                eprintln!("align-phase {phase} {:.6}", (now - *start).as_secs_f64());
                *start = now;
            }
        };

        // ---- inspect
        let mut clips = Vec::new();
        let mut warnings = Vec::new();
        let prepared = crate::backend::PreparedAudio::default();
        let inspected = self.inspect_all(&urls, progress, cancel, Some(&prepared));
        // Files already being inspected finish (or fail) after a
        // cancellation; it must not turn into a missing-media error.
        if cancelled(cancel) {
            return Err(PipelineError::Cancelled);
        }
        for (url, outcome) in urls.iter().zip(inspected) {
            match outcome {
                Ok(clip) => {
                    warnings.extend(frame_rate_warning(url, &clip));
                    clips.push(clip);
                }
                Err(PipelineError::Cancelled) => return Err(PipelineError::Cancelled),
                Err(e) => warnings.push(SyncWarning {
                    url: url.clone(),
                    message: e.to_string(),
                }),
            }
        }
        if let Some(p) = &progress {
            p(PipelineProgress::basic(
                Phase::Inspect,
                urls.len(),
                urls.len(),
                None,
            ));
        }
        if clips.is_empty() {
            return Err(PipelineError::NoMedia);
        }
        if let Some(d) = &draft {
            d.validate_source_channels(&clips)
                .map_err(PipelineError::Timeline)?;
            warnings.extend(d.warnings.clone());
            warnings.extend(d.unresolved_warnings(&clips, &options.omit_extensions));
        }
        let imported_timeline = draft.as_ref().map(|d| d.resolve(&clips));
        let order_context =
            align_core::ClipOrderContext::from_clips(&clips, imported_timeline.as_ref());

        let search_overrides = search_overrides(&clips, imported_timeline.as_ref(), options);

        end_phase("inspect");
        // ---- fingerprints (multi-stream variants + shared-hash selection)
        let usable: Vec<&Clip> = clips.iter().filter(|c| !c.audio.is_empty()).collect();
        let mut audio_sources = options.audio_sources.clone();
        for clip in &clips {
            audio_sources
                .entry(clip.id.clone())
                .or_insert(options.audio_source);
        }
        let FingerprintRun {
            envelopes,
            features,
            selected_sources,
            warnings: unreadable,
        } = self.fingerprints(
            &usable,
            &audio_sources,
            FingerprintRunOptions {
                prepared: &prepared,
                accuracy: options.search_accuracy,
                overrides: &search_overrides,
                generate_waveform_previews: options.generate_waveform_previews,
            },
            progress,
            cancel,
        )?;
        drop(prepared);
        warnings.extend(unreadable);
        let mut source_map = audio_sources;
        source_map.extend(selected_sources);

        end_phase("fingerprint");
        // ---- coarse match
        if let Some(p) = &progress {
            p(PipelineProgress::basic(Phase::Match, 0, 1, None));
        }
        if cancelled(cancel) {
            return Err(PipelineError::Cancelled);
        }
        let hints = ClipTimingHints::from_clips(&clips, &options.temporal);
        let candidates = align_core::enforce_track_content(
            &match_fingerprints(features, Some(&hints), constraints),
            &options.track_content,
            &order_context,
        );
        if let Some(p) = &progress {
            for (i, m) in candidates.iter().enumerate() {
                let mut event =
                    PipelineProgress::basic(Phase::Match, i + 1, candidates.len(), None);
                event.preview = Some(preview(m, align_core::MatchPreviewStage::Candidate));
                p(event);
            }
            p(PipelineProgress::basic(Phase::Match, 1, 1, None));
        }

        if cancelled(cancel) {
            return Err(PipelineError::Cancelled);
        }
        end_phase("match");
        // ---- refine
        let durations: HashMap<ClipId, f64> = clips
            .iter()
            .map(|c| (c.id.clone(), c.duration.as_seconds()))
            .collect();
        let clip_paths = clips
            .iter()
            .map(|c| (c.id.clone(), c.url.clone()))
            .collect();
        let provider = BackendWindowProvider::new(
            self.decode_worker_cap(&clips),
            self.backend.window_decoder(),
            clip_paths,
        );
        if let Some(p) = &progress {
            p(PipelineProgress::basic(
                Phase::Refine,
                0,
                candidates.len(),
                None,
            ));
        }
        // Preview the refined result if accepted, otherwise the original
        // candidate. Boxing keeps the shared reference valid for the call.
        let refine_progress: Option<Box<dyn Fn(align_core::RefineEvent) + Send + Sync>> =
            progress.as_ref().map(|p| {
                let candidates = &candidates;
                let mut by_pair: rustc_hash::FxHashMap<(&ClipId, &ClipId), usize> =
                    rustc_hash::FxHashMap::default();
                for (idx, m) in candidates.iter().enumerate() {
                    by_pair.entry((&m.left, &m.right)).or_insert(idx);
                }
                Box::new(move |event: align_core::RefineEvent| {
                    let stage = match event.stage {
                        align_core::RefineStage::Refined => align_core::MatchPreviewStage::Refined,
                        align_core::RefineStage::Rejected => {
                            align_core::MatchPreviewStage::Rejected
                        }
                    };
                    let mut out =
                        PipelineProgress::basic(Phase::Refine, event.completed, event.total, None);
                    out.preview = Some(
                        match event.refined.as_ref().or_else(|| {
                            by_pair
                                .get(&(&event.left, &event.right))
                                .map(|&idx| &candidates[idx])
                        }) {
                            Some(candidate) => preview(candidate, stage),
                            None => align_core::MatchPreview {
                                left: event.left.clone(),
                                right: event.right.clone(),
                                rate: 1.0,
                                offset: 0.0,
                                confidence: 0.0,
                                stage,
                            },
                        },
                    );
                    p(out);
                }) as Box<dyn Fn(align_core::RefineEvent) + Send + Sync>
            });
        let mut refined = refine_forest(
            &durations,
            &candidates,
            &options.match_policy,
            &source_map,
            &provider,
            cancel,
            refine_progress.as_deref(),
        );

        if cancelled(cancel) {
            return Err(PipelineError::Cancelled);
        }

        let rescue = align_core::fine::recover_short_takes(
            &envelopes,
            &refined,
            constraints,
            &options.match_policy,
            &source_map,
            &provider,
            cancel,
        );
        refined.extend(rescue);
        if cancelled(cancel) {
            return Err(PipelineError::Cancelled);
        }

        // Metadata edges: seamless file-set parts
        // join without waveform, then timecode overlaps the leftovers.
        // Spanned edges ignore rejected *alignments* (they carry none) but
        // honour rejected pairs.
        let spanned = align_core::analyze_spans(&clips);
        warnings.extend(spanned.warnings);
        let spanned_matches: Vec<_> = spanned
            .matches
            .into_iter()
            .filter(|m| !SyncConstraint::rejects_pair(constraints, &m.left, &m.right))
            .collect();
        let eligible = |matches: &[align_core::PairwiseMatch]| {
            let matches =
                align_core::enforce_track_content(matches, &options.track_content, &order_context);
            align_core::enforce_clip_order(&matches, &options.clip_order, &order_context)
        };
        let waveform_matches = eligible(&refined);
        let mut combined = refined;
        combined.extend(spanned_matches);
        let timecoded =
            align_core::analyze_timecodes(&clips, &combined, constraints, &options.temporal);
        let span_matches = eligible(&combined);
        combined.extend(timecoded);
        let refined = eligible(&combined);

        end_phase("refine");
        // ---- solve
        if let Some(p) = &progress {
            p(PipelineProgress::basic(Phase::Solve, 0, 1, None));
            // Metadata edges also appear in refined previews.
            for m in refined
                .iter()
                .filter(|m| !matches!(m.evidence, align_core::MatchEvidence::Waveform))
            {
                let mut event = PipelineProgress::basic(Phase::Solve, 0, 1, None);
                event.preview = Some(preview(m, align_core::MatchPreviewStage::Refined));
                p(event);
            }
        }
        let (mut stages, selected, stopped) = solve_stages(
            &clips,
            [
                (align_core::SyncStageKind::Waveform, &waveform_matches),
                (align_core::SyncStageKind::FileSpans, &span_matches),
                (align_core::SyncStageKind::Timecode, &refined),
            ],
            &options.match_policy,
            progress,
            cancel,
        )?;
        let chosen = stages[selected].clone();
        // One-stage results retain legacy JSON, with no redundant history.
        let selected_stage = (stages.len() > 1).then_some(selected);
        if selected_stage.is_none() {
            stages.clear();
        }
        if let Some(p) = &progress {
            p(PipelineProgress::basic(Phase::Solve, 1, 1, None));
        }

        end_phase("solve");
        Ok(align_core::SyncResult {
            search_overrides,
            stopped,
            stages,
            selected_stage,
            search_accuracy: options.search_accuracy,
            preserve_editing_tracks: options.preserve_editing_tracks.iter().cloned().collect(),
            project: SyncProject {
                clips,
                warnings,
                imported_timeline,
            },
            islands: chosen.islands,
            unmatched: chosen.unmatched,
            matches: chosen.matches,
            temporal_policy: options.temporal.clone(),
        })
    }

    fn decoder_cache(&self, path: &Path) -> Option<FingerprintCache> {
        let cache = self.cache.as_ref()?;
        if self.backend.kind() != BackendKind::Portable {
            return None;
        }
        if crate::isobmff::has_sbr_audio(path) {
            return Some(cache.decoder_variant("full-sbr-clock2"));
        }
        // Older portable builds could ignore PCM edit rates and switched
        // sample descriptions. Invalidate just the affected movie variants.
        if crate::isobmff::is_candidate(path)
            && crate::isobmff::shared_movie(path).is_some_and(|movie| {
                movie.audio().enumerate().any(|(i, t)| {
                    t.audio.as_ref().is_some_and(|a| a.is_float.is_some())
                        && crate::pcm::PcmTrack::open(path, i).is_none()
                })
            })
        {
            return Some(cache.decoder_variant("pcm-presentation-v1"));
        }
        None
    }

    fn decode_worker_cap(&self, clips: &[Clip]) -> usize {
        // Other video containers use external or transport-stream demuxers
        // whose random window seeks contend heavily on external media.
        let external = clips.iter().any(|clip| {
            crate::portable::is_video_container(&clip.url)
                && !crate::isobmff::is_candidate(&clip.url)
        });
        if external { 4 } else { 8 }
    }

    /// Inspects files on bounded workers. Outcomes keep input order, so clips
    /// and warnings never depend on which file finishes first; progress
    /// reports each file as it starts and as it finishes.
    fn inspect_all(
        &self,
        urls: &[PathBuf],
        progress: Option<&(dyn Fn(PipelineProgress) + Send + Sync)>,
        cancel: &std::sync::atomic::AtomicBool,
        prepared: Option<&crate::backend::PreparedAudio>,
    ) -> Vec<Result<Clip, PipelineError>> {
        // Counting and publishing under one lock keeps the completed count
        // monotonic for listeners such as the progress bar.
        let done = std::sync::Mutex::new(0_usize);
        let publish = |finished: bool, url: &PathBuf, discovered: Option<Clip>| {
            let Some(p) = progress else { return };
            let mut done = done.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *done += usize::from(finished);
            let mut event =
                PipelineProgress::basic(Phase::Inspect, *done, urls.len(), Some(url.clone()));
            event.discovered = discovered;
            p(event);
        };
        map_media(
            urls,
            |url| {
                url.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
                    || crate::isobmff::is_candidate(url)
            },
            |url, local_only| {
                if cancelled(cancel) {
                    return Some(Err(PipelineError::Cancelled));
                }
                let remembered = self.analyses.as_ref().and_then(|remembered| {
                    let revision = align_core::cache::media_revision(url).ok()?;
                    Some((remembered, (url.clone(), revision)))
                });
                if let Some((remembered, key)) = &remembered
                    && let Some(clip) = remembered
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .inspections
                        .get(key)
                        .cloned()
                {
                    publish(false, url, None);
                    publish(true, url, Some(clip.clone()));
                    return Some(Ok(clip));
                }
                let inspection = if local_only {
                    let inspection = self.backend.local_inspection(url)?;
                    publish(false, url, None);
                    Ok(inspection)
                } else {
                    publish(false, url, None);
                    self.backend
                        .inspect_for_import(url, prepared, self.cache.as_ref())
                };
                let outcome = inspection
                    .map_err(PipelineError::Decode)
                    .and_then(|i| self.inspect_one(url, i));
                if let (Some((remembered, key)), Ok(clip)) = (remembered, &outcome) {
                    remembered
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .inspections
                        .insert(key, clip.clone());
                }
                publish(true, url, outcome.as_ref().ok().cloned());
                Some(outcome)
            },
        )
    }

    fn inspect_one(
        &self,
        url: &Path,
        mut inspection: crate::backend::Inspection<'_>,
    ) -> Result<Clip, PipelineError> {
        let probe = inspection.report;
        let micros = (probe.duration_seconds * 1_000_000.0).round() as i64;
        if micros <= 0 {
            return Err(PipelineError::Decode(crate::DecodeError::InvalidPcm));
        }
        // The AAF bridge names extracted WAVs by content. Temporary directory
        // names change across launches, but project corrections must keep
        // addressing the same embedded recording.
        let id = match crate::media_assets::embedded_aaf_name(url) {
            Some(name) => clip_id_for(&format!("embedded-aaf/{name}"), micros),
            None => clip_id_for(&url.to_string_lossy(), micros),
        };
        let mut audio: Vec<AudioSummary> = probe
            .audio_streams
            .iter()
            .map(|s| AudioSummary {
                sample_rate: s.sample_rate,
                channels: s.channels,
                bit_depth: s.bit_depth,
                is_float: s.is_float,
                source_timecode: None,
            })
            .collect();

        // Embedded metadata first (both engines share these pure file-IO
        // parsers): Sony tail → BWF bext → filesystem fallback. Only
        // *differences* of embedded timestamps steer matching, and the BWF
        // date resolves in UTC (see meta.rs) — consistent per machine.
        // Broadcast Wave metadata only exists in WAVE files, Sony metadata
        // only in camera files.
        let bwf = (!probe.has_video)
            .then(|| align_core::meta::read_bwf(url))
            .flatten();
        let sony = probe
            .has_video
            .then(|| align_core::meta::read_sony_tail(url))
            .flatten();
        let (recorded_at, recorded_at_source) = sony
            .as_ref()
            .and_then(align_core::meta::SonyMetadata::recording_date)
            .map(|t| (Some(t), Some(RecordingTimestampSource::EmbeddedMetadata)))
            .or_else(|| {
                bwf.as_ref().and_then(|b| {
                    b.recording_date
                        .map(|t| (Some(t), Some(RecordingTimestampSource::EmbeddedMetadata)))
                })
            })
            .unwrap_or_else(|| {
                std::fs::metadata(url)
                    .ok()
                    .and_then(|m| m.created().or_else(|_| m.modified()).ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| {
                        (
                            Some(d.as_secs() as i64),
                            Some(RecordingTimestampSource::FileSystem),
                        )
                    })
                    .unwrap_or((None, None))
            });
        if !audio.is_empty() {
            // One shared chunk walk (bext/fmt/link/iXML); the explicit
            // priority lives in `audio_timecode`, so both backends agree
            // by construction.
            if let Some(tc) = bwf.as_ref().and_then(|b| b.audio_timecode()) {
                audio[0].source_timecode = Some(tc);
            }
        }

        let video = probe.video.as_ref().map(|v| {
            // Prefer container timecode, then Sony sidecar timecode with the sequence rate.
            let fallback = v.frame_duration.unwrap_or(MediaTime::new(1, 25));
            let source_timecode = v.source_timecode.clone().or_else(|| {
                sony.as_ref()
                    .and_then(|sony| sony.timecode(fallback))
                    .map(|timecode| align_core::SourceTimecode {
                        derived: true,
                        ..timecode
                    })
            });
            align_core::VideoSummary {
                width: v.width,
                height: v.height,
                frame_duration: v.frame_duration,
                source_timecode,
                frame_rate_mode: Some(v.mode),
            }
        });

        // Last metadata tier: LTC recorded as an audio signal. Inspect a
        // short window per discrete channel only when container/BWF/Sony
        // supplied no timecode. Eight consecutive labels guard ordinary
        // programme audio from becoming a clock.
        let has_timecode = video
            .as_ref()
            .and_then(|v| v.source_timecode.as_ref())
            .is_some()
            || audio.iter().any(|a| a.source_timecode.is_some());
        if !has_timecode && !audio.is_empty() {
            let base_cache = self.cache.as_ref();
            let decoder_cache = self.decoder_cache(url).or_else(|| {
                // These containers use the FFmpeg absolute packet clock for
                // the opening LTC window. Earlier versions could inspect
                // audio beyond the window when a mapped track started late.
                let cache = base_cache?;
                let ext = url.extension()?;
                let external = ext.eq_ignore_ascii_case("mxf")
                    || ((ext.eq_ignore_ascii_case("mts") || ext.eq_ignore_ascii_case("m2ts"))
                        && self.backend.kind() == BackendKind::Portable);
                external.then(|| cache.decoder_variant("ltc-presented"))
            });
            let entry = decoder_cache
                .as_ref()
                .or(base_cache)
                .and_then(|cache| cache.ltc_entry(url));
            let cached = entry
                .as_ref()
                .and_then(|e| e.load())
                .filter(|hit| hit.as_ref().is_none_or(|(index, _)| *index < audio.len()));
            let detection = cached.unwrap_or_else(|| {
                let (detection, complete) =
                    Self::detect_ltc(&mut inspection.opening_audio, &probe.audio_streams);
                // Retry incomplete reads, including failures before a later
                // stream supplied a clock.
                if complete && let Some(entry) = &entry {
                    entry.save(detection.clone());
                }
                detection
            });
            if let Some((stream, timecode)) = detection {
                audio[stream].source_timecode = Some(timecode);
            }
        }

        Ok(Clip {
            id,
            url: url.to_path_buf(),
            kind: if probe.has_video {
                MediaKind::Video
            } else {
                MediaKind::Audio
            },
            duration: MediaTime::new(micros, 1_000_000),
            audio,
            video,
            recorded_at,
            recorded_at_source,
            source_identifier: sony
                .as_ref()
                .and_then(align_core::meta::SonyMetadata::device_id),
            media_span: bwf.and_then(|b| b.media_span),
        })
    }

    /// Errors that end the whole run rather than one file's analysis: a
    /// cancellation, or a missing decoder that every such file needs. FFmpeg
    /// ships with Align except on macOS, where AVFoundation decodes and FFmpeg
    /// reads only MXF; there a missing FFmpeg leaves out those files alone.
    fn ends_run(&self, error: &PipelineError) -> bool {
        match error {
            PipelineError::Cancelled
            | PipelineError::Decode(
                crate::DecodeError::Cancelled | crate::DecodeError::BackendUnavailable(_),
            ) => true,
            PipelineError::Decode(crate::DecodeError::FfmpegMissing(_)) => {
                self.backend.kind() != BackendKind::AppleNative
            }
            _ => false,
        }
    }

    /// Decodes one audio source to 8 kHz mono into state that `start` creates.
    /// When the in-process decoder (Symphonia, or AVFoundation on macOS)
    /// fails on the file's content, FFmpeg decodes it again into fresh state,
    /// so a file is reported unreadable only when FFmpeg cannot read it
    /// either.
    fn decode_mono_8k_into<S>(
        &self,
        clip: &Clip,
        source: AudioAnalysisSource,
        cancel: &std::sync::atomic::AtomicBool,
        route: DecodeRoute<'_>,
        start: impl Fn() -> S,
        feed: impl Fn(&mut S, &[f32]),
    ) -> Result<S, PipelineError> {
        use crate::DecodeError;
        use crate::mix::Consumer;
        let run = |decode: &dyn Fn(Consumer) -> Result<(), DecodeError>| {
            let mut state = start();
            decode(&mut |block| {
                if cancelled(cancel) {
                    return Err(DecodeError::Cancelled);
                }
                feed(&mut state, block);
                Ok(())
            })
            .map(|()| state)
        };
        if let DecodeRoute::Local = route {
            return run(&|consume| {
                self.backend
                    .local_mono_8k(&clip.url, source, consume)
                    .unwrap_or(Err(DecodeError::UnsupportedOutput))
            })
            .map_err(PipelineError::Decode);
        }
        let DecodeRoute::Normal(prepared) = route else {
            unreachable!()
        };
        let decoded = if source != AudioAnalysisSource::AllMixed
            && source.stream_index() == 0
            && let Some(decode) = prepared.take(&clip.url)
        {
            run(&|consume| decode(source, consume))
        } else {
            run(&|consume| self.backend.decode_mono_8k(&clip.url, source, consume))
        };
        let error = match decoded {
            Ok(state) => return Ok(state),
            Err(error @ (DecodeError::Symphonia(_) | DecodeError::Apple(_))) => error,
            Err(DecodeError::Cancelled) => return Err(PipelineError::Cancelled),
            Err(error) => return Err(PipelineError::Decode(error)),
        };
        let channels = |index: usize| {
            clip.audio
                .get(index)
                .map(|stream| stream.channels)
                .ok_or_else(|| DecodeError::NoAudio(clip.url.display().to_string()))
        };
        let ffmpeg_stream = |index: usize, mix: bool, channel: Option<usize>, consume: Consumer| {
            crate::ff::decode_mono_8k(&clip.url, index, channels(index)?, channel, mix, consume)
        };
        let ffmpeg = if source == AudioAnalysisSource::AllMixed {
            run(&|consume| {
                crate::mix::mix_streams_mono_8k(
                    &clip.url,
                    clip.audio.len(),
                    &|index, consume| ffmpeg_stream(index, true, None, consume),
                    consume,
                )
            })
        } else {
            run(&|consume| {
                ffmpeg_stream(
                    source.stream_index(),
                    source.mixes_channels(),
                    source.selected_channel(),
                    consume,
                )
            })
        };
        match ffmpeg {
            Ok(state) => Ok(state),
            Err(DecodeError::Cancelled) => Err(PipelineError::Cancelled),
            // FFmpeg ships with Align except on macOS, where AVFoundation
            // decodes and FFmpeg is optional: there the in-process decoder
            // has the only verdict. Elsewhere a missing FFmpeg is a broken
            // installation and ends the run.
            Err(DecodeError::FfmpegMissing(_))
                if self.backend.kind() == BackendKind::AppleNative =>
            {
                Err(PipelineError::Decode(error))
            }
            Err(ffmpeg) => Err(PipelineError::Decode(ffmpeg)),
        }
    }

    fn detect_ltc(
        read: &mut crate::backend::OpeningAudio<'_>,
        streams: &[crate::backend::AudioStreamProbe],
    ) -> (Option<(usize, align_core::SourceTimecode)>, bool) {
        let mut complete = true;
        for (stream_index, stream) in streams.iter().enumerate() {
            let mut sample_rate = stream.sample_rate;
            let mut channels = vec![Vec::new(); stream.channels];
            let decoded = read(stream_index, &mut |block| {
                sample_rate = block.sample_rate;
                for (output, input) in channels.iter_mut().zip(&block.frames) {
                    output.extend_from_slice(input);
                }
                Ok(())
            });
            if decoded.is_err() {
                complete = false;
                continue;
            }
            // Some demuxers return success after a short/incomplete window.
            // Keep any positive observation, but retry incomplete clocks.
            let expected =
                (stream.end_seconds.unwrap_or(3.).min(3.) * sample_rate).floor() as usize;
            complete &= !channels.is_empty()
                && channels
                    .iter()
                    .all(|s| !s.is_empty() && s.len().saturating_add(1) >= expected);
            for samples in &channels {
                if let Some(timecode) = crate::ltc::detect(samples, sample_rate) {
                    return (
                        Some((
                            stream_index,
                            align_core::SourceTimecode {
                                derived: true,
                                ..timecode
                            },
                        )),
                        complete,
                    );
                }
            }
        }
        (None, complete)
    }

    fn fingerprints(
        &self,
        clips: &[&Clip],
        requested: &HashMap<ClipId, AudioAnalysisSource>,
        options: FingerprintRunOptions<'_>,
        progress: Option<&(dyn Fn(PipelineProgress) + Send + Sync)>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<FingerprintRun, PipelineError> {
        use align_core::Fingerprint;
        struct Variant {
            flux: Vec<u8>,
            source: AudioAnalysisSource,
            fingerprints: std::sync::Arc<Vec<Fingerprint>>,
            waveform: Option<Vec<f32>>,
        }
        let total = clips.len();
        // Counting and publishing under one lock keeps the completed count
        // monotonic for listeners such as the progress bar.
        let done = std::sync::Mutex::new(0_usize);
        let accuracy = options.accuracy;
        let overrides = options.overrides;
        let generate_waveform_previews = options.generate_waveform_previews;
        if let Some(p) = &progress {
            p(PipelineProgress::basic(Phase::Fingerprint, 0, total, None));
        }
        // Bound project-wide envelope memory, including multiple audio variants.
        let flux_limit =
            |clip: &Clip| ((clip.duration.as_seconds() / 0.064).ceil() as usize).saturating_add(2);
        let mut flux_hops = 0usize;
        let flux_enabled = clips.iter().all(|clip| {
            let hops = flux_limit(clip);
            flux_hops = flux_hops.saturating_add(hops.saturating_mul(clip.audio.len()));
            flux_hops <= 8 * 1024 * 1024
        }) && clips.len() <= 256
            && clips
                .iter()
                .any(|c| (5.0..=32.).contains(&c.duration.as_seconds()));
        let analyse = |clip: &&Clip, local_only: bool| -> Result<Vec<Variant>, PipelineError> {
            if cancelled(cancel) {
                return Err(PipelineError::Cancelled);
            }
            let route = if local_only {
                DecodeRoute::Local
            } else {
                DecodeRoute::Normal(options.prepared)
            };
            let accuracy = overrides.get(&clip.id).copied().unwrap_or(accuracy);
            let req = requested
                .get(&clip.id)
                .copied()
                .unwrap_or(AudioAnalysisSource::Automatic);
            let sources: Vec<AudioAnalysisSource> =
                if req == AudioAnalysisSource::Automatic && clip.audio.len() > 1 {
                    (0..clip.audio.len())
                        .map(|idx| AudioAnalysisSource::Stream {
                            index: idx,
                            channel: None,
                        })
                        .collect()
                } else {
                    vec![req]
                };
            let mut variants = Vec::with_capacity(sources.len());
            let mut failure = None;
            // Producing a sidecar during a cold decode is independent of whether
            // this project has a short take that can use it right now.
            let hops = flux_limit(clip);
            let flux_cacheable = accuracy.is_balanced()
                && hops.saturating_sub(2) <= align_core::fingerprint::MAX_FLUX_HOPS;
            let use_flux = flux_enabled && flux_cacheable;
            let remembered = self.analyses.as_ref().and_then(|remembered| {
                let revision = align_core::cache::media_revision(&clip.url).ok()?;
                Some((remembered, revision))
            });
            let analysis_key = |revision: &str, source: &AudioAnalysisSource| AnalysisKey {
                path: clip.url.clone(),
                revision: revision.to_string(),
                variant: accuracy.cache_key(&source.cache_key()),
                flux: use_flux,
                waveform: generate_waveform_previews,
            };
            if let Some((remembered, revision)) = &remembered {
                let analyses = &remembered
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .analyses;
                let known: Option<Vec<Variant>> = sources
                    .iter()
                    .map(|source| {
                        let analysis = analyses.get(&analysis_key(revision, source))?;
                        Some(Variant {
                            source: *source,
                            fingerprints: std::sync::Arc::clone(&analysis.fingerprints),
                            flux: analysis.flux.clone(),
                            waveform: analysis.waveform.clone(),
                        })
                    })
                    .collect();
                if let Some(known) = known {
                    return Ok(known);
                }
            }
            let decoder_cache = self.decoder_cache(&clip.url);
            let cache = decoder_cache.as_ref().or(self.cache.as_ref());
            let sampled = cache.and_then(|cache| {
                let sample = align_core::cache::MediaSample::read(&clip.url).ok()?;
                Some((cache, sample))
            });
            let start = || {
                let mut extractor = FingerprintExtractor::with_accuracy(accuracy);
                if use_flux || (flux_cacheable && sampled.is_some()) {
                    extractor.enable_flux(hops);
                }
                let preview = generate_waveform_previews
                    .then(|| WaveformPreview::new(clip.duration.as_seconds()));
                (extractor, preview)
            };
            let feed =
                |(extractor, preview): &mut (FingerprintExtractor, Option<WaveformPreview>),
                 block: &[f32]| {
                    extractor.consume(block);
                    if let Some(preview) = preview {
                        preview.consume(block);
                    }
                };
            let mut batched = Vec::new();
            let cache_keys: Vec<_> = sources
                .iter()
                .map(|source| accuracy.cache_key(&source.cache_key()))
                .collect();
            // One entry per stream, so its keys are hashed once per pass.
            let entries: Vec<_> = cache_keys
                .iter()
                .map(|key| {
                    sampled
                        .as_ref()
                        .map(|(cache, sample)| cache.entry(sample, key))
                })
                .collect();
            // A warm or partly warm movie only decodes the variants it needs.
            let cold = (2..=16).contains(&sources.len())
                && entries
                    .iter()
                    .all(|entry| entry.as_ref().is_none_or(|entry| !entry.exists()));
            if cold {
                let mut states: Vec<_> = sources.iter().map(|_| start()).collect();
                let batch = if local_only {
                    crate::pcm::fingerprint_tracks(&clip.url, &sources, &mut |index, block| {
                        if cancelled(cancel) {
                            return Err(crate::DecodeError::Cancelled);
                        }
                        feed(&mut states[index], block);
                        Ok(())
                    })
                } else {
                    self.backend
                        .fingerprint_tracks(&clip.url, &sources, &mut |index, block| {
                            if cancelled(cancel) {
                                return Err(crate::DecodeError::Cancelled);
                            }
                            feed(&mut states[index], block);
                            Ok(())
                        })
                };
                match batch {
                    Some(Ok(())) => batched = states,
                    Some(Err(crate::DecodeError::Cancelled)) => {
                        return Err(PipelineError::Cancelled);
                    }
                    _ => {}
                }
            }
            let mut batched = batched.into_iter();
            for (source, entry) in sources.into_iter().zip(&entries) {
                let state = batched.next();
                let variant = (|| -> Result<Variant, PipelineError> {
                    if let Some(entry) = entry
                        && let Some(cached) = entry.load()
                    {
                        // Older Balanced entries may have only landmarks.
                        let flux = if use_flux {
                            entry.load_flux(hops).unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        let waveform = if generate_waveform_previews {
                            if let Some(waveform) = entry.load_waveform() {
                                Some(waveform)
                            } else {
                                let preview = self.decode_mono_8k_into(
                                    clip,
                                    source,
                                    cancel,
                                    route,
                                    || WaveformPreview::new(clip.duration.as_seconds()),
                                    |preview, block| preview.consume(block),
                                )?;
                                let waveform = preview.finish();
                                entry.save_waveform(&waveform);
                                Some(waveform)
                            }
                        } else {
                            None
                        };
                        return Ok(Variant {
                            source,
                            fingerprints: std::sync::Arc::new(cached),
                            flux,
                            waveform,
                        });
                    }
                    let (mut extractor, preview) = match state {
                        Some(state) => state,
                        None => {
                            self.decode_mono_8k_into(clip, source, cancel, route, start, feed)?
                        }
                    };
                    if cancelled(cancel) {
                        return Err(PipelineError::Cancelled);
                    }
                    let flux = extractor.take_flux();
                    let fingerprints = extractor.finish();
                    if let Some(entry) = entry {
                        entry.save(&fingerprints);
                        if !flux.is_empty() {
                            entry.save_flux(&flux);
                        }
                    }
                    let waveform = preview.map(WaveformPreview::finish);
                    if let (Some(waveform), Some(entry)) = (&waveform, entry) {
                        entry.save_waveform(waveform);
                    }
                    Ok(Variant {
                        flux: if use_flux { flux } else { Vec::new() },
                        source,
                        fingerprints: std::sync::Arc::new(fingerprints),
                        waveform,
                    })
                })();
                // A stream that cannot be read leaves the others; the
                // clip fails only when none of its streams can be read.
                match variant {
                    Ok(variant) => variants.push(variant),
                    Err(error) if local_only || self.ends_run(&error) => return Err(error),
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
            }
            if let Some((remembered, revision)) = &remembered {
                let analyses = &mut remembered
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .analyses;
                for variant in &variants {
                    analyses.insert(
                        analysis_key(revision, &variant.source),
                        Analysis {
                            fingerprints: std::sync::Arc::clone(&variant.fingerprints),
                            flux: variant.flux.clone(),
                            waveform: variant.waveform.clone(),
                        },
                    );
                }
            }
            match failure {
                Some(error) if variants.is_empty() => Err(error),
                _ => Ok(variants),
            }
        };
        // Issue the longest reads first so the last worker does not inherit
        // a whole camera reel while all other workers are already idle.
        let mut jobs: Vec<_> = clips.iter().enumerate().collect();
        jobs.sort_by(|a, b| {
            b.1.duration
                .as_seconds()
                .total_cmp(&a.1.duration.as_seconds())
        });
        let mut outcomes = map_media(
            &jobs,
            |&(_, clip)| {
                if clip.audio.is_empty()
                    || requested.get(&clip.id) == Some(&AudioAnalysisSource::AllMixed)
                {
                    return false;
                }
                let pcm = clip.audio.iter().all(|a| a.is_float.is_some())
                    && (crate::isobmff::is_candidate(&clip.url)
                        || clip
                            .url
                            .extension()
                            .is_some_and(|e| e.eq_ignore_ascii_case("wav")));
                let simple_audio = clip.url.extension().is_some_and(|e| {
                    ["mp3", "aif", "aiff"]
                        .iter()
                        .any(|s| e.eq_ignore_ascii_case(s))
                });
                if self.backend.kind() == BackendKind::AppleNative {
                    return pcm;
                }
                if simple_audio
                    || clip
                        .url
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
                {
                    return true;
                }
                // Header-only classification. Low-rate AAC cores may require
                // a sidecar probe even when the sample description says LC.
                (crate::isobmff::is_candidate(&clip.url)
                    || clip
                        .url
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("m4a")))
                    && crate::isobmff::shared_movie(&clip.url)
                        .is_some_and(|m| m.audio().all(|t| t.sbr_from_header() == Some(false)))
            },
            |&(index, clip), local_only| {
                let outcome = analyse(clip, local_only);
                if local_only && outcome.is_err() && !cancelled(cancel) {
                    return None;
                }
                if let Some(p) = &progress
                    && !outcome.as_ref().is_err_and(|error| self.ends_run(error))
                {
                    let mut event = PipelineProgress::basic(
                        Phase::Fingerprint,
                        0,
                        total,
                        Some(clip.url.clone()),
                    );
                    if generate_waveform_previews && let Ok(variants) = &outcome {
                        let mut waveform = vec![0.0_f32; WAVEFORM_PREVIEW_BINS];
                        for preview in variants
                            .iter()
                            .filter_map(|variant| variant.waveform.as_ref())
                        {
                            for (combined, value) in waveform.iter_mut().zip(preview) {
                                *combined = combined.max(*value);
                            }
                        }
                        event.waveform = Some((clip.id.clone(), waveform));
                    }
                    let mut done = done.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    *done += 1;
                    event.completed = *done;
                    p(event);
                }
                Some((index, outcome))
            },
        );
        outcomes.sort_unstable_by_key(|(index, _)| *index);
        // One unreadable file is reported and left unmatched; the others
        // still synchronize. Results stay in input order.
        let mut analysed = Vec::with_capacity(clips.len());
        let mut warnings = Vec::new();
        for (clip, (_, outcome)) in clips.iter().zip(outcomes) {
            match outcome {
                Ok(variants) => analysed.push((*clip, variants)),
                Err(error) if self.ends_run(&error) => return Err(error),
                Err(error) => warnings.push(SyncWarning {
                    url: clip.url.clone(),
                    message: format!(
                        "The audio could not be read, so this file was left out of synchronization: {error}"
                    ),
                }),
            }
        }
        if let Some(p) = &progress {
            p(PipelineProgress::basic(
                Phase::Fingerprint,
                total,
                total,
                None,
            ));
        }

        // Refinement decodes the requested source again, so a stream chosen
        // here must be recorded, including the only stream of several that
        // could be read.
        let requested_source = |clip: &Clip| {
            requested
                .get(&clip.id)
                .copied()
                .unwrap_or(AudioAnalysisSource::Automatic)
        };
        let mut envelopes = Vec::new();
        if analysed.iter().all(|(_, variants)| variants.len() == 1) {
            let mut selected = HashMap::new();
            let mut features = Vec::with_capacity(analysed.len());
            for (clip, mut variants) in analysed {
                let variant = variants.pop().unwrap();
                if variant.source != requested_source(clip) {
                    selected.insert(clip.id.clone(), variant.source);
                }
                if !variant.flux.is_empty() {
                    envelopes.push((clip.id.clone(), variant.flux));
                }
                features.push(align_core::ClipFingerprints {
                    clip_id: clip.id.clone(),
                    fingerprints: std::sync::Arc::unwrap_or_clone(variant.fingerprints),
                });
            }
            return Ok(FingerprintRun {
                envelopes,
                features,
                selected_sources: selected,
                warnings,
            });
        }

        // Automatic multi-stream selection: most shared hashes wins.
        // Ties select the lowest channel index.
        let mut first_owner: rustc_hash::FxHashMap<u64, &ClipId> = Default::default();
        let mut shared: rustc_hash::FxHashSet<u64> = Default::default();
        for (clip, variants) in &analysed {
            let hashes: rustc_hash::FxHashSet<u64> = variants
                .iter()
                .flat_map(|v| v.fingerprints.iter().map(|f| f.hash))
                .collect();
            for h in hashes {
                match first_owner.get(&h) {
                    Some(owner) if **owner != clip.id => {
                        shared.insert(h);
                    }
                    Some(_) => {}
                    None => {
                        first_owner.insert(h, &clip.id);
                    }
                }
            }
        }
        let mut features = Vec::with_capacity(clips.len());
        let mut selected = HashMap::new();
        for (clip, variants) in analysed {
            let mut best = None::<(usize, usize)>;
            for (idx, v) in variants.iter().enumerate() {
                let score = v
                    .fingerprints
                    .iter()
                    .filter(|f| shared.contains(&f.hash))
                    .count();
                if best.is_none_or(|(_, s)| score > s) {
                    best = Some((idx, score));
                }
            }
            if let Some((idx, _)) = best {
                let mut variants = variants;
                let v = variants.swap_remove(idx);
                if v.source != requested_source(clip) {
                    selected.insert(clip.id.clone(), v.source);
                }
                if !v.flux.is_empty() {
                    envelopes.push((clip.id.clone(), v.flux));
                }
                features.push(align_core::ClipFingerprints {
                    clip_id: clip.id.clone(),
                    fingerprints: std::sync::Arc::unwrap_or_clone(v.fingerprints),
                });
            }
        }
        Ok(FingerprintRun {
            envelopes,
            features,
            selected_sources: selected,
            warnings,
        })
    }
}

/// Solves each evidence stage that changes the matches (waveform, then file
/// spans, then timecode) and selects the one placing the most clips; equal
/// counts retain the later stage. Cancellation keeps the stages solved so
/// far and selects the last. Returns the stages, the selected index, and
/// whether solving stopped early.
fn solve_stages(
    clips: &[Clip],
    evidence: [(align_core::SyncStageKind, &Vec<align_core::PairwiseMatch>); 3],
    match_policy: &align_core::MatchPolicy,
    progress: Option<&(dyn Fn(PipelineProgress) + Send + Sync)>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(Vec<align_core::SyncStage>, usize, bool), PipelineError> {
    let mut stages: Vec<align_core::SyncStage> = Vec::new();
    let mut solved: Option<&Vec<align_core::PairwiseMatch>> = None;
    for (kind, matches) in evidence {
        if cancelled(cancel) {
            if stages.is_empty() {
                return Err(PipelineError::Cancelled);
            }
            break;
        }
        // Without file spans or timecode a stage adds no evidence, and the
        // same matches would solve to the stage already kept.
        if solved.replace(matches) == Some(matches) {
            continue;
        }
        let stage = solve_stage(kind, clips, matches, match_policy);
        if stages
            .last()
            .is_none_or(|previous| previous.matches != stage.matches)
        {
            stages.push(stage);
            if let Some(p) = &progress {
                let mut event = PipelineProgress::basic(Phase::Solve, stages.len(), 3, None);
                event.completed_stage = Some(kind);
                p(event);
            }
        }
    }
    let stopped = cancelled(cancel);
    let selected = if stopped {
        stages.len() - 1
    } else {
        stages
            .iter()
            .enumerate()
            .max_by_key(|(index, stage)| (stage.synchronized_count(), *index))
            .map(|(index, _)| index)
            .expect("waveform stage is always present")
    };
    Ok((stages, selected, stopped))
}

fn solve_stage(
    kind: align_core::SyncStageKind,
    clips: &[Clip],
    matches: &[align_core::PairwiseMatch],
    match_policy: &align_core::MatchPolicy,
) -> align_core::SyncStage {
    let video_clips: HashSet<ClipId> = clips
        .iter()
        .filter(|c| c.kind == MediaKind::Video)
        .map(|c| c.id.clone())
        .collect();
    let solved = solve_graph(
        &clips.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
        matches,
        &video_clips,
        match_policy,
    );
    let clips_by_id: HashMap<&ClipId, &Clip> = clips.iter().map(|c| (&c.id, c)).collect();
    let mut islands = Vec::new();
    let mut unmatched = Vec::new();
    for island in solved {
        if island.placements.len() <= 1 {
            unmatched.extend(island.placements.iter().map(|p| p.clip_id.clone()));
            continue;
        }
        let placements = island
            .placements
            .into_iter()
            .filter_map(|placement| {
                let clip = clips_by_id.get(&placement.clip_id)?;
                Some(ClipPlacement {
                    clip_id: placement.clip_id,
                    mapping: TimeMap {
                        points: mapping_points(
                            placement.rate,
                            placement.offset,
                            &placement.mapping_points,
                            clip.duration.as_seconds(),
                        ),
                    },
                    confidence: placement.confidence,
                })
            })
            .collect();
        islands.push(SyncIsland {
            id: islands.len(),
            placements,
        });
    }
    unmatched.sort_by(|a, b| a.0.cmp(&b.0));
    align_core::SyncStage {
        kind,
        islands,
        unmatched,
        matches: matches
            .iter()
            .map(|m| MatchSummary {
                left: m.left.clone(),
                right: m.right.clone(),
                drift_ppm: ((m.rate - 1.0) * 1_000_000_000.0).round() / 1_000.0,
                offset: MediaTime::seconds(m.offset),
                confidence: m.confidence,
                anchors: m.anchors,
                covered: MediaTime::seconds(m.covered_seconds),
                residual: MediaTime::seconds(m.residual_seconds),
                evidence: Some(m.evidence),
            })
            .collect(),
    }
}

/// Mapping knots filtered to the clip range and re-anchored at both ends.
/// Affine fallbacks sampled at source 0…1 must span the full clip duration.
fn mapping_points(
    rate: f64,
    offset: f64,
    points: &[align_core::MapPoint],
    duration: f64,
) -> Vec<MappingPoint> {
    if points.len() < 2 {
        return vec![
            MappingPoint {
                source: MediaTime::seconds(0.0),
                island: MediaTime::seconds(offset),
            },
            MappingPoint {
                source: MediaTime::seconds(duration),
                island: MediaTime::seconds(rate * duration + offset),
            },
        ];
    }
    let map = align_core::PiecewiseTimeMapping::new(points.to_vec());
    let mut sources = vec![0.0];
    sources.extend(
        points
            .iter()
            .map(|p| p.source)
            .filter(|s| (0.0..=duration).contains(s)),
    );
    sources.push(duration);
    sources.sort_by(|a, b| a.total_cmp(b));
    let mut knots: Vec<(f64, f64)> = Vec::new();
    for source in sources {
        if knots
            .last()
            .is_some_and(|(s, _)| (s - source).abs() < align_core::TIME_TOLERANCE)
        {
            continue;
        }
        knots.push((source, map.value_at(source)));
    }
    align_core::PiecewiseTimeMapping::new(
        knots
            .into_iter()
            .map(|(source, island)| align_core::MapPoint::new(source, island))
            .collect(),
    )
    .points
    .into_iter()
    .map(|p| MappingPoint {
        source: MediaTime::seconds(p.source),
        island: MediaTime::seconds(p.island),
    })
    .collect()
}

/// Canonical ClipID: SHA256 hex (12 bytes) of `path\0duration-micros`.
/// Uses the same duration units across media backends.
pub fn clip_id_for(path: &str, duration_micros: i64) -> ClipId {
    let mut hasher = Sha256::new();
    hasher.update(path.as_bytes());
    hasher.update(b"\0");
    hasher.update(duration_micros.to_string().as_bytes());
    let digest = hasher.finalize();
    ClipId::new(
        digest[..12]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    )
}

struct TimelineRequest {
    path: PathBuf,
    sequence: Option<usize>,
}

struct ExpandedInputs {
    media: Vec<PathBuf>,
    timeline: Option<TimelineRequest>,
}

/// Reads the optional timeline and relinks its missing media, then lists
/// every file to inspect: the added media plus the timeline's media. The
/// relink runs before inspection so relinked files are inspected like
/// directly added media.
fn load_inputs(
    inputs: &[PipelineInput],
    options: &PipelineOptions,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(Option<align_core::TimelineDraft>, Vec<PathBuf>), PipelineError> {
    let expanded = expand(inputs)?;
    let draft = expanded
        .timeline
        .map(|t| {
            crate::timeline::read_with_proxies(&t.path, t.sequence, cancel, options.prefer_proxies)
                .map(|d| {
                    d.relinking_missing_media(
                        &expanded.media,
                        &options.redirects,
                        &options.manual_relinks,
                    )
                })
                .map_err(PipelineError::from)
        })
        .transpose()?;
    let mut urls = expanded.media;
    if let Some(d) = &draft {
        for url in d.media_urls() {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        urls.sort();
    }
    Ok((draft, urls))
}

/// Variable video timing does not affect audio sync, but constant-rate
/// interchange needs a CFR transcode.
fn frame_rate_warning(url: &Path, clip: &Clip) -> Option<SyncWarning> {
    use align_core::VideoFrameRateMode;
    let message = match clip.video.as_ref()?.frame_rate_mode? {
        VideoFrameRateMode::Variable => {
            "Variable frame rate detected. Audio synchronization remains sample-accurate, but FCP 7 XML can describe only a constant edit rate; transcode this source to CFR before frame-exact interchange."
        }
        VideoFrameRateMode::Unknown => {
            "This media container does not expose frame sample timing, so constant versus variable frame rate could not be verified. Audio synchronization is unaffected; transcode to CFR before frame-exact interchange."
        }
        _ => return None,
    };
    Some(SyncWarning {
        url: url.to_path_buf(),
        message: message.into(),
    })
}

/// Per-clip search accuracy: explicit clip overrides win, then the deepest
/// accuracy requested for any source or imported track the clip plays on.
fn search_overrides(
    clips: &[Clip],
    imported_timeline: Option<&align_core::ImportedTimeline>,
    options: &PipelineOptions,
) -> HashMap<ClipId, align_core::SearchAccuracy> {
    let mut search_overrides = options.search_overrides.clone();
    for clip in clips {
        let kind = clip.kind.as_str();
        let source = align_core::source_key_for_clip(
            &clip.url,
            clip.source_identifier.as_deref(),
            clip.media_span
                .as_ref()
                .map(|span| span.identifier.as_str()),
        );
        let mut keys = vec![format!("{kind}:{source}")];
        if let Some(timeline) = imported_timeline {
            keys = timeline
                .edits
                .iter()
                .filter(|edit| edit.clip_id == clip.id)
                .map(|edit| {
                    format!(
                        "{kind}:imported-{}-{:06}",
                        edit.media_type.as_str(),
                        edit.track_index
                    )
                })
                .collect();
        }
        // A media file used on several tracks is analysed once. Resolve
        // competing track budgets to the deepest requested search.
        let requested = keys
            .iter()
            .filter_map(|key| options.source_search_overrides.get(key))
            .max_by_key(|level| {
                align_core::SearchAccuracy::ALL
                    .iter()
                    .position(|item| item == *level)
            });
        if let Some(level) = requested {
            search_overrides.entry(clip.id.clone()).or_insert(*level);
        }
    }
    search_overrides
}

fn preview(
    m: &align_core::PairwiseMatch,
    stage: align_core::MatchPreviewStage,
) -> align_core::MatchPreview {
    align_core::MatchPreview {
        left: m.left.clone(),
        right: m.right.clone(),
        rate: m.rate,
        offset: m.offset,
        confidence: m.confidence,
        stage,
    }
}

fn expand(inputs: &[PipelineInput]) -> Result<ExpandedInputs, PipelineError> {
    let mut media = Vec::new();
    let mut timeline: Option<TimelineRequest> = None;
    for input in inputs {
        match input {
            PipelineInput::Timeline(path) | PipelineInput::TimelineSequence(path, _) => {
                if !(path.is_file() || crate::timeline::is_bundle(path) && path.is_dir()) {
                    return Err(PipelineError::Inaccessible {
                        path: path.clone(),
                        source: None,
                    });
                }
                if timeline.is_some() {
                    return Err(PipelineError::MultipleTimelines);
                }
                let sequence = match input {
                    PipelineInput::TimelineSequence(_, index) => Some(*index),
                    _ => None,
                };
                timeline = Some(TimelineRequest {
                    path: path.clone(),
                    sequence,
                });
            }
            PipelineInput::Media(path) => {
                let meta = std::fs::metadata(path).map_err(PipelineError::inaccessible(path))?;
                // An FCPXML bundle is a directory but one timeline.
                if meta.is_dir() && !crate::timeline::is_bundle(path) {
                    visit_dir(path, &mut media)?;
                    continue;
                }
                if crate::timeline::is_supported(path) {
                    if timeline.is_some() {
                        return Err(PipelineError::MultipleTimelines);
                    }
                    timeline = Some(TimelineRequest {
                        path: path.clone(),
                        sequence: None,
                    });
                } else if crate::is_supported(path) {
                    media.push(normalize(path));
                }
            }
        }
    }
    media.sort();
    media.dedup();
    Ok(ExpandedInputs { media, timeline })
}

fn visit_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), PipelineError> {
    let entries = std::fs::read_dir(dir).map_err(PipelineError::inaccessible(dir))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // A folder scan collects media; timelines inside it, including
        // FCPXML bundles, are not opened or scanned.
        if meta.is_dir() && !crate::timeline::is_bundle(&path) {
            visit_dir(&path, out)?;
        } else if meta.is_file() && crate::is_supported(&path) {
            out.push(normalize(&path));
        }
    }
    Ok(())
}

fn normalize(p: &Path) -> PathBuf {
    // Lexical normalization (no symlink resolution: identity must survive
    // relink scenarios where targets move between runs).
    p.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveform_preview_uses_real_amplitude_and_preserves_silence() {
        let mut accumulator = WaveformPreview::new(4.0);
        let mut samples = vec![0.0; align_core::fingerprint::SAMPLE_RATE as usize];
        samples.extend(vec![0.25; align_core::fingerprint::SAMPLE_RATE as usize]);
        samples.extend(vec![1.0; align_core::fingerprint::SAMPLE_RATE as usize]);
        samples.extend(vec![0.5; align_core::fingerprint::SAMPLE_RATE as usize]);
        accumulator.consume(&samples);
        let preview = accumulator.finish();
        assert_eq!(preview.len(), WAVEFORM_PREVIEW_BINS);
        assert!(preview.iter().all(|value| (0.0..=1.0).contains(value)));
        assert_eq!(preview.iter().copied().fold(0.0_f32, f32::max), 1.0);
        assert!(
            preview[..WAVEFORM_PREVIEW_BINS / 4]
                .iter()
                .all(|value| *value == 0.0)
        );
        assert!(preview[WAVEFORM_PREVIEW_BINS / 4] > 0.0);
        assert!(preview[WAVEFORM_PREVIEW_BINS / 2] > preview[WAVEFORM_PREVIEW_BINS / 4]);
        assert!(preview[WAVEFORM_PREVIEW_BINS * 3 / 4] < 1.0);
    }

    /// Evaluate an island map (linear interp/extrapolation on knots).
    fn island_at(knots: &[MappingPoint], source: f64) -> f64 {
        assert!(knots.len() >= 2);
        let (a, b) = if source <= knots[0].source.as_seconds() {
            (&knots[0], &knots[1])
        } else if source >= knots[knots.len() - 1].source.as_seconds() {
            (&knots[knots.len() - 2], &knots[knots.len() - 1])
        } else {
            let i = knots
                .iter()
                .position(|k| k.source.as_seconds() >= source)
                .unwrap_or(1)
                .max(1);
            (&knots[i - 1], &knots[i])
        };
        let span = b.source.as_seconds() - a.source.as_seconds();
        if span <= 0.0 {
            return a.island.as_seconds();
        }
        a.island.as_seconds()
            + (source - a.source.as_seconds()) / span
                * (b.island.as_seconds() - a.island.as_seconds())
    }

    /// Write a stereo 44.1 kHz float WAV: `delay_sec` of silence, then noise.
    fn write_delayed_wav(dir: &Path, name: &str, noise: &[f32], delay_sec: f64) -> PathBuf {
        let path = dir.join(name);
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 44100,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        for _ in 0..(delay_sec * 44100.0) as usize {
            w.write_sample(0.0f32).unwrap();
            w.write_sample(0.0f32).unwrap();
        }
        for &s in noise {
            w.write_sample(s).unwrap();
            w.write_sample(s).unwrap();
        }
        w.finalize().unwrap();
        path
    }

    fn write_mono_wav(dir: &Path, name: &str, samples: &[f32]) -> PathBuf {
        let path = dir.join(name);
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        for &sample in samples {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        path
    }

    fn noise(n: usize, seed: u64) -> Vec<f32> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((s >> 33) as f32 / u32::MAX as f32) * 2.0 - 1.0
            })
            .collect()
    }

    /// Raw RIFF writer with optional bext (date/time/timeref), link XML and
    /// iXML SPEED XML. `timeref_secs`: TimeReference in seconds at 48 kHz
    /// (also drives the BWF timecode display at 25 fps, like production files).
    fn write_bext_wav(
        dir: &Path,
        name: &str,
        body: &[f32],
        timeref_secs: Option<f64>,
        link_xml: Option<&str>,
    ) -> PathBuf {
        write_bext_wav_ixml(dir, name, body, timeref_secs, link_xml, None)
    }

    fn write_bext_wav_ixml(
        dir: &Path,
        name: &str,
        body: &[f32],
        timeref_secs: Option<f64>,
        link_xml: Option<&str>,
        ixml_xml: Option<&str>,
    ) -> PathBuf {
        let path = dir.join(name);
        let mut wav: Vec<u8> = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&[0u8; 4]);
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&3u16.to_le_bytes()); // FLOAT
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48000u32.to_le_bytes());
        wav.extend_from_slice(&(48000u32 * 2 * 4).to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(&32u16.to_le_bytes());
        if let Some(t) = timeref_secs {
            let mut bext = vec![0u8; 346];
            bext[320..330].copy_from_slice(b"2024-05-06");
            bext[330..338].copy_from_slice(b"12:34:56");
            let tref = (t * 48000.0) as u64;
            bext[338..346].copy_from_slice(&tref.to_le_bytes());
            wav.extend_from_slice(b"bext");
            wav.extend_from_slice(&346u32.to_le_bytes());
            wav.extend_from_slice(&bext);
        }
        if let Some(xml) = link_xml {
            wav.extend_from_slice(b"link");
            wav.extend_from_slice(&(xml.len() as u32).to_le_bytes());
            wav.extend_from_slice(xml.as_bytes());
            if xml.len() % 2 == 1 {
                wav.push(0);
            }
        }
        if let Some(xml) = ixml_xml {
            wav.extend_from_slice(b"iXML");
            wav.extend_from_slice(&(xml.len() as u32).to_le_bytes());
            wav.extend_from_slice(xml.as_bytes());
            if xml.len() % 2 == 1 {
                wav.push(0);
            }
        }
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&((body.len() * 2 * 4) as u32).to_le_bytes());
        for &s in body {
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }
        let size = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&size.to_le_bytes());
        std::fs::write(&path, &wav).unwrap();
        path
    }

    fn fixture_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("align-pipe-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Generate a clip with `ffmpeg`, skipping when the binary is absent.
    fn ffmpeg_clip(dir: &std::path::Path, name: &str, args: &[&str]) -> Option<PathBuf> {
        let out = dir.join(name);
        let status = std::process::Command::new("ffmpeg")
            .arg("-y")
            .arg("-v")
            .arg("error")
            .args(args)
            .arg(&out)
            .status();
        match status {
            Ok(s) if s.success() && out.is_file() => Some(out),
            _ => {
                eprintln!("SKIP: ffmpeg generation failed for {name}");
                None
            }
        }
    }

    /// Inspection that fails every file after `delay`; nothing else runs.
    struct FailingInspect {
        delay: std::time::Duration,
    }

    impl MediaBackend for FailingInspect {
        fn kind(&self) -> BackendKind {
            BackendKind::Portable
        }

        fn inspect(&self, _: &Path) -> Result<crate::backend::ProbeReport, crate::DecodeError> {
            std::thread::sleep(self.delay);
            Err(crate::DecodeError::Incomplete("unreadable".into()))
        }

        fn decode_mono_8k(
            &self,
            _: &Path,
            _: AudioAnalysisSource,
            _: &mut dyn FnMut(&[f32]) -> Result<(), crate::DecodeError>,
        ) -> Result<(), crate::DecodeError> {
            unreachable!()
        }

        fn decode_window_16k(
            &self,
            _: &Path,
            _: f64,
            _: f64,
            _: AudioAnalysisSource,
        ) -> Result<(f64, Vec<f32>), crate::DecodeError> {
            unreachable!()
        }

        fn decode_native(
            &self,
            _: &Path,
            _: usize,
            _: Option<(f64, Option<f64>)>,
            _: &mut dyn FnMut(crate::backend::NativeBlock) -> Result<(), crate::DecodeError>,
        ) -> Result<f64, crate::DecodeError> {
            unreachable!()
        }

        fn decode_native_i32(
            &self,
            _: &Path,
            _: usize,
            _: Option<(f64, Option<f64>)>,
            _: &mut dyn FnMut(crate::backend::NativeBlockI32) -> Result<(), crate::DecodeError>,
        ) -> Result<f64, crate::DecodeError> {
            unreachable!()
        }
    }

    fn failing_inspection(tag: &str, files: usize, delay_ms: u64) -> (PathBuf, Pipeline) {
        let dir = fixture_dir(tag);
        for index in 0..files {
            std::fs::write(dir.join(format!("{index:03}.wav")), b"").unwrap();
        }
        let pipe = Pipeline {
            backend: Box::new(FailingInspect {
                delay: std::time::Duration::from_millis(delay_ms),
            }),
            cache: Some(FingerprintCache::with_backend(
                Some(dir.join(".cache")),
                "failing-inspect",
            )),
            analyses: None,
        };
        (dir, pipe)
    }

    #[test]
    fn mixed_queue_limits_native_jobs_and_retries_in_source_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let jobs: Vec<_> = (0..72).collect();
        let active = AtomicUsize::new(0);
        let results = map_media(
            &jobs,
            |i| i % 3 != 0,
            |i, local_only| {
                if local_only && i % 5 == 0 {
                    return None;
                }
                if !local_only {
                    assert!(active.fetch_add(1, Ordering::SeqCst) < 4);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    active.fetch_sub(1, Ordering::SeqCst);
                }
                Some(*i)
            },
        );
        assert_eq!(results, jobs);
    }

    #[test]
    fn local_retries_run_while_another_local_job_is_slow() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        if align_core::parallel::worker_limit(8) <= INSPECT_WORKERS {
            return;
        }
        let slow_started = AtomicBool::new(false);
        let retry_ran = AtomicBool::new(false);
        let overlapped = AtomicBool::new(false);
        let jobs = [0, 1, 2, 3, 4];
        let results = map_media(
            &jobs,
            |_| true,
            |&i, local_only| {
                if local_only && i == 0 {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    slow_started.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(80));
                    while !retry_ran.load(Ordering::SeqCst) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    overlapped.store(retry_ran.load(Ordering::SeqCst), Ordering::SeqCst);
                    Some(i)
                } else if local_only {
                    None
                } else {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !slow_started.load(Ordering::SeqCst) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    retry_ran.store(true, Ordering::SeqCst);
                    Some(i)
                }
            },
        );
        assert_eq!(results, jobs);
        assert!(overlapped.load(Ordering::SeqCst));
    }

    /// Cancelling while every worker is busy used to end as "no media" once
    /// those files failed.
    #[test]
    fn cancelling_during_inspection_is_reported_as_cancelled() {
        let (dir, pipe) = failing_inspection("cancel-inspection", INSPECT_WORKERS, 400);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            pipe.synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &cancel,
            )
        });
        assert!(
            matches!(result, Err(PipelineError::Cancelled)),
            "{result:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Workers finish in any order; the completed count the progress bar
    /// shows must still only grow.
    #[test]
    fn inspection_progress_never_goes_backwards() {
        let (dir, pipe) = failing_inspection("inspection-progress", 400, 0);
        let counts = std::sync::Mutex::new(Vec::new());
        let progress = |event: PipelineProgress| {
            if event.phase == Phase::Inspect {
                counts.lock().unwrap().push(event.completed);
            }
        };
        let _ = pipe.synchronize(
            &[PipelineInput::Media(dir.clone())],
            &[],
            &PipelineOptions::default(),
            Some(&progress),
            &std::sync::atomic::AtomicBool::new(false),
        );
        let counts = counts.into_inner().unwrap();
        assert!(counts.len() > 400);
        assert!(
            counts.windows(2).all(|pair| pair[0] <= pair[1]),
            "{counts:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fixed_project_copy_repairs_every_sequence_and_preserves_source() {
        let dir = fixture_dir("fixed-project-copy");
        let media = dir.join("found");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::write(media.join("A.wav"), b"a").unwrap();
        std::fs::write(media.join("B.wav"), b"b").unwrap();
        let source = dir.join("edit.xml");
        let sequence = |name: &str, id: &str, path: &str| {
            format!(
                r#"<sequence><name>{name}</name><rate><timebase>25</timebase><ntsc>FALSE</ntsc></rate><media><audio><track><enabled>TRUE</enabled><locked>FALSE</locked><clipitem id="{id}"><name>{name}</name><in>0</in><out>25</out><start>0</start><end>25</end><file id="f{id}"><pathurl>file://{path}</pathurl><rate><timebase>25</timebase><ntsc>FALSE</ntsc></rate><duration>25</duration></file></clipitem></track></audio></media></sequence>"#
            )
        };
        let original = format!(
            "<?xml version=\"1.0\"?><xmeml>{}{}</xmeml>",
            sequence("One", "a", "/gone/A.wav"),
            sequence("Two", "b", "/gone/B.wav")
        );
        std::fs::write(&source, &original).unwrap();
        let destination = dir.join("edit-fixed.xml");
        let pipeline = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let count = pipeline
            .write_fixed_timeline_copy(
                &[
                    PipelineInput::Timeline(source.clone()),
                    PipelineInput::Media(media.clone()),
                ],
                &PipelineOptions::default(),
                &destination,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
        let fixed = std::fs::read_to_string(destination).unwrap();
        // Rewritten file URLs use URL separators and Premiere's
        // `file://localhost/C%3a/...` form on Windows, rather than Path::display's `C:\\...`.
        assert!(fixed.contains("/found/A.wav</pathurl>"));
        assert!(fixed.contains("/found/B.wav</pathurl>"));
        assert!(!fixed.contains("/gone/"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file whose audio cannot be read used to stop the whole run with a
    /// bare decoder message. It is now a warning naming the file, and the
    /// other files still synchronize.
    #[test]
    fn unreadable_audio_is_reported_and_the_rest_still_synchronizes() {
        let dir = fixture_dir("unreadable-audio");
        let body = noise(12 * 44100, 0x5EED);
        let a = write_delayed_wav(&dir, "a.wav", &body, 0.0);
        let b = write_delayed_wav(&dir, "b.wav", &body, 1.024);
        let Some(broken) = crate::sym::test_media::aac_noise(&dir, "broken.mp4", 9) else {
            return;
        };
        // The movie header survives; the audio it describes does not, so
        // neither Symphonia nor FFmpeg can decode it.
        let data = std::fs::read(&broken).unwrap();
        let mdat = data.windows(4).position(|w| w == b"mdat").unwrap();
        std::fs::write(&broken, &data[..mdat + 64]).unwrap();
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[
                    PipelineInput::Media(a),
                    PipelineInput::Media(b),
                    PipelineInput::Media(broken.clone()),
                ],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("one unreadable file does not stop synchronization");
        let warning = result
            .project
            .warnings
            .iter()
            .find(|warning| warning.url == broken)
            .expect("the unreadable file is named");
        assert!(
            warning.message.contains("left out of synchronization"),
            "{}",
            warning.message
        );
        let broken_id = &result
            .project
            .clips
            .iter()
            .find(|clip| clip.url == broken)
            .unwrap()
            .id;
        assert!(result.unmatched.contains(broken_id));
        assert_eq!(result.matches.len(), 1, "the readable files match");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The portable backend, except that analysing chosen files and sources
    /// fails like a decoder part way through the audio, after passing some
    /// samples on.
    struct FaultyAnalysis {
        native_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        fails: fn(&Path, AudioAnalysisSource) -> Option<crate::DecodeError>,
        /// Whether refinement windows of those sources fail too.
        windows_fail: bool,
    }

    impl MediaBackend for FaultyAnalysis {
        fn kind(&self) -> BackendKind {
            BackendKind::Portable
        }

        fn inspect(&self, path: &Path) -> Result<crate::backend::ProbeReport, crate::DecodeError> {
            crate::portable::PortableBackend.inspect(path)
        }

        fn decode_mono_8k(
            &self,
            path: &Path,
            source: AudioAnalysisSource,
            consume: &mut dyn FnMut(&[f32]) -> Result<(), crate::DecodeError>,
        ) -> Result<(), crate::DecodeError> {
            if let Some(error) = (self.fails)(path, source) {
                consume(&noise(8000, 99))?;
                return Err(error);
            }
            crate::portable::PortableBackend.decode_mono_8k(path, source, consume)
        }

        fn decode_window_16k(
            &self,
            path: &Path,
            start: f64,
            duration: f64,
            source: AudioAnalysisSource,
        ) -> Result<(f64, Vec<f32>), crate::DecodeError> {
            match (self.fails)(path, source) {
                Some(error) if self.windows_fail => Err(error),
                _ => crate::portable::PortableBackend
                    .decode_window_16k(path, start, duration, source),
            }
        }

        fn decode_native(
            &self,
            path: &Path,
            stream: usize,
            range: Option<(f64, Option<f64>)>,
            consume: &mut dyn FnMut(crate::backend::NativeBlock) -> Result<(), crate::DecodeError>,
        ) -> Result<f64, crate::DecodeError> {
            self.native_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::portable::PortableBackend.decode_native(path, stream, range, consume)
        }

        fn decode_native_i32(
            &self,
            path: &Path,
            stream: usize,
            range: Option<(f64, Option<f64>)>,
            consume: &mut dyn FnMut(
                crate::backend::NativeBlockI32,
            ) -> Result<(), crate::DecodeError>,
        ) -> Result<f64, crate::DecodeError> {
            crate::portable::PortableBackend.decode_native_i32(path, stream, range, consume)
        }
    }

    /// The portable backend, counting the decodes that analyse whole files
    /// (fingerprints) and the ones that read their openings (LTC).
    #[derive(Default)]
    struct CountingAnalysis {
        whole: std::sync::atomic::AtomicUsize,
        openings: std::sync::atomic::AtomicUsize,
    }

    impl MediaBackend for std::sync::Arc<CountingAnalysis> {
        fn kind(&self) -> BackendKind {
            BackendKind::Portable
        }

        fn inspect(&self, path: &Path) -> Result<crate::backend::ProbeReport, crate::DecodeError> {
            crate::portable::PortableBackend.inspect(path)
        }

        fn decode_mono_8k(
            &self,
            path: &Path,
            source: AudioAnalysisSource,
            consume: &mut dyn FnMut(&[f32]) -> Result<(), crate::DecodeError>,
        ) -> Result<(), crate::DecodeError> {
            self.whole
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::portable::PortableBackend.decode_mono_8k(path, source, consume)
        }

        fn decode_window_16k(
            &self,
            path: &Path,
            start: f64,
            duration: f64,
            source: AudioAnalysisSource,
        ) -> Result<(f64, Vec<f32>), crate::DecodeError> {
            crate::portable::PortableBackend.decode_window_16k(path, start, duration, source)
        }

        fn decode_native(
            &self,
            path: &Path,
            stream: usize,
            range: Option<(f64, Option<f64>)>,
            consume: &mut dyn FnMut(crate::backend::NativeBlock) -> Result<(), crate::DecodeError>,
        ) -> Result<f64, crate::DecodeError> {
            self.openings
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::portable::PortableBackend.decode_native(path, stream, range, consume)
        }

        fn decode_native_i32(
            &self,
            path: &Path,
            stream: usize,
            range: Option<(f64, Option<f64>)>,
            consume: &mut dyn FnMut(
                crate::backend::NativeBlockI32,
            ) -> Result<(), crate::DecodeError>,
        ) -> Result<f64, crate::DecodeError> {
            crate::portable::PortableBackend.decode_native_i32(path, stream, range, consume)
        }
    }

    #[test]
    fn a_batch_pipeline_analyses_shared_media_once_without_the_disk_cache() {
        let dir = tempfile::tempdir().unwrap();
        let body = noise(12 * 44100, 0xBA7C);
        let a = write_delayed_wav(dir.path(), "a.wav", &body, 0.0);
        let b = write_delayed_wav(dir.path(), "b.wav", &body, 1.5);
        let counts = std::sync::Arc::new(CountingAnalysis::default());
        let pipe = Pipeline {
            backend: Box::new(counts.clone()),
            cache: None,
            analyses: None,
        }
        .remembering_analysis();
        let inputs = [PipelineInput::Media(a), PipelineInput::Media(b)];
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let run = || {
            pipe.synchronize(&inputs, &[], &PipelineOptions::default(), None, &cancel)
                .unwrap()
        };
        let decodes = || {
            use std::sync::atomic::Ordering::Relaxed;
            (counts.whole.load(Relaxed), counts.openings.load(Relaxed))
        };
        let first = run();
        let analysed = decodes();
        assert!(analysed.0 > 0 && analysed.1 > 0, "{analysed:?}");
        let second = run();
        assert_eq!(decodes(), analysed);
        assert_eq!(first.islands.len(), 1);
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(&second).unwrap()
        );
    }

    fn faulty_pipeline(dir: &Path, backend: FaultyAnalysis) -> Pipeline {
        Pipeline {
            backend: Box::new(backend),
            cache: Some(FingerprintCache::with_backend(
                Some(dir.join(".cache")),
                "faulty-test",
            )),
            analyses: None,
        }
    }

    fn named(path: &Path, name: &str) -> bool {
        path.file_name().is_some_and(|file| file == name)
    }

    /// When the in-process decoder fails, FFmpeg decodes the file from the
    /// start into fresh state, for one stream and for a mix of all streams.
    /// Only one of the two files fails: samples it passed on before failing
    /// would shift it against the other.
    #[test]
    fn in_process_decode_failures_are_retried_with_ffmpeg() {
        if crate::ff::test_ffmpeg().is_none() {
            return;
        }
        let dir = fixture_dir("ffmpeg-retry");
        let body = noise(12 * 44100, 0xFA11);
        write_delayed_wav(&dir, "a.wav", &body, 0.0);
        write_delayed_wav(&dir, "b.wav", &body, 1.024);
        for audio_source in [
            AudioAnalysisSource::Automatic,
            AudioAnalysisSource::AllMixed,
        ] {
            let _ = std::fs::remove_dir_all(dir.join(".cache"));
            let pipe = faulty_pipeline(
                &dir,
                FaultyAnalysis {
                    native_reads: Default::default(),
                    fails: |path, _| {
                        named(path, "a.wav").then(|| {
                            crate::DecodeError::Symphonia("unexpected end of bitstream".into())
                        })
                    },
                    windows_fail: false,
                },
            );
            let options = PipelineOptions {
                audio_source,
                ..Default::default()
            };
            let result = pipe
                .synchronize(
                    &[PipelineInput::Media(dir.clone())],
                    &[],
                    &options,
                    None,
                    &std::sync::atomic::AtomicBool::new(false),
                )
                .unwrap();
            assert!(
                result.project.warnings.is_empty(),
                "{audio_source:?}: {:?}",
                result.project.warnings
            );
            assert_eq!(result.matches.len(), 1, "{audio_source:?}");
            let offset = result.matches[0].offset.as_seconds().abs();
            assert!((offset - 1.024).abs() < 0.001, "{audio_source:?}: {offset}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Automatic analysis of a file with several streams keeps the streams
    /// it can read. Refinement must decode the stream that was kept, not the
    /// first stream again.
    #[test]
    fn refinement_uses_the_stream_that_could_be_read() {
        let dir = fixture_dir("surviving-stream");
        let body = noise(12 * 44100, 0x57E4);
        write_delayed_wav(&dir, "a.wav", &body, 0.0);
        let delayed = write_delayed_wav(&dir, "b.wav", &body, 1.024);
        let Some(_) = ffmpeg_clip(
            &dir,
            "two-streams.mov",
            &[
                "-i",
                &delayed.to_string_lossy(),
                "-i",
                &delayed.to_string_lossy(),
                "-map",
                "0:a",
                "-map",
                "1:a",
                "-c:a",
                "pcm_s16le",
            ],
        ) else {
            return;
        };
        std::fs::remove_file(&delayed).unwrap();
        let pipe = faulty_pipeline(
            &dir,
            FaultyAnalysis {
                native_reads: Default::default(),
                fails: |path, source| {
                    (named(path, "two-streams.mov") && source.stream_index() == 0)
                        .then(|| crate::DecodeError::Incomplete("stream 0 is unreadable".into()))
                },
                windows_fail: true,
            },
        );
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
        assert!(
            result.project.warnings.is_empty(),
            "{:?}",
            result.project.warnings
        );
        assert_eq!(result.matches.len(), 1);
        assert!((result.matches[0].offset.as_seconds().abs() - 1.024).abs() < 0.001);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Clips finish analysis in any order; the completed count the progress
    /// bar shows must still only grow. The listener holds odd counts for a
    /// moment: if two workers could publish at once, the next count would
    /// overtake it.
    #[test]
    fn analysis_progress_never_goes_backwards() {
        let dir = fixture_dir("analysis-progress");
        for index in 0..16 {
            write_mono_wav(&dir, &format!("{index:03}.wav"), &noise(4_800, index));
        }
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let counts = std::sync::Mutex::new(Vec::new());
        let progress = |event: PipelineProgress| {
            if event.phase == Phase::Fingerprint && event.current.is_some() {
                if event.completed % 2 == 1 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                counts.lock().unwrap().push(event.completed);
            }
        };
        pipe.synchronize(
            &[PipelineInput::Media(dir.clone())],
            &[],
            &PipelineOptions::default(),
            Some(&progress),
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(counts.into_inner().unwrap(), (1..=16).collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FFmpeg ships with Align on Windows and Linux, so its absence is a
    /// broken installation that ends the run. On macOS it reads only MXF and
    /// development builds may lack it; those files are left out instead.
    #[test]
    fn missing_ffmpeg_ends_the_run_only_where_it_ships() {
        let missing = PipelineError::Decode(crate::DecodeError::FfmpegMissing("ffmpeg".into()));
        let dir = fixture_dir("ffmpeg-policy");
        let portable = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        assert!(portable.ends_run(&missing));
        assert!(portable.ends_run(&PipelineError::Cancelled));
        #[cfg(target_os = "macos")]
        {
            let apple = Pipeline::new_in(BackendKind::AppleNative, Some(dir.join(".cache")));
            assert!(!apple.ends_run(&missing));
            assert!(apple.ends_run(&PipelineError::Cancelled));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_and_relink_warnings_reach_project() {
        // draft.warnings (import findings + relink notes) used to die in
        // the draft: the session must surface them next to decode warnings.
        let dir = fixture_dir("warnmerge");
        let tone = write_mono_wav(&dir, "tone.wav", &noise(48_000, 7));
        let xml = dir.join("edit.xml");
        let uri = format!("file://{}", tone.display());
        std::fs::write(
            &xml,
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<xmeml version="4">
<sequence>
<name>W</name>
<rate><timebase>25</timebase><ntsc>FALSE</ntsc></rate>
<media>
<audio>
<track>
<enabled>TRUE</enabled><locked>FALSE</locked>
<clipitem id="au1">
<name>Tone</name>
<enabled>TRUE</enabled>
<in>0</in><out>25</out><start>0</start><end>25</end>
<filter><effect><name>Gain</name><effectid>gain</effectid></effect></filter>
<file id="fa"><name>Tone</name><pathurl>{uri}</pathurl><rate><timebase>25</timebase><ntsc>FALSE</ntsc></rate><duration>50</duration></file>
</clipitem>
</track>
</audio>
</media>
</sequence>
</xmeml>"#
            ),
        )
        .unwrap();
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let project = pipe
            .open_with(&[PipelineInput::Timeline(xml)], &PipelineOptions::default())
            .expect("open");
        assert!(
            project
                .warnings
                .iter()
                .any(|w| w.message.contains("passed through to Premiere XML")),
            "warnings={:?}",
            project
                .warnings
                .iter()
                .map(|w| &w.message)
                .collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn portable_cfr_b_frames_do_not_warn_variable_timing() {
        let dir = fixture_dir("cfr-b-frames");
        let Some(clip) = ffmpeg_clip(
            &dir,
            "b-frames.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=25:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "mpeg4",
                "-bf",
                "2",
                "-c:a",
                "aac",
                "-shortest",
            ],
        ) else {
            return;
        };
        let timing = crate::ff::inspect_full(&clip).unwrap().video.unwrap();
        assert_eq!(timing.mode, align_core::VideoFrameRateMode::Constant);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(clip)],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
        assert!(
            result
                .project
                .warnings
                .iter()
                .all(|w| !w.message.contains("Variable frame rate")),
            "{:?}",
            result.project.warnings
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn portable_vfr_walk_classifies_variable_and_warns() {
        // 30 fps + 15 fps segments concatenated = genuinely variable
        // packet durations.
        let dir = fixture_dir("vfr");
        let seg = |name: &str, rate: u32| {
            ffmpeg_clip(
                &dir,
                name,
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc=size=320x240:rate={rate}:duration=2"),
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=4",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:v",
                    "mpeg4",
                    "-c:a",
                    "aac",
                    "-shortest",
                ],
            )
        };
        let (Some(seg1), Some(seg2)) = (seg("seg1.mp4", 30), seg("seg2.mp4", 15)) else {
            return;
        };
        std::fs::write(
            dir.join("concat.txt"),
            format!("file '{}'\nfile '{}'\n", seg1.display(), seg2.display()),
        )
        .unwrap();
        let vfr = dir.join("vfr.mp4");
        let joined = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
                &dir.join("concat.txt").to_string_lossy(),
                "-c",
                "copy",
            ])
            .arg(&vfr)
            .status();
        if !joined.is_ok_and(|s| s.success()) || !vfr.is_file() {
            eprintln!("SKIP: ffmpeg concat failed");
            return;
        }
        // 1. The probe's packet walk classifies variable durations.
        let timing = crate::ff::inspect_full(&vfr).unwrap().video.expect("walk");
        assert_eq!(timing.mode, align_core::VideoFrameRateMode::Variable);
        // 2. A full sync surfaces the CFR caveat on the clip.
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(vfr)],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline");
        assert!(
            result
                .project
                .warnings
                .iter()
                .any(|w| w.message.contains("Variable frame rate detected")),
            "warnings={:?}",
            result
                .project
                .warnings
                .iter()
                .map(|w| &w.message)
                .collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn portable_single_frame_container_warns_unverifiable_timing() {
        // One video packet: fewer than 2 timing samples, so the walk
        // reports Unknown and the pipeline warns instead of guessing CFR.
        let dir = fixture_dir("vfr1");
        let Some(one) = ffmpeg_clip(
            &dir,
            "one.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=25:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-frames:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "mpeg4",
                "-c:a",
                "aac",
                "-shortest",
            ],
        ) else {
            return;
        };
        let timing = crate::ff::inspect_full(&one).unwrap().video.expect("walk");
        assert_eq!(timing.mode, align_core::VideoFrameRateMode::Unknown);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(one)],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline");
        assert!(
            result
                .project
                .warnings
                .iter()
                .any(|w| w.message.contains("does not expose frame sample timing")),
            "warnings={:?}",
            result
                .project
                .warnings
                .iter()
                .map(|w| &w.message)
                .collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_disk_cache_recomputes_ffprobe_video_timing() {
        let (Some(ffmpeg), Some(ffprobe)) = (crate::ff::test_ffmpeg(), crate::ff::test_ffprobe())
        else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("clip.mts");
        let status = crate::process::command(ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x120:rate=25:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
                "-c:v",
                "mpeg2video",
                "-c:a",
                "mp2",
                "-f",
                "mpegts",
            ])
            .arg(&media)
            .status()
            .unwrap();
        assert!(status.success());

        use align_core::{VideoFrameRateMode, VideoTimingInspection};
        let cache_dir = dir.path().join("cache");
        let cache = FingerprintCache::with_backend(Some(cache_dir.clone()), "portable-timing1");
        let ffprobe = ffprobe.canonicalize().unwrap();
        let decoder = format!(
            "{}:{}",
            ffprobe.display(),
            align_core::cache::media_revision(&ffprobe).unwrap()
        );
        let stale = VideoTimingInspection {
            frame_duration: Some(MediaTime::new(1, 25)),
            mode: VideoFrameRateMode::Variable,
        };
        cache.save_video_timing(&media, &decoder, stale);
        let inputs = [PipelineInput::Media(media.clone())];
        let inspect = |enabled| {
            let pipe = Pipeline::with_cache_settings(
                BackendKind::Portable,
                Some(cache_dir.clone()),
                CacheSettings {
                    enabled,
                    retention_days: None,
                },
            );
            let project = pipe.open(&inputs).unwrap();
            project.clips[0].video.as_ref().unwrap().frame_rate_mode
        };
        assert_eq!(inspect(true), Some(VideoFrameRateMode::Variable));
        assert_eq!(inspect(false), Some(VideoFrameRateMode::Constant));
        assert_eq!(cache.load_video_timing(&media, &decoder), Some(stale));
    }

    #[test]
    fn independent_groups_and_singleton_survive_export() {
        use align_core::export::{ExportTimeline, TimelineExportFormat};
        let dir = fixture_dir("independent-groups");
        for (prefix, seed) in [("one", 0x123), ("two", 0x987)] {
            let body = noise(24 * 44100, seed);
            write_delayed_wav(&dir, &format!("{prefix}-a.wav"), &body, 0.0);
            write_delayed_wav(&dir, &format!("{prefix}-b.wav"), &body, 1.25);
        }
        write_delayed_wav(&dir, "unrelated.wav", &noise(24 * 44100, 0x555), 0.0);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(result.project.clips.len(), 5);
        assert_eq!(result.islands.len(), 2);
        assert_eq!(result.unmatched.len(), 1);
        assert_eq!(result.matches.len(), 2);
        let name = |id: &ClipId| {
            result
                .project
                .clips
                .iter()
                .find(|c| &c.id == id)
                .unwrap()
                .url
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
        };
        assert_eq!(name(&result.unmatched[0]), "unrelated.wav");
        for island in &result.islands {
            assert_eq!(island.placements.len(), 2);
            let a = island
                .placements
                .iter()
                .find(|p| name(&p.clip_id).ends_with("-a.wav"))
                .unwrap();
            let b = island
                .placements
                .iter()
                .find(|p| name(&p.clip_id).ends_with("-b.wav"))
                .unwrap();
            assert_eq!(
                name(&a.clip_id).split('-').next(),
                name(&b.clip_id).split('-').next()
            );
            for t in [2.0, 12.0, 22.0] {
                assert!(
                    (island_at(&a.mapping.points, t) - island_at(&b.mapping.points, t + 1.25))
                        .abs()
                        < 0.001
                );
            }
            for p in &island.placements {
                assert!(!align_core::drift::needs_correction_points(
                    &p.mapping.points
                ));
            }
        }
        for keep_unmatched in [true, false] {
            let timeline = ExportTimeline::from_result(&result, keep_unmatched).unwrap();
            let artifacts = crate::export::export_prepared_many(
                crate::export::ExportBatchRequest {
                    backend: &crate::portable::PortableBackend,
                    timelines: std::slice::from_ref(&timeline),
                    directory: &dir.join(format!("export-{keep_unmatched}")),
                    options: &crate::export::ExportOptions {
                        formats: vec![TimelineExportFormat::ResolveOTIO],
                        ..Default::default()
                    },
                    cancel: &std::sync::atomic::AtomicBool::new(false),
                },
                None,
            )
            .unwrap();
            let json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&artifacts[0].url).unwrap()).unwrap();
            let mut exported = HashMap::<String, usize>::new();
            for track in json["tracks"]["children"].as_array().unwrap() {
                for clip in track["children"].as_array().unwrap() {
                    if clip["OTIO_SCHEMA"] == "Clip.2" {
                        *exported
                            .entry(clip["name"].as_str().unwrap().to_string())
                            .or_default() += 1;
                    }
                }
            }
            assert_eq!(exported.len(), if keep_unmatched { 5 } else { 4 });
            assert_eq!(exported.contains_key("unrelated.wav"), keep_unmatched);
            assert!(exported.values().all(|&channels| channels == 2));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn known_clock_drift_survives_pipeline_and_export() {
        use crate::export::{ExportBatchRequest, ExportOptions, export_prepared_many};
        use align_core::export::{ExportTimeline, TimelineExportFormat};
        let body = noise(120 * 44100, 0xD21F7);
        for (tag, clock_rate) in [
            ("clock-flat", 1.0),
            ("clock-drift", 1.0008),
            ("clock-negative", 0.9992),
        ] {
            let dir = fixture_dir(tag);
            let a = write_delayed_wav(&dir, "a.wav", &body, 0.0);
            // Independent fixture resampling: B[t] contains A[t * clock_rate].
            let warped: Vec<f32> = (0..((body.len() - 1) as f64 / clock_rate) as usize)
                .map(|i| {
                    let pos = i as f64 * clock_rate;
                    let j = pos.floor() as usize;
                    body[j] + (body[j + 1] - body[j]) * (pos - j as f64) as f32
                })
                .collect();
            let b = write_delayed_wav(&dir, "b.wav", &warped, 2.0);
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
            let previews = std::sync::Mutex::new(Vec::new());
            let result = pipe
                .synchronize(
                    &[
                        PipelineInput::Media(a.clone()),
                        PipelineInput::Media(b.clone()),
                    ],
                    &[],
                    &PipelineOptions::default(),
                    Some(&|p: PipelineProgress| {
                        if let Some(preview) = p.preview {
                            previews.lock().unwrap().push(preview);
                        }
                    }),
                    &cancel,
                )
                .unwrap();
            assert!(
                result.unmatched.is_empty(),
                "{tag}: unmatched; previews={:?}",
                previews.lock().unwrap()
            );
            assert_eq!(result.islands.len(), 1, "{tag}");
            let map = |path: &Path| {
                let clip = result.project.clips.iter().find(|c| c.url == path).unwrap();
                &result.islands[0]
                    .placements
                    .iter()
                    .find(|p| p.clip_id == clip.id)
                    .unwrap()
                    .mapping
                    .points
            };
            for path in [&a, &b] {
                assert!(
                    map(path).windows(2).all(|w| {
                        w[1].source.as_seconds() > w[0].source.as_seconds()
                            && w[1].island.as_seconds() > w[0].island.as_seconds()
                    }),
                    "{tag}: non-monotonic mapping"
                );
            }
            for t in (1..120).map(f64::from) {
                let error = island_at(map(&a), t) - island_at(map(&b), 2.0 + t / clock_rate);
                assert!(error.abs() < 0.005, "{tag}: t={t}, error={error}");
            }
            let timeline = ExportTimeline::from_result(&result, true).unwrap();
            let output = dir.join("export");
            export_prepared_many(
                ExportBatchRequest {
                    backend: &crate::portable::PortableBackend,
                    timelines: std::slice::from_ref(&timeline),
                    directory: &output,
                    options: &ExportOptions {
                        formats: vec![TimelineExportFormat::ResolveOTIO],
                        ..ExportOptions::default()
                    },
                    cancel: &cancel,
                },
                None,
            )
            .unwrap();
            let corrected = output.join("Corrected Audio");
            let count = if corrected.exists() {
                let files: Vec<_> = std::fs::read_dir(corrected)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                for path in &files {
                    let reader = hound::WavReader::open(path).unwrap();
                    assert_eq!(reader.spec().sample_rate, 44100, "{tag}");
                    assert_eq!(reader.spec().channels, 2, "{tag}");
                    let item = timeline
                        .islands
                        .iter()
                        .flat_map(|i| &i.clips)
                        .find(|item| {
                            path.file_name()
                                .unwrap()
                                .to_string_lossy()
                                .starts_with(&format!(
                                    "{} –",
                                    item.clip.url.file_stem().unwrap().to_string_lossy()
                                ))
                        })
                        .unwrap();
                    let expected: u32 = item
                        .mapping_points
                        .windows(2)
                        .map(|w| {
                            ((w[1].island.as_seconds() - w[0].island.as_seconds()) * 44100.0)
                                .round() as u32
                        })
                        .sum();
                    assert_eq!(reader.duration(), expected, "{tag}: render length");
                    assert!(
                        item.mapping_points[0].source.as_seconds().abs() < 1.0 / 44100.0,
                        "{tag}: mapping omits source head: {:?}",
                        item.mapping_points
                    );
                    assert!(
                        (item.mapping_points.last().unwrap().source.as_seconds()
                            - item.source_duration())
                        .abs()
                            < 1.0 / 44100.0,
                        "{tag}: mapping omits source tail: {:?}",
                        item.mapping_points
                    );
                    let samples: Vec<f32> =
                        reader.into_samples::<f32>().map(Result::unwrap).collect();
                    assert!(
                        samples.iter().all(|v| v.is_finite()),
                        "{tag}: invalid samples"
                    );
                    assert!(
                        samples
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .all(|v| (v[0] - v[1]).abs() < 1e-6),
                        "{tag}: stereo divergence"
                    );
                }
                files.len()
            } else {
                0
            };
            assert_eq!(count, usize::from(clock_rate != 1.0), "{tag}: sidecars");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn adding_short_take_reuses_long_fingerprints_even_without_legacy_flux() {
        let dir = tempfile::tempdir().unwrap();
        let body = noise(40 * 44100, 0xBEEF);
        write_delayed_wav(dir.path(), "long-a.wav", &body, 0.0);
        write_delayed_wav(dir.path(), "long-b.wav", &body, 1.024);
        let inputs = [PipelineInput::Media(dir.path().to_owned())];
        let sync = |fails: fn(&Path, AudioAnalysisSource) -> Option<crate::DecodeError>| {
            faulty_pipeline(
                dir.path(),
                FaultyAnalysis {
                    native_reads: Default::default(),
                    fails,
                    windows_fail: false,
                },
            )
            .synchronize(
                &inputs,
                &[],
                &PipelineOptions::default(),
                None,
                &Default::default(),
            )
            .unwrap()
        };
        assert_eq!(sync(|_, _| None).matches.len(), 1);
        let envelopes: Vec<_> = std::fs::read_dir(dir.path().join(".cache"))
            .unwrap()
            .map(|file| file.unwrap().path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "flux1"))
            .collect();
        assert_eq!(
            envelopes.len(),
            2,
            "cold Balanced writes envelopes for long clips"
        );
        assert!(
            envelopes
                .iter()
                .all(|p| std::fs::metadata(p).unwrap().len() > 0)
        );
        // Simulate one entry from a release that only saved landmarks.
        std::fs::remove_file(&envelopes[0]).unwrap();
        write_delayed_wav(dir.path(), "short.wav", &body[44100..16 * 44100], 0.0);
        let warm =
            sync(|path, _| (!named(path, "short.wav")).then_some(crate::DecodeError::Cancelled));
        assert_eq!(warm.project.clips.len(), 3);
        assert!(warm.unmatched.is_empty());
    }

    #[test]
    fn disabled_disk_cache_recomputes_audio_analysis_and_preserves_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let body = noise(12 * 44100, 0xD15C);
        let a = write_delayed_wav(dir.path(), "a.wav", &body, 0.0);
        let b = write_delayed_wav(dir.path(), "b.wav", &body, 1.024);
        let clock = write_mono_wav(dir.path(), "ltc.wav", &crate::ltc::synthetic_ltc(0, 40, 25));

        let cache_dir = dir.path().join("cache");
        let cache = FingerprintCache::new(Some(cache_dir.clone()));
        let sample = align_core::cache::MediaSample::read(&a).unwrap();
        let key = align_core::SearchAccuracy::Balanced
            .cache_key(&AudioAnalysisSource::Automatic.cache_key());
        let cached = cache.entry(&sample, &key);
        cached.save(&[]);
        cached.save_waveform(&[0.0]);
        cached.save_flux(&[1]);
        cache.ltc_entry(&clock).unwrap().save(None);

        let payloads = || -> std::collections::BTreeMap<_, _> {
            std::fs::read_dir(&cache_dir)
                .unwrap()
                .map(|file| {
                    let file = file.unwrap();
                    (file.file_name(), std::fs::read(file.path()).unwrap())
                })
                .collect()
        };
        let original = payloads();
        assert_eq!(original.len(), 4);
        let pipe = Pipeline::with_cache_settings(
            BackendKind::Portable,
            Some(cache_dir.clone()),
            CacheSettings {
                enabled: false,
                retention_days: Some(0),
            },
        );
        let waveforms = std::sync::Mutex::new(Vec::new());
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(a), PipelineInput::Media(b)],
                &[],
                &PipelineOptions {
                    generate_waveform_previews: true,
                    ..Default::default()
                },
                Some(&|event| {
                    if let Some((_, waveform)) = event.waveform {
                        waveforms.lock().unwrap().push(waveform);
                    }
                }),
                &Default::default(),
            )
            .unwrap();
        assert_eq!(result.matches.len(), 1);
        assert!((result.matches[0].offset.as_seconds().abs() - 1.024).abs() < 0.001);
        let waveforms = waveforms.into_inner().unwrap();
        assert_eq!(waveforms.len(), 2);
        assert!(
            waveforms
                .iter()
                .all(|waveform| waveform.iter().any(|value| *value > 0.0))
        );

        let project = pipe.open(&[PipelineInput::Media(clock)]).unwrap();
        assert_eq!(
            project.clips[0].source_timecode().unwrap().text,
            "01:02:03:00"
        );
        assert_eq!(payloads(), original);
    }

    #[test]
    fn per_clip_search_override_reuses_only_compatible_cache() {
        let dir = fixture_dir("search-override");
        let body = noise(12 * 44100, 0xBCAD);
        write_delayed_wav(&dir, "a.wav", &body, 0.0);
        write_delayed_wav(&dir, "b.wav", &body, 1.024);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let inputs = [PipelineInput::Media(dir.clone())];
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let baseline = pipe
            .synchronize(&inputs, &[], &PipelineOptions::default(), None, &cancel)
            .unwrap();
        let cache = pipe.cache.as_ref().unwrap();
        let baseline_entries = cache.statistics().file_count;
        let id = baseline.project.clips[0].id.clone();
        let options = PipelineOptions {
            search_overrides: [(id, align_core::SearchAccuracy::Exhaustive)]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let result = pipe
            .synchronize(&inputs, &[], &options, None, &cancel)
            .unwrap();
        assert_eq!(
            cache.statistics().file_count,
            baseline_entries + 1,
            "only overridden clip needs another cache entry"
        );
        assert_eq!(result.search_overrides, options.search_overrides);
        assert_eq!(result.matches.len(), 1);
        assert!(result.unmatched.is_empty());
        assert!((result.matches[0].offset.as_seconds().abs() - 1.024).abs() < 0.001);
        assert_eq!(
            serde_json::from_slice::<align_core::SyncResult>(&serde_json::to_vec(&result).unwrap())
                .unwrap(),
            result
        );
        let restored = pipe
            .synchronize(&inputs, &[], &PipelineOptions::default(), None, &cancel)
            .unwrap();
        assert_eq!(restored, baseline);
        let source_options = PipelineOptions {
            source_search_overrides: [(
                format!("audio:{}", dir.display()),
                align_core::SearchAccuracy::Deep,
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        write_delayed_wav(&dir, "new.wav", &body, 2.048);
        let inherited = pipe
            .synchronize(&inputs, &[], &source_options, None, &cancel)
            .unwrap();
        assert_eq!(inherited.project.clips.len(), 3);
        assert_eq!(
            inherited.search_overrides.len(),
            3,
            "new source file must inherit the lane budget"
        );
        assert!(
            inherited
                .search_overrides
                .values()
                .all(|level| *level == align_core::SearchAccuracy::Deep)
        );
        assert!(inherited.unmatched.is_empty());
        let other = dir.join("other-source");
        std::fs::create_dir(&other).unwrap();
        write_delayed_wav(&other, "other.wav", &body, 3.072);
        let independent = pipe
            .synchronize(&inputs, &[], &source_options, None, &cancel)
            .unwrap();
        let other_id = &independent
            .project
            .clips
            .iter()
            .find(|clip| clip.url.parent() == Some(other.as_path()))
            .unwrap()
            .id;
        assert!(
            !independent.search_overrides.contains_key(other_id),
            "other folders inherit global search"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn search_levels_keep_independent_caches_and_reproducible_results() {
        use align_core::SearchAccuracy;
        let dir = fixture_dir("search-levels");
        let body = noise(12 * 44100, 0xFACE);
        let a = write_delayed_wav(&dir, "a.wav", &body, 0.0);
        let b = write_delayed_wav(&dir, "b.wav", &body, 1.024);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let inputs = [PipelineInput::Media(a), PipelineInput::Media(b)];
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let cache = pipe.cache.as_ref().unwrap();
        for (index, accuracy) in SearchAccuracy::ALL.into_iter().enumerate() {
            let options = PipelineOptions {
                search_accuracy: accuracy,
                ..Default::default()
            };
            let cold = pipe
                .synchronize(&inputs, &[], &options, None, &cancel)
                .unwrap();
            assert_eq!(cold.search_accuracy, accuracy);
            assert_eq!(cold.islands.len(), 1, "{accuracy:?}");
            assert!(cold.unmatched.is_empty(), "{accuracy:?}");
            assert_eq!(cold.matches.len(), 1);
            assert!(
                (cold.matches[0].offset.as_seconds().abs() - 1.024).abs() < 0.001,
                "{accuracy:?}: {:?}",
                cold.matches
            );
            assert_eq!(
                cache.statistics().file_count,
                (index + 1) * 2 + 2,
                "search levels must not reuse incompatible fingerprints"
            );
            let warm = pipe
                .synchronize(&inputs, &[], &options, None, &cancel)
                .unwrap();
            assert_eq!(warm, cold, "{accuracy:?}: warm cache changed result");
            let json = serde_json::to_value(&cold).unwrap();
            assert_eq!(
                serde_json::from_value::<align_core::SyncResult>(json.clone()).unwrap(),
                cold
            );
            assert_eq!(
                json.get("searchAccuracy").is_none(),
                accuracy == SearchAccuracy::Balanced,
                "legacy Balanced result encoding must remain unchanged"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn end_to_end_two_clips_share_one_island() {
        // WAV fixtures carry n_frames, so Symphonia probes duration without
        // ffprobe; the test exercises decode → fingerprint → match →
        // refine → solve with zero external binaries.
        let dir = fixture_dir("e2e");
        let body = noise(20 * 44100, 0xE2E);
        let a = write_delayed_wav(&dir, "a.wav", &body, 0.0);
        let _ = &a;
        let _ = write_delayed_wav(&dir, "b.wav", &body, 2.0);

        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let phases = std::sync::Mutex::new(Vec::new());
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                Some(&|p: PipelineProgress| {
                    phases.lock().expect("phases").push(p.phase.clone());
                }),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline");
        assert_eq!(
            result.islands.len(),
            1,
            "islands={:?}",
            result.islands.len()
        );
        assert!(result.unmatched.is_empty());
        assert_eq!(result.project.clips.len(), 2);
        let island = &result.islands[0];
        assert_eq!(island.placements.len(), 2);
        // Content alignment invariant: the same acoustic events must share
        // island time. A[0] == B[2.0] (B has a 2 s silence lead) and
        // A[10] == B[12], within 10 ms. NOTE: comparing knot islands
        // directly is wrong — knots of different clips live at different
        // source times; evaluate each map at the shared content point.
        let map_of: HashMap<&str, &Vec<MappingPoint>> = island
            .placements
            .iter()
            .map(|p| {
                let name = if p.clip_id == result.project.clips[0].id {
                    "first"
                } else {
                    "second"
                };
                (name, &p.mapping.points)
            })
            .collect();
        for (sa, sb) in [(0.0, 2.0), (10.0, 12.0)] {
            let ia = island_at(map_of["first"], sa);
            let ib = island_at(map_of["second"], sb);
            assert!((ia - ib).abs() < 0.01, "a[{sa}]={ia} b[{sb}]={ib}");
        }
        assert_eq!(result.matches.len(), 1);
        assert!(result.matches[0].confidence >= 0.55);
        let phases = phases.lock().expect("phases");
        assert!(phases.contains(&Phase::Inspect));
        assert!(phases.contains(&Phase::Solve));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_alignment_is_sample_exact() {
        use align_core::gcc_phat_align;
        let dir = fixture_dir("dbg");
        let body = noise(20 * 44100, 0xE2E);
        let a = write_delayed_wav(&dir, "a.wav", &body, 0.0);
        let b = write_delayed_wav(&dir, "b.wav", &body, 2.0);
        let backend = crate::portable::PortableBackend;
        use crate::backend::MediaBackend;
        let mut sa = Vec::new();
        backend
            .decode_mono_8k(&a, align_core::AudioAnalysisSource::Automatic, &mut |s| {
                sa.extend_from_slice(s);
                Ok(())
            })
            .unwrap();
        let mut sb = Vec::new();
        backend
            .decode_mono_8k(&b, align_core::AudioAnalysisSource::Automatic, &mut |s| {
                sb.extend_from_slice(s);
                Ok(())
            })
            .unwrap();
        // Post-delay-compensation lengths: content ± one FFT quantum of
        // silent ring-down (length exactness is not promised; bounded
        // emission + determinism are — see mono.rs).
        assert!(
            (sa.len() as isize - 160_000).abs() <= 800,
            "len={}",
            sa.len()
        );
        assert!(
            (sb.len() as isize - 176_000).abs() <= 800,
            "len={}",
            sb.len()
        );
        assert!(sa.len() >= 160_000 - 64 && sb.len() >= 176_000 - 64);
        // b starts with 2 s of digital silence.
        assert!(sb[..8000].iter().all(|v| *v == 0.0));
        assert!(sb[16000..24000].iter().any(|v| *v != 0.0));
        // Full-stream GCC: exactly 16000 samples = 2.0 s.
        let r = gcc_phat_align(&sa, &sb, 40000).expect("align");
        assert!(
            (r.lag_samples.abs() - 16000.0).abs() < 2.0,
            "lag={}",
            r.lag_samples
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pipeline_reads_ltc_from_audio_signal() {
        let dir = fixture_dir("ltc");
        let clock = crate::ltc::synthetic_ltc(0, 40, 25);
        let wav = write_mono_wav(&dir, "ltc.wav", &vec![0.0; clock.len()]);
        let native_reads = std::sync::Arc::<std::sync::atomic::AtomicUsize>::default();
        let pipe = faulty_pipeline(
            &dir,
            FaultyAnalysis {
                native_reads: native_reads.clone(),
                fails: |_, _| None,
                windows_fail: false,
            },
        );
        let inputs = [PipelineInput::Media(wav)];
        for _ in 0..2 {
            let project = pipe.open(&inputs).unwrap();
            assert!(project.clips[0].source_timecode().is_none());
        }
        assert_eq!(native_reads.load(std::sync::atomic::Ordering::Relaxed), 1);
        write_mono_wav(&dir, "ltc.wav", &clock);
        for _ in 0..2 {
            let project = pipe.open(&inputs).unwrap();
            let timecode = project.clips[0]
                .source_timecode()
                .expect("LTC source timecode");
            assert_eq!(timecode.text, "01:02:03:00");
            assert_eq!(timecode.frame_duration, MediaTime::new(1, 25));
        }
        assert_eq!(native_reads.load(std::sync::atomic::Ordering::Relaxed), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn apple_engine_end_to_end_matches_portable() {
        // Same fixtures through AVFoundation: one island, same content
        // alignment within 10 ms. ClipIDs may differ from portable
        // (duration rationals), so compare placements, not ids.
        let dir = fixture_dir("e2e-apple");
        let body = noise(20 * 44100, 0xE2E);
        write_delayed_wav(&dir, "a.wav", &body, 0.0);
        write_delayed_wav(&dir, "b.wav", &body, 2.0);

        let pipe = Pipeline::new_in(BackendKind::AppleNative, Some(dir.join(".cache")));
        assert_eq!(pipe.backend().kind(), BackendKind::AppleNative);
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("apple pipeline");
        assert_eq!(result.islands.len(), 1);
        assert!(result.unmatched.is_empty());
        let island = &result.islands[0];
        assert_eq!(island.placements.len(), 2);
        let by_id: HashMap<&ClipId, &Vec<MappingPoint>> = island
            .placements
            .iter()
            .map(|p| (&p.clip_id, &p.mapping.points))
            .collect();
        let ids: Vec<&&ClipId> = by_id.keys().collect();
        for (sa, sb) in [(0.0, 2.0), (10.0, 12.0)] {
            // Each clip's own map evaluated at the shared content points;
            // which placement is A vs B is resolved by best pairing.
            let pairs = [(ids[0], ids[1]), (ids[1], ids[0])];
            let best = pairs
                .iter()
                .map(|(a, b)| (island_at(by_id[*a], sa) - island_at(by_id[*b], sb)).abs())
                .fold(f64::INFINITY, f64::min);
            assert!(best < 0.01, "content misaligned: {best}");
        }
        assert_eq!(result.matches.len(), 1);
        assert!((result.matches[0].offset.as_seconds() - 2.0).abs() < 0.01);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clip_ids_are_canonical() {
        // Saved results, projects and corrections name clips by this id:
        // the first 12 bytes of SHA-256 of "path\0duration-micros".
        let a = clip_id_for("/v/a.wav", 20_000_000);
        assert_eq!(a.0, "60a48d05f560130698148106");
        assert_ne!(clip_id_for("/v/a.wav", 20_000_001), a);
    }

    #[test]
    fn bwf_enriches_clip() {
        use align_core::RecordingTimestampSource;
        let dir = fixture_dir("bwf");
        // TimeReference 45296 s @48 kHz → 2024-05-06T12:34:56Z + TC.
        let body = noise(10 * 48000, 0xBE);
        let wav = write_bext_wav(&dir, "take.wav", &body, Some(45_296.0), None);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline");
        let clip = result
            .project
            .clips
            .iter()
            .find(|c| c.url == wav)
            .expect("clip");
        assert_eq!(clip.recorded_at, Some(1_714_998_896));
        assert_eq!(
            clip.recorded_at_source,
            Some(RecordingTimestampSource::EmbeddedMetadata)
        );
        let tc = clip.audio[0].source_timecode.as_ref().expect("tc");
        assert_eq!(tc.text, "12:34:56:00");
        assert!(clip.media_span.is_none());
        assert!(clip.video.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spanned_parts_join_without_waveform() {
        use align_core::MatchEvidence;
        let dir = fixture_dir("span");
        // Acoustically unrelated parts of one link set must still join.
        let a_body = noise(10 * 48000, 0xAA);
        let b_body = noise(10 * 48000, 0xBB);
        // NOTE: link XML built per file below (actual name differs).
        let xml_a = "<LINK><ID>SET1</ID><FILE type=\"actual\"><FILENUMBER>1</FILENUMBER><FILENAME>p1.wav</FILENAME></FILE><FILE><FILENUMBER>2</FILENUMBER><FILENAME>p2.wav</FILENAME></FILE></LINK>";
        let xml_b = "<LINK><ID>SET1</ID><FILE><FILENUMBER>1</FILENUMBER><FILENAME>p1.wav</FILENAME></FILE><FILE type=\"actual\"><FILENUMBER>2</FILENUMBER><FILENAME>p2.wav</FILENAME></FILE></LINK>";
        write_bext_wav(&dir, "p1.wav", &a_body, None, Some(xml_a));
        write_bext_wav(&dir, "p2.wav", &b_body, None, Some(xml_b));
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline");
        assert_eq!(result.islands.len(), 1, "must join by span");
        assert!(result.unmatched.is_empty());
        assert_eq!(result.matches.len(), 1);
        let m = &result.matches[0];
        assert_eq!(m.evidence, Some(MatchEvidence::SpannedMetadata));
        assert!((m.covered.as_seconds() - 10.0).abs() < 0.01);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timecode_overlap_joins_without_waveform() {
        use align_core::MatchEvidence;
        let dir = fixture_dir("tc");
        // A[100..160] and B[120..180] by BWF timecode, unrelated audio.
        let a_body = noise(60 * 48000, 0xC1);
        let b_body = noise(60 * 48000, 0xC2);
        write_bext_wav(&dir, "a.wav", &a_body, Some(100.0), None);
        write_bext_wav(&dir, "b.wav", &b_body, Some(120.0), None);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline");
        // Trusted BWF overlap must produce a usable synchronized group,
        // even when the microphones carry unrelated waveforms.
        assert_eq!(result.islands.len(), 1);
        assert!(result.unmatched.is_empty());
        let placements = &result.islands[0].placements;
        assert_eq!(placements.len(), 2);
        let mapping = |name: &str| {
            let clip = result
                .project
                .clips
                .iter()
                .find(|c| c.url.file_name().unwrap() == name)
                .unwrap();
            &placements
                .iter()
                .find(|p| p.clip_id == clip.id)
                .unwrap()
                .mapping
                .points
        };
        for t in [0.0, 20.0, 39.0] {
            assert!(
                (island_at(mapping("a.wav"), t + 20.0) - island_at(mapping("b.wav"), t)).abs()
                    < 0.001
            );
        }
        assert_eq!(result.matches.len(), 1);
        let m = &result.matches[0];
        assert_eq!(m.evidence, Some(MatchEvidence::Timecode));
        // Left/right follow ClipID hash order; check offset magnitude and overlap.
        assert!(
            (m.offset.as_seconds().abs() - 20.0).abs() < 0.01,
            "offset={}",
            m.offset.as_seconds()
        );
        assert!((m.covered.as_seconds() - 40.0).abs() < 0.01);
        assert_eq!(result.stages.len(), 2);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let stopped = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                Some(&|event: PipelineProgress| {
                    if event.completed_stage == Some(align_core::SyncStageKind::Waveform) {
                        stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }),
                &stop,
            )
            .unwrap();
        assert!(stopped.stopped);
        assert!(
            stopped.matches.is_empty(),
            "later timecode rescue must not leak into stopped result"
        );
        assert_eq!(stopped.unmatched.len(), 2);
        assert_eq!(
            serde_json::from_slice::<align_core::SyncResult>(
                &serde_json::to_vec(&stopped).unwrap()
            )
            .unwrap(),
            stopped
        );
        assert_eq!(result.selected_stage, Some(1));
        assert_eq!(result.stages[0].kind, align_core::SyncStageKind::Waveform);
        assert_eq!(result.stages[1].kind, align_core::SyncStageKind::Timecode);
        let mut selected = result.clone();
        assert!(selected.select_stage(0));
        assert!(selected.matches.is_empty());
        assert_eq!(selected.unmatched.len(), 2);
        let assembly = || align_core::export_model::ExportAssemblyOptions {
            unmatched: align_core::export_model::UnmatchedPlacement::Remove,
            ..Default::default()
        };
        assert!(
            align_core::export_model::ExportTimeline::from_result_with_options(
                &selected,
                assembly()
            )
            .is_err()
        );
        let encoded = serde_json::to_vec(&selected).unwrap();
        let mut decoded: align_core::SyncResult = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, selected);
        let before = decoded.clone();
        assert!(!decoded.select_stage(99));
        assert_eq!(decoded, before);
        assert!(decoded.select_stage(1));
        let timeline = align_core::export_model::ExportTimeline::from_result_with_options(
            &decoded,
            assembly(),
        )
        .unwrap();
        assert_eq!(timeline.combined_island(1.0).clips.len(), 2);
        assert_eq!(decoded, result);
        let rejected = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[align_core::SyncConstraint::rejecting_pair(
                    m.left.clone(),
                    m.right.clone(),
                )],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
        assert!(rejected.matches.is_empty());
        assert!(rejected.stages.iter().all(|stage| stage.matches.is_empty()));
        assert_eq!(rejected.unmatched.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ixml_sets_display_bext_keeps_elapsed() {
        // EBU precedence: bext TimeReference drives elapsed even when the
        // redundant iXML timestamp copy disagrees; iXML RATE/FLAG drive
        // only the display label.
        let dir = fixture_dir("ixml");
        let body = noise(10 * 48000, 0x11);
        let ixml_a = r#"<?xml version="1.0" encoding="UTF-8"?><BWFXML><SPEED><TIMECODE_RATE>30000/1001</TIMECODE_RATE><TIMECODE_FLAG>DF</TIMECODE_FLAG><TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI>0</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI><TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO>47952000</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO><TIMESTAMP_SAMPLE_RATE>48000</TIMESTAMP_SAMPLE_RATE></SPEED></BWFXML>"#;
        let a = write_bext_wav_ixml(&dir, "a.wav", &body, Some(100.0), None, Some(ixml_a));
        // No bext at all: the iXML timestamp copy (3600 s) is the fallback.
        let ixml_b = r#"<?xml version="1.0" encoding="UTF-8"?><BWFXML><SPEED><TIMECODE_RATE>30000/1001</TIMECODE_RATE><TIMECODE_FLAG>DF</TIMECODE_FLAG><TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI>0</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI><TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO>172800000</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO><TIMESTAMP_SAMPLE_RATE>48000</TIMESTAMP_SAMPLE_RATE></SPEED></BWFXML>"#;
        let b = write_bext_wav_ixml(&dir, "b.wav", &body, None, None, Some(ixml_b));

        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let project = pipe
            .open(&[PipelineInput::Media(dir.clone())])
            .expect("open");
        let tc_of = |url: &PathBuf| {
            project
                .clips
                .iter()
                .find(|c| &c.url == url)
                .expect("clip")
                .audio[0]
                .source_timecode
                .clone()
                .expect("tc")
        };
        // bext wins: exactly 100 s elapsed, DF display at 29.97.
        let ta = tc_of(&a);
        assert!(
            (ta.as_seconds() - 100.0).abs() < 1e-9,
            "elapsed={}",
            ta.as_seconds()
        );
        assert!(ta.drop_frame);
        // Elapsed base stays the audio rate; the iXML rate lives only in
        // the derived display label.
        assert_eq!(ta.frame_number, 100 * 48_000);
        assert_eq!(ta.frame_duration, align_core::MediaTime::new(1, 48_000));
        assert_eq!(ta.text, "00:01:39;29");
        // iXML fallback: 3600 s elapsed → 01:00:00;00 DF anchor.
        let tb = tc_of(&b);
        assert!(
            (tb.as_seconds() - 3600.0).abs() < 1e-9,
            "elapsed={}",
            tb.as_seconds()
        );
        assert_eq!(tb.text, "01:00:00;00");
        assert_eq!(tb.frame_number, 172_800_000);

        #[cfg(target_os = "macos")]
        {
            // Cross-backend: AVFoundation inspect flows through the same
            // shared metadata seam, so labels and elapsed agree exactly.
            let apple = Pipeline::new_in(BackendKind::AppleNative, Some(dir.join(".cache-a")));
            let aproj = apple
                .open(&[PipelineInput::Media(dir.clone())])
                .expect("apple open");
            for url in [&a, &b] {
                let atc = aproj
                    .clips
                    .iter()
                    .find(|c| &c.url == url)
                    .expect("apple clip")
                    .audio[0]
                    .source_timecode
                    .clone()
                    .expect("apple tc");
                let ptc = tc_of(url);
                assert_eq!(atc, ptc, "backend mismatch for {}", url.display());
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn waveform_match_survives_conflicting_timecode() {
        use align_core::MatchEvidence;
        // Same audio (2 s silence lead on b ⇒ waveform offset −2 s) with
        // overlapping BWF timecodes implying a −10 s offset: the confident
        // waveform edge must stand and no timecode edge may second-guess it.
        let dir = fixture_dir("wvtc");
        let content = noise(20 * 48000, 0x9E);
        let mut lead = vec![0.0f32; 2 * 48000];
        lead.extend_from_slice(&content);
        write_bext_wav(&dir, "a.wav", &content, Some(100.0), None);
        write_bext_wav(&dir, "b.wav", &lead, Some(110.0), None);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline");
        assert_eq!(result.islands.len(), 1);
        assert!(result.unmatched.is_empty());
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].evidence, Some(MatchEvidence::Waveform));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serialized_timecode_clips_still_parse() {
        // Pre-core JSON shape (25 fps display grid) must keep parsing with
        // identical elapsed seconds — the struct shape never changed.
        let json = r#"{
            "id": "abc", "url": "/v/a.wav", "kind": "audio",
            "duration": {"value": 20000000, "timescale": 1000000},
            "audio": [{"sampleRate": 48000.0, "channels": 2,
                "bitDepth": null, "isFloat": null,
                "sourceTimecode": {"text": "12:34:56:00", "frameNumber": 1132400,
                    "frameDuration": {"value": 1, "timescale": 25},
                    "dropFrame": false}}],
            "video": null, "recordedAt": null, "recordedAtSource": null,
            "sourceIdentifier": null, "mediaSpan": null
        }"#;
        let clip: align_core::Clip = serde_json::from_str(json).expect("clip");
        let tc = clip.source_timecode().expect("tc");
        assert_eq!(tc.text, "12:34:56:00");
        assert!((tc.as_seconds() - 45_296.0).abs() < 1e-9);
    }

    #[test]
    fn temporal_policy_flows_into_result_untouched_matching() {
        use align_core::{MatchEvidence, TemporalMode};
        let dir = fixture_dir("tpol");
        let body = noise(12 * 44100, 0x70);
        write_delayed_wav(&dir, "a.wav", &body, 0.0);
        write_delayed_wav(&dir, "b.wav", &body, 2.0);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let mut options = PipelineOptions::default();
        options.temporal.default = TemporalMode::RecStart;
        let result = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &options,
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline");
        // Policy round-trips into the result; the waveform edge stands.
        assert_eq!(result.temporal_policy.default, TemporalMode::RecStart);
        assert_eq!(result.islands.len(), 1);
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].evidence, Some(MatchEvidence::Waveform));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_sync_results_parse_as_all_auto() {
        let json = r#"{"project":{"clips":[],"warnings":[],"importedTimeline":null},"islands":[],"unmatched":[],"matches":[]}"#;
        let result: align_core::SyncResult = serde_json::from_str(json).expect("parse");
        assert_eq!(
            result.temporal_policy,
            align_core::TemporalPolicy::default()
        );
        let mut result = result;
        result.temporal_policy.default = align_core::TemporalMode::RecStop;
        let back: align_core::SyncResult =
            serde_json::from_str(&serde_json::to_string(&result).expect("json")).expect("parse");
        assert_eq!(back.temporal_policy, result.temporal_policy);
    }

    #[test]
    fn mp4_video_inspect_finds_cfr_track() {
        use crate::backend::MediaBackend;
        let ffmpeg = match crate::ff::test_ffmpeg() {
            Some(b) => b,
            None => {
                eprintln!("SKIP: no ffmpeg binary");
                return;
            }
        };
        let dir = fixture_dir("mp4");
        let mp4 = dir.join("clip.mp4");
        // 3 s CFR 25 fps testsrc + sine: deterministic container.
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=1280x720:rate=25:duration=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "mpeg4",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&mp4)
            .status()
            .expect("spawn ffmpeg");
        if !status.success() {
            eprintln!("SKIP: ffmpeg mp4 generation failed");
            return;
        }
        let portable = crate::portable::PortableBackend
            .inspect(&mp4)
            .expect("inspect");
        assert!(portable.has_video);
        let v = portable.video.as_ref().expect("video probe");
        assert_eq!((v.width, v.height), (1280, 720));
        assert_eq!(v.mode, align_core::VideoFrameRateMode::Constant);
        assert_eq!(v.frame_duration, Some(align_core::MediaTime::new(1, 25)));
        assert!((portable.duration_seconds - 3.0).abs() < 0.1);
        assert_eq!(portable.audio_streams.len(), 1);

        #[cfg(target_os = "macos")]
        {
            let apple = crate::apple::AppleNativeBackend
                .inspect(&mp4)
                .expect("apple inspect");
            assert!(apple.has_video);
            let av = apple.video.as_ref().expect("apple video probe");
            assert_eq!((av.width, av.height), (1280, 720));
            // Same classifier, same verdict on a CFR file.
            assert_eq!(av.mode, align_core::VideoFrameRateMode::Constant);
            assert_eq!(av.frame_duration, v.frame_duration);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Canon writes clip metadata as XML beside each clip. Selecting a clip
    /// with its XML used to import the XML as a timeline and stop the run.
    #[test]
    fn camera_metadata_xml_beside_media_is_not_a_timeline() {
        let dir = fixture_dir("camera-xml");
        let body = noise(12 * 44100, 0xCA70);
        let a = write_delayed_wav(&dir, "A001C001.wav", &body, 0.0);
        let b = write_delayed_wav(&dir, "recorder.wav", &body, 1.024);
        let xml = dir.join("A001C001_220129AB_CANON.XML");
        std::fs::write(
            &xml,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Clip><ClipName>A001C001</ClipName></Clip>\n",
        )
        .unwrap();
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[
                    PipelineInput::Media(a),
                    PipelineInput::Media(xml),
                    PipelineInput::Media(b),
                ],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("camera XML is skipped like other non-media files");
        assert!(result.project.imported_timeline.is_none());
        assert_eq!(result.matches.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Timeline import reads only UTF-8. A UTF-16 project added beside media
    /// must say so rather than be skipped like camera metadata, or the run
    /// would continue without the project.
    #[test]
    fn timelines_in_other_encodings_are_reported_not_skipped() {
        let dir = fixture_dir("utf16-timeline");
        let media = write_mono_wav(&dir, "tone.wav", &noise(48_000, 3));
        let project = dir.join("edit.xml");
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(
            "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<xmeml version=\"5\"/>"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        std::fs::write(&project, bytes).unwrap();
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let error = pipe
            .open(&[PipelineInput::Media(media), PipelineInput::Media(project)])
            .expect_err("the project is not skipped");
        assert_eq!(
            error.to_string(),
            "Timeline import: Cannot read timeline edit.xml: stream did not contain valid UTF-8."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `.fcpxmld` bundle is a directory, but one timeline, not a folder of
    /// media to scan.
    #[test]
    fn fcpxml_bundles_beside_media_are_imported_as_timelines() {
        let dir = fixture_dir("fcpxml-bundle");
        let media = write_mono_wav(&dir, "c.wav", &noise(48_000, 5));
        let bundle = dir.join("Cut.fcpxmld");
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(
            bundle.join("Info.fcpxml"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<fcpxml version="1.10">
<resources>
<format id="r1" frameDuration="1/25s"/>
<asset id="a1" hasAudio="1"><media-rep src="file://{}"/></asset>
</resources>
<library><event><project name="Proj">
<sequence format="r1" name="Cut">
<spine><asset-clip ref="a1" name="C" offset="0s" duration="25/25s" start="0s"/></spine>
</sequence>
</project></event></library>
</fcpxml>"#,
                media.display()
            ),
        )
        .unwrap();
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let project = pipe
            .open(&[
                PipelineInput::Media(bundle.clone()),
                PipelineInput::Media(media),
            ])
            .expect("bundle imports");
        let timeline = project.imported_timeline.expect("imported timeline");
        assert_eq!(timeline.name, "Proj", "read from the bundle's Info.fcpxml");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A folder scan collects media only; a bundle inside the folder is a
    /// timeline, and its media are not loose clips.
    #[test]
    fn folder_scans_do_not_enter_fcpxml_bundles() {
        let dir = fixture_dir("bundle-in-folder");
        let loose = write_mono_wav(&dir, "a.wav", &noise(48_000, 6));
        let bundle = dir.join("Cut.fcpxmld");
        std::fs::create_dir_all(bundle.join("Media")).unwrap();
        std::fs::write(bundle.join("Info.fcpxml"), "<fcpxml version=\"1.10\"/>").unwrap();
        write_mono_wav(&bundle.join("Media"), "inside.wav", &noise(48_000, 7));
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let project = pipe.open(&[PipelineInput::Media(dir.clone())]).unwrap();
        let urls: Vec<_> = project.clips.iter().map(|clip| clip.url.clone()).collect();
        assert_eq!(urls, vec![loose]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn xml_inputs_are_explicit_not_silent() {
        let dir = fixture_dir("xml");
        let xml = dir.join("edit.xml");
        std::fs::write(&xml, "<xmeml></xmeml>").unwrap();
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        // A sequence-less file added as a path is still recognized as a
        // timeline and errors explicitly (no silent empty result).
        let err = pipe
            .synchronize(
                &[PipelineInput::Media(xml)],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect_err("xml must not silently pass");
        assert!(matches!(err, PipelineError::Timeline(_)));
        assert_eq!(
            err.to_string(),
            "Timeline import: No FCP 7 XML sequence was found in edit.xml."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeline_xml_resolves_against_inspected_clips() {
        let dir = fixture_dir("tl");
        let body = noise(10 * 44100, 0x71);
        write_delayed_wav(&dir, "a.wav", &body, 0.0);
        let media_url = format!("file://{}", dir.join("a.wav").display());
        let xml_text = format!(
            r#"<?xml version="1.0"?><xmeml version="4"><sequence><name>Cut</name>
<rate><timebase>25</timebase><ntsc>FALSE</ntsc></rate>
<media><audio><track>
<clipitem id="e1"><name>A</name><in>0</in><out>250</out><start>0</start><end>250</end>
<file id="f1"><pathurl>{media_url}</pathurl><rate><timebase>25</timebase><ntsc>FALSE</ntsc></rate><duration>250</duration></file>
</clipitem>
</track></audio></media>
</sequence></xmeml>"#
        );
        let xml = dir.join("edit.xml");
        std::fs::write(&xml, xml_text).unwrap();
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let result = pipe
            .synchronize(
                &[
                    PipelineInput::Media(dir.clone()),
                    PipelineInput::Timeline(xml),
                ],
                &[],
                &PipelineOptions {
                    source_search_overrides: [(
                        "audio:imported-audio-000001".to_string(),
                        align_core::SearchAccuracy::Deep,
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                },
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline");
        let timeline = result.project.imported_timeline.as_ref().expect("timeline");
        assert_eq!(
            result.search_overrides.get(&timeline.edits[0].clip_id),
            Some(&align_core::SearchAccuracy::Deep)
        );
        assert_eq!(timeline.name, "Cut");
        assert_eq!(timeline.edits.len(), 1);
        assert_eq!(timeline.edits[0].id, "e1");
        assert!((timeline.edits[0].timeline_end.as_seconds() - 10.0).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_dir_is_no_media() {
        let dir = fixture_dir("empty");
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let err = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect_err("empty");
        assert!(matches!(err, PipelineError::NoMedia));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mapping_points_span_full_duration() {
        use align_core::MapPoint;
        // Affine fallback (e.g. graph fallback sampled at source 0…1)
        // must still cover the whole clip, not collapse to a 1 s bar.
        let knots = mapping_points(1.0, 12.5, &[], 730.8);
        assert_eq!(knots.len(), 2);
        assert!((knots[0].source.as_seconds() - 0.0).abs() < 1e-9);
        assert!((knots[1].source.as_seconds() - 730.8).abs() < 1e-9);
        assert!((knots[0].island.as_seconds() - 12.5).abs() < 1e-9);
        assert!((knots[1].island.as_seconds() - 743.3).abs() < 1e-9);

        let degenerate = vec![MapPoint::new(0.0, 0.0), MapPoint::new(1.0, 1.0)];
        let knots = mapping_points(1.0, 0.0, &degenerate, 730.8);
        assert!((knots.first().expect("knots").source.as_seconds() - 0.0).abs() < 1e-9);
        assert!(
            (knots.last().expect("knots").source.as_seconds() - 730.8).abs() < 1e-9,
            "fallback knots must re-anchor at duration, got {:?}",
            knots.last().expect("knots").source
        );

        // Real propagated knots keep their interior points.
        let real = vec![
            MapPoint::new(4.37, 12.9),
            MapPoint::new(300.0, 310.0),
            MapPoint::new(715.4, 723.9),
        ];
        let knots = mapping_points(1.0, 8.5, &real, 720.3);
        assert!(knots.len() >= 3);
        assert!((knots.first().expect("knots").source.as_seconds() - 0.0).abs() < 1e-9);
        assert!((knots.last().expect("knots").source.as_seconds() - 720.3).abs() < 1e-9);
    }

    #[test]
    fn parallel_runs_are_bit_identical() {
        // Indexed ordered results: threads must never perturb output.
        let dir = fixture_dir("det");
        let body = noise(20 * 44100, 0xDE7);
        write_delayed_wav(&dir, "a.wav", &body, 0.0);
        write_delayed_wav(&dir, "b.wav", &body, 2.0);
        // Fresh caches per run so decode actually races.
        let run = || {
            let cache = dir.join(format!(
                "cache-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.subsec_nanos())
            ));
            let pipe = Pipeline::new_in(BackendKind::Portable, Some(cache));
            pipe.synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("pipeline")
        };
        let (a, b) = (run(), run());
        let ja = serde_json::to_string(&a).expect("json");
        let jb = serde_json::to_string(&b).expect("json");
        assert_eq!(ja, jb);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellation_during_matching_or_refinement_never_reports_success() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = fixture_dir("cancel-late");
        let body = noise(10 * 44100, 0xCA);
        write_delayed_wav(&dir, "a.wav", &body, 0.0);
        write_delayed_wav(&dir, "b.wav", &body, 1.0);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        for phase in [Phase::Fingerprint, Phase::Match, Phase::Refine] {
            let cancel = AtomicBool::new(false);
            let observed = AtomicBool::new(false);
            let result = pipe.synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                Some(&|event: PipelineProgress| {
                    if event.phase == phase {
                        observed.store(true, Ordering::Relaxed);
                        cancel.store(true, Ordering::Relaxed);
                    }
                }),
                &cancel,
            );
            assert!(
                observed.load(Ordering::Relaxed),
                "phase {phase:?} not exercised"
            );
            assert!(
                matches!(result, Err(PipelineError::Cancelled)),
                "{phase:?}: {result:?}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancelled_pipeline_reports_cancelled() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = fixture_dir("cancel");
        let body = noise(10 * 44100, 0xCA);
        write_delayed_wav(&dir, "a.wav", &body, 0.0);
        write_delayed_wav(&dir, "b.wav", &body, 1.0);
        let pipe = Pipeline::new_in(BackendKind::Portable, Some(dir.join(".cache")));
        let cancel = AtomicBool::new(false);
        cancel.store(true, Ordering::Relaxed);
        let err = pipe
            .synchronize(
                &[PipelineInput::Media(dir.clone())],
                &[],
                &PipelineOptions::default(),
                None,
                &cancel,
            )
            .expect_err("cancelled");
        assert!(matches!(err, PipelineError::Cancelled));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
