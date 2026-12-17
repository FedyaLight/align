//! Export preparation and format dispatch.
//!
//! An export first plans every audio file the timeline writers will reference
//! (drift corrections and AAF channel stems) and
//! attaches their paths to the timeline. The plan is then rendered job by job
//! with progress, and the timelines are written last. Prepared audio is
//! reused when its file name, which encodes its full identity, already exists.
//! Single and batch exports share the same preparation path.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use align_core::drift::needs_correction_points;
use align_core::export::fcpxml::FcpxmlOptions;
use align_core::export::model::{
    ExportIsland, ExportItem, ExportTimeline, TimelineExportError, TimelineExportFormat,
};
use align_core::export::premiere::PremiereOptions;
use align_core::model::file_name;
use align_core::staged::StagedFile;
use align_core::{MediaKind, MediaTime};

use crate::aaf::AafError;
use crate::backend::MediaBackend;
use crate::process::WaitError;
use crate::render::{
    ChannelStems, RenderError, render_channels_with_commit, render_drift_with_commit,
};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ExportArtifact {
    pub format: ExportArtifactFormat,
    pub url: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ExportArtifactFormat {
    #[serde(rename = "aaf")]
    Aaf,
    #[serde(rename = "resolveOTIO")]
    ResolveOTIO,
    #[serde(rename = "resolveScript")]
    ResolveScript,
    #[serde(rename = "resolveXML")]
    ResolveXML,
    #[serde(rename = "premiereXML")]
    PremiereXML,
    #[serde(rename = "finalCutProXML")]
    FinalCutProXML,
    #[serde(rename = "mediaFile")]
    MediaFile,
}

impl From<TimelineExportFormat> for ExportArtifactFormat {
    fn from(format: TimelineExportFormat) -> Self {
        match format {
            TimelineExportFormat::Aaf => Self::Aaf,
            TimelineExportFormat::ResolveOTIO => Self::ResolveOTIO,
            TimelineExportFormat::ResolveScript => Self::ResolveScript,
            TimelineExportFormat::ResolveXML => Self::ResolveXML,
            TimelineExportFormat::PremiereXML => Self::PremiereXML,
            TimelineExportFormat::FinalCutProXML => Self::FinalCutProXML,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExportJobProgress {
    pub completed: usize,
    pub total: usize,
    pub current: Option<PathBuf>,
    pub kind: ExportJobKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportJobKind {
    Audio,
    Media,
}

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error(transparent)]
    Timeline(#[from] TimelineExportError),
    #[error("Could not prepare {operation} audio for {file}: {source}")]
    Audio {
        file: String,
        operation: &'static str,
        #[source]
        source: RenderError,
    },
    #[error("Could not export media for {file}: {message}")]
    Media { file: String, message: String },
    #[error("Cannot read {file}: {source}")]
    Read {
        file: String,
        #[source]
        source: io::Error,
    },
    #[error("Cannot write export files: {0}")]
    Write(#[source] io::Error),
    #[error("The export folder “{}” is unavailable: {source}. Choose another destination.", path.display())]
    DestinationUnavailable {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("An export path already exists: {}. Choose another destination or move the existing file before trying again.", .0.display())]
    Conflict(PathBuf),
    #[error("Cannot build the timeline document: {0}")]
    Document(String),
    #[error(transparent)]
    Aaf(AafError),
    #[error("{0}")]
    Unsupported(&'static str),
    #[error("Cancelled.")]
    Cancelled,
}

impl ExportError {
    /// A render failure, named by the timeline media it was prepared from.
    fn audio(media: &Path, operation: &'static str, error: RenderError) -> Self {
        match error {
            RenderError::Cancelled => Self::Cancelled,
            RenderError::Write(e) if e.kind() == io::ErrorKind::Interrupted => Self::Cancelled,
            source => Self::Audio {
                file: file_name(media),
                operation,
                source,
            },
        }
    }

    pub(crate) fn read(path: &Path) -> impl FnOnce(io::Error) -> Self {
        let file = file_name(path);
        move |source| Self::Read { file, source }
    }

    fn media(path: &Path, message: impl std::fmt::Display) -> Self {
        Self::Media {
            file: file_name(path),
            message: message.to_string(),
        }
    }

    /// Media preservation reports cancellation as an interrupted write.
    fn write_or_cancelled(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::Interrupted {
            Self::Cancelled
        } else {
            Self::Write(error)
        }
    }
}

impl From<AafError> for ExportError {
    fn from(error: AafError) -> Self {
        match error {
            AafError::Cancelled => Self::Cancelled,
            other => Self::Aaf(other),
        }
    }
}

impl From<WaitError> for ExportError {
    fn from(error: WaitError) -> Self {
        match error {
            WaitError::Cancelled => Self::Cancelled,
            WaitError::Io(error) => Self::Write(error),
        }
    }
}

pub(crate) fn check_cancel(cancel: &AtomicBool) -> Result<(), ExportError> {
    if cancel.load(Ordering::Relaxed) {
        Err(ExportError::Cancelled)
    } else {
        Ok(())
    }
}

/// Check a selected directory without recreating it if it has disappeared.
pub fn check_export_directory(path: &Path) -> Result<(), ExportError> {
    tempfile::tempfile_in(path)
        .map(drop)
        .map_err(|source| ExportError::DestinationUnavailable {
            path: path.to_path_buf(),
            source,
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputPolicy {
    Replace,
    Protect,
}

impl OutputPolicy {
    fn check(self, path: &Path) -> Result<(), ExportError> {
        if self == Self::Replace {
            return Ok(());
        }
        match std::fs::symlink_metadata(path) {
            Ok(_) => Err(ExportError::Conflict(path.to_path_buf())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(ExportError::Write(error)),
        }
    }

    fn commit(self, staged: StagedFile, cancel: &AtomicBool) -> Result<(), ExportError> {
        if self == Self::Replace {
            return staged.commit().map_err(ExportError::Write);
        }
        let path = staged.destination().to_path_buf();
        staged.commit_new_cancellable(cancel).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                ExportError::Conflict(path)
            } else {
                ExportError::write_or_cancelled(error)
            }
        })
    }

    fn commit_sidecar(self, staged: StagedFile, cancel: &AtomicBool) -> io::Result<()> {
        if self == Self::Replace {
            return staged.commit();
        }
        let path = staged.destination().to_path_buf();
        match staged.commit_new_cancellable(cancel) {
            // Another export finished rendering the same content-addressed file.
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists && complete_sidecar(&path) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    fn write(
        self,
        path: &Path,
        contents: impl AsRef<[u8]>,
        executable: bool,
        cancel: &AtomicBool,
    ) -> Result<(), ExportError> {
        let staged = StagedFile::new(path).map_err(ExportError::Write)?;
        std::fs::write(staged.path(), contents).map_err(ExportError::Write)?;
        #[cfg(unix)]
        if executable {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o755));
        }
        #[cfg(not(unix))]
        let _ = executable;
        self.commit(staged, cancel)
    }
}

/// What an export produces, independent of the timeline and media engine.
#[derive(Clone, Debug)]
pub struct ExportOptions {
    pub formats: Vec<TimelineExportFormat>,
    /// Render drift-corrected audio for recorders whose clock drifts.
    pub correct_drift: bool,
    /// Premiere/Resolve XML: also write the sequence with camera audio replaced.
    pub include_replaced_sequence: bool,
    /// Group the source clips editors import by source folder: Premiere bins,
    /// Final Cut Pro keyword collections, and media pool folders from the
    /// Resolve import script. Sets `fcpxml.media_bins`.
    pub media_bins: bool,
    /// Copy each camera file with the synchronized recorder audio.
    pub include_media_files: bool,
    /// Override the AAF composition timecode rate used by Resolve. Picture
    /// source slots retain their native edit rates.
    pub aaf_frame_duration: Option<MediaTime>,
    pub fcpxml: FcpxmlOptions,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            formats: TimelineExportFormat::default_formats(),
            correct_drift: true,
            include_replaced_sequence: false,
            media_bins: false,
            include_media_files: false,
            aaf_frame_duration: None,
            fcpxml: FcpxmlOptions::default(),
        }
    }
}

impl ExportOptions {
    fn wants(&self, format: TimelineExportFormat) -> bool {
        self.formats.contains(&format)
    }
}

/// One synchronized timeline to export.
#[derive(Clone, Copy)]
struct ExportRequest<'a> {
    backend: &'a dyn MediaBackend,
    timeline: &'a ExportTimeline,
    directory: &'a Path,
    options: &'a ExportOptions,
    cancel: &'a AtomicBool,
}

/// One export action containing several independently synchronized sequences.
/// Premiere receives one multi-sequence project; formats whose containers hold
/// one timeline are written into numbered sequence folders.
pub struct ExportBatchRequest<'a> {
    pub backend: &'a dyn MediaBackend,
    pub timelines: &'a [ExportTimeline],
    pub directory: &'a Path,
    pub options: &'a ExportOptions,
    pub cancel: &'a AtomicBool,
}

pub fn export_prepared_many(
    request: ExportBatchRequest<'_>,
    progress: Option<&mut dyn FnMut(ExportJobProgress)>,
) -> Result<Vec<ExportArtifact>, ExportError> {
    export_batch(request, progress, OutputPolicy::Replace)
}

/// Exports to an existing folder without replacing any previous deliverables.
pub fn export_prepared_many_new(
    request: ExportBatchRequest<'_>,
    progress: Option<&mut dyn FnMut(ExportJobProgress)>,
) -> Result<Vec<ExportArtifact>, ExportError> {
    let cancel = request.cancel;
    check_export_directory(request.directory)?;
    let artifacts = export_batch(request, progress, OutputPolicy::Protect)?;
    check_cancel(cancel)?;
    Ok(artifacts)
}

/// Exports to an existing folder, replacing previous deliverables while
/// reusing complete prepared audio sidecars.
pub fn export_prepared_many_replacing(
    request: ExportBatchRequest<'_>,
    progress: Option<&mut dyn FnMut(ExportJobProgress)>,
) -> Result<Vec<ExportArtifact>, ExportError> {
    let cancel = request.cancel;
    check_export_directory(request.directory)?;
    let artifacts = export_batch(request, progress, OutputPolicy::Replace)?;
    check_cancel(cancel)?;
    Ok(artifacts)
}

/// Returns existing deliverable paths in `directory` that a protected export
/// would collide with.
pub fn export_conflicts(
    timelines: &[ExportTimeline],
    directory: &Path,
    options: &ExportOptions,
) -> Result<Vec<PathBuf>, ExportError> {
    let mut paths = Vec::new();
    match timelines {
        [] => return Ok(paths),
        [timeline] => {
            for &format in &options.formats {
                paths.push(document_path(directory, format));
            }
            if options.include_media_files {
                let combined = timeline.combined();
                for plan in media_file_plans(&combined, &directory.join("Media Files")) {
                    paths.push(plan.url);
                }
            }
        }
        many => {
            for &format in options
                .formats
                .iter()
                .filter(|&&format| is_batch_document(format))
            {
                paths.push(document_path(directory, format));
            }
            for (index, timeline) in many.iter().enumerate() {
                let seq_dir = directory.join(sequence_folder(index, &timeline.name));
                for &format in options
                    .formats
                    .iter()
                    .filter(|&&format| !is_batch_document(format))
                {
                    paths.push(document_path(&seq_dir, format));
                }
                if options.include_media_files {
                    let combined = timeline.combined();
                    for plan in media_file_plans(&combined, &seq_dir.join("Media Files")) {
                        paths.push(plan.url);
                    }
                }
            }
        }
    }
    let mut existing = Vec::new();
    for path in paths {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => existing.push(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(ExportError::Write(error)),
        }
    }
    Ok(existing)
}

#[derive(Default)]
struct BatchDocuments {
    premiere: Vec<(String, String)>,
    final_cut: Vec<String>,
    aaf: Vec<serde_json::Value>,
}

fn is_batch_document(format: TimelineExportFormat) -> bool {
    matches!(
        format,
        TimelineExportFormat::PremiereXML
            | TimelineExportFormat::FinalCutProXML
            | TimelineExportFormat::Aaf
    )
}

fn document_path(directory: &Path, format: TimelineExportFormat) -> PathBuf {
    let application = match format {
        TimelineExportFormat::Aaf => return directory.join("Align.aaf"),
        TimelineExportFormat::PremiereXML => "Adobe Premiere Pro",
        TimelineExportFormat::FinalCutProXML => "Final Cut Pro",
        _ => "DaVinci Resolve",
    };
    directory.join(format!("Align – {application}.{}", format.file_extension()))
}

fn document_artifact(directory: &Path, format: TimelineExportFormat) -> ExportArtifact {
    ExportArtifact {
        format: format.into(),
        url: document_path(directory, format),
    }
}

fn export_batch(
    request: ExportBatchRequest<'_>,
    mut progress: Option<&mut dyn FnMut(ExportJobProgress)>,
    policy: OutputPolicy,
) -> Result<Vec<ExportArtifact>, ExportError> {
    let ExportBatchRequest {
        backend,
        timelines,
        directory,
        options,
        cancel,
    } = request;
    if let [timeline] = timelines {
        return SequenceExport::prepare(
            ExportRequest {
                backend,
                timeline,
                directory,
                options,
                cancel,
            },
            false,
            policy,
        )?
        .write(progress, None);
    }
    if timelines.is_empty() {
        return Err(TimelineExportError::NoSynchronizedIslands.into());
    }

    std::fs::create_dir_all(directory).map_err(ExportError::Write)?;
    for &format in options
        .formats
        .iter()
        .filter(|&&format| is_batch_document(format))
    {
        policy.check(&document_path(directory, format))?;
    }
    let sequence_dirs: Vec<_> = timelines
        .iter()
        .enumerate()
        .map(|(index, timeline)| directory.join(sequence_folder(index, &timeline.name)))
        .collect();
    let requests = timelines
        .iter()
        .zip(&sequence_dirs)
        .map(|(timeline, directory)| ExportRequest {
            backend,
            timeline,
            directory,
            options,
            cancel,
        });
    // For protected exports, check every sequence before keeping any media,
    // and prepare every sequence before writing deliverables. CLI exports
    // keep their one-sequence-at-a-time preparation.
    let plans: Box<dyn Iterator<Item = Result<_, _>>> = if policy == OutputPolicy::Protect {
        let checked = requests
            .map(|request| Ok((request, SequenceExport::check(request, true, policy)?)))
            .collect::<Result<Vec<_>, ExportError>>()?;
        Box::new(
            checked
                .into_iter()
                .map(|(request, combined)| SequenceExport::stage(request, combined, policy))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .map(Ok),
        )
    } else {
        Box::new(requests.map(|request| SequenceExport::prepare(request, true, policy)))
    };
    let mut artifacts = Vec::new();
    let mut batch = BatchDocuments::default();
    for plan in plans {
        artifacts.extend(
            plan?.write(
                progress
                    .as_mut()
                    .map(|report| &mut **report as &mut dyn FnMut(ExportJobProgress)),
                Some(&mut batch),
            )?,
        );
    }
    if !batch.premiere.is_empty() {
        let xml = align_core::export::premiere::combine_project_documents(
            &batch.premiere,
            options.media_bins,
        )
        .map_err(ExportError::Document)?;
        let artifact = document_artifact(directory, TimelineExportFormat::PremiereXML);
        policy.write(&artifact.url, &xml, false, cancel)?;
        artifacts.push(artifact);
    }
    if !batch.final_cut.is_empty() {
        let xml = align_core::export::fcpxml::combine_documents(&batch.final_cut)
            .map_err(ExportError::Document)?;
        let artifact = document_artifact(directory, TimelineExportFormat::FinalCutProXML);
        policy.write(&artifact.url, &xml, false, cancel)?;
        artifacts.push(artifact);
    }
    if !batch.aaf.is_empty() {
        let manifest = serde_json::json!({"version": 3, "sequences": batch.aaf});
        let artifact = document_artifact(directory, TimelineExportFormat::Aaf);
        write_aaf_manifest(&manifest, &artifact.url, cancel, policy)?;
        artifacts.push(artifact);
    }
    Ok(artifacts)
}

fn sequence_folder(index: usize, name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|character| match character {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0' => '_',
            other => other,
        })
        .take(80)
        .collect();
    let safe = safe.trim().trim_end_matches('.').trim();
    format!(
        "Sequence {:02} – {}",
        index + 1,
        if safe.is_empty() { "Untitled" } else { safe }
    )
}

struct SequenceExport<'a> {
    request: ExportRequest<'a>,
    policy: OutputPolicy,
    audio: AudioPlan,
    media: Vec<MediaFilePlan>,
}

impl<'a> SequenceExport<'a> {
    fn prepare(
        request: ExportRequest<'a>,
        batch: bool,
        policy: OutputPolicy,
    ) -> Result<Self, ExportError> {
        let combined = Self::check(request, batch, policy)?;
        Self::stage(request, combined, policy)
    }

    /// Validates the request and checks its deliverables for conflicts,
    /// without creating anything. Returns the combined timeline.
    fn check(
        request: ExportRequest<'a>,
        batch: bool,
        policy: OutputPolicy,
    ) -> Result<ExportTimeline, ExportError> {
        let ExportRequest {
            timeline,
            directory,
            options,
            cancel,
            ..
        } = request;
        check_cancel(cancel)?;
        timeline.validate_audio_source_channels()?;
        if options.wants(TimelineExportFormat::Aaf) && options.include_replaced_sequence {
            return Err(ExportError::Unsupported(
                "AAF replaced sequence export is not implemented.",
            ));
        }
        for &format in options
            .formats
            .iter()
            .filter(|&&format| !batch || !is_batch_document(format))
        {
            policy.check(&document_path(directory, format))?;
        }
        // Combine up front, so the plan sees the starts the writers round.
        // Drift mappings are shift-invariant (relative source/island coords).
        let combined = timeline.combined();
        if options.include_media_files && policy == OutputPolicy::Protect {
            // Media file names follow their camera files, which keeping
            // session media does not move: a conflict is found before
            // anything is copied.
            for plan in media_file_plans(&combined, &directory.join("Media Files")) {
                policy.check(&plan.url)?;
            }
        }
        Ok(combined)
    }

    /// Keeps session media and plans the prepared audio and media files.
    fn stage(
        request: ExportRequest<'a>,
        mut combined: ExportTimeline,
        policy: OutputPolicy,
    ) -> Result<Self, ExportError> {
        let ExportRequest {
            directory,
            options,
            cancel,
            ..
        } = request;
        std::fs::create_dir_all(directory).map_err(ExportError::Write)?;
        crate::media_assets::preserve_export(
            &mut combined,
            directory,
            cancel,
            policy == OutputPolicy::Protect,
        )
        .map_err(ExportError::write_or_cancelled)?;

        let audio = AudioPlan::new(&combined, options, directory, cancel)?;
        let media = if options.include_media_files {
            let plans = media_file_plans(&audio.timeline, &directory.join("Media Files"));
            for plan in &plans {
                policy.check(&plan.url)?;
            }
            plans
        } else {
            Vec::new()
        };
        Ok(Self {
            request,
            policy,
            audio,
            media,
        })
    }

    fn write(
        self,
        progress: Option<&mut dyn FnMut(ExportJobProgress)>,
        mut batch: Option<&mut BatchDocuments>,
    ) -> Result<Vec<ExportArtifact>, ExportError> {
        let Self {
            request,
            policy,
            audio: plan,
            media: media_plans,
        } = self;
        let ExportRequest {
            backend,
            directory,
            options,
            cancel,
            ..
        } = request;
        let mut progress = Progress {
            report: progress,
            completed: 0,
            total: plan.jobs.len() + media_plans.len(),
        };
        // A stem may read a corrected file. Finish every drift writer before
        // opening stem inputs. The planner has already deduplicated destinations.
        let (drift, stems): (Vec<_>, Vec<_>) = plan
            .jobs
            .iter()
            .partition(|job| matches!(job.kind, AudioJobKind::Drift { .. }));
        for phase in [drift, stems] {
            render_audio_jobs(phase, backend, cancel, policy, &mut progress)?;
        }
        check_cancel(cancel)?;

        let prepared = &plan.timeline;
        let mut artifacts = write_artifacts(
            prepared,
            directory,
            options,
            policy,
            cancel,
            batch.as_deref_mut(),
        )?;
        if options.wants(TimelineExportFormat::Aaf) {
            let manifest = crate::aaf::timeline_manifest_with_frame_rate(
                prepared,
                options.aaf_frame_duration,
                cancel,
            )?;
            if let Some(batch) = batch {
                batch.aaf.push(manifest);
            } else {
                let artifact = document_artifact(directory, TimelineExportFormat::Aaf);
                write_aaf_manifest(&manifest, &artifact.url, cancel, policy)?;
                artifacts.push(artifact);
            }
        }
        if options.include_media_files {
            std::fs::create_dir_all(directory.join("Media Files")).map_err(ExportError::Write)?;
        }
        for plan in &media_plans {
            progress.report(&plan.video_url, ExportJobKind::Media);
            let file = export_media_file(backend, plan, cancel, policy)?;
            progress.complete(&plan.video_url, ExportJobKind::Media);
            artifacts.push(ExportArtifact {
                format: ExportArtifactFormat::MediaFile,
                url: file,
            });
        }
        Ok(artifacts)
    }
}

/// Audio files rendered at once. Each render streams one source through its
/// own decoder and writer.
const AUDIO_RENDER_WORKERS: usize = 2;

/// Renders `jobs` on a queue, longest first, so a worker that finishes a
/// short file starts the next one instead of waiting for its partner. The
/// first failure stops new jobs; the earliest failed job's error is returned.
fn render_audio_jobs(
    mut jobs: Vec<&AudioJob>,
    backend: &dyn MediaBackend,
    cancel: &AtomicBool,
    policy: OutputPolicy,
    progress: &mut Progress<'_>,
) -> Result<(), ExportError> {
    enum Event {
        Started(usize),
        Finished(usize, Result<(), ExportError>),
    }
    // Stable, so equal estimates keep the plan's order.
    jobs.sort_by(|left, right| right.seconds().total_cmp(&left.seconds()));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let (sender, events) = std::sync::mpsc::channel();
    let mut first_error: Option<(usize, ExportError)> = None;
    std::thread::scope(|scope| {
        for _ in 0..AUDIO_RENDER_WORKERS.min(jobs.len()) {
            let sender = sender.clone();
            let (jobs, next, failed) = (&jobs, &next, &failed);
            scope.spawn(move || {
                while !failed.load(Ordering::Relaxed) {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(index) else {
                        break;
                    };
                    let result = check_cancel(cancel).and_then(|()| {
                        let _ = sender.send(Event::Started(index));
                        job.render(backend, cancel, policy)
                    });
                    if result.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    let _ = sender.send(Event::Finished(index, result));
                }
            });
        }
        drop(sender);
        for event in events {
            match event {
                Event::Started(index) => progress.report(&jobs[index].media, ExportJobKind::Audio),
                Event::Finished(index, Ok(())) => {
                    progress.complete(&jobs[index].media, ExportJobKind::Audio);
                }
                Event::Finished(index, Err(error)) => {
                    if first_error
                        .as_ref()
                        .is_none_or(|(earliest, _)| index < *earliest)
                    {
                        first_error = Some((index, error));
                    }
                }
            }
        }
    });
    first_error.map_or(Ok(()), |(_, error)| Err(error))
}

struct Progress<'a> {
    report: Option<&'a mut dyn FnMut(ExportJobProgress)>,
    completed: usize,
    total: usize,
}

impl Progress<'_> {
    fn report(&mut self, current: &Path, kind: ExportJobKind) {
        if let Some(report) = self.report.as_deref_mut() {
            report(ExportJobProgress {
                completed: self.completed,
                total: self.total,
                current: Some(current.to_path_buf()),
                kind,
            });
        }
    }

    fn complete(&mut self, current: &Path, kind: ExportJobKind) {
        self.completed += 1;
        self.report(current, kind);
    }
}

// ------------------------------------------------------------ audio plan

/// An exclusive copy can be visible while still in progress, or truncated
/// after a disconnect. Our RIFF and RF64 writers put the PCM chunk last and
/// patch the container size on finalize.
fn complete_sidecar(path: &Path) -> bool {
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(Some(mut chunks)) = align_core::wav::Chunks::new(&mut file) else {
        return false;
    };
    while let Some(chunk) = chunks.next_chunk() {
        if &chunk.id == b"data" {
            return chunks
                .declared_riff_size()
                .and_then(|size| size.checked_add(8))
                == Some(chunks.length())
                && chunk.offset.checked_add(chunk.size) == Some(chunks.length());
        }
    }
    false
}

/// True when `path` is a regular file that looks like a truncated/corrupt
/// WAVE sidecar left behind by an interrupted write, so Align can safely
/// re-render and replace it while still refusing to touch unrelated files,
/// symlinks, or directories.
fn incomplete_sidecar(path: &Path) -> bool {
    use std::io::Read;

    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) || complete_sidecar(path) {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut prefix = [0u8; 4];
    let Ok(count) = file.read(&mut prefix) else {
        return false;
    };
    if count == 0 {
        return true;
    }
    let head = &prefix[..count];
    b"RIFF".starts_with(head) || b"RF64".starts_with(head) || b"BW64".starts_with(head)
}

/// Version of the prepared-audio formats, part of every sidecar's identity:
/// a change to how sidecars are rendered never reuses an older file.
const AUDIO_SIDECAR_REVISION: u32 = 16;

/// `"<media> – <label> – <identity hash>.wav"`. The readable part names the
/// file in an editor's bin; the hash keeps every rendering input, so a file
/// with this name can be reused as is.
fn sidecar_name(media: &Path, label: &str, identity: &[&str]) -> String {
    let stem = media
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("clip");
    let mut hash = blake3::Hasher::new();
    hash.update(&AUDIO_SIDECAR_REVISION.to_le_bytes());
    for part in identity {
        hash.update(&(part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    format!("{stem} – {label} – {}.wav", &hash.finalize().to_hex()[..16])
}

/// Every audio file one export renders, decided before rendering starts.
struct AudioPlan {
    /// The export timeline with each planned file attached to its items.
    timeline: ExportTimeline,
    /// Unique renders in timeline order.
    jobs: Vec<AudioJob>,
}

struct AudioJob {
    /// The timeline media this file is prepared from.
    media: PathBuf,
    kind: AudioJobKind,
}

enum AudioJobKind {
    Drift {
        destination: PathBuf,
        points: Vec<(f64, f64)>,
    },
    Stems {
        source: PathBuf,
        outputs: Vec<PathBuf>,
        bit_depth: Option<u32>,
        is_float: bool,
        source_start: f64,
        duration: f64,
    },
}

impl AudioPlan {
    fn new(
        combined: &ExportTimeline,
        options: &ExportOptions,
        directory: &Path,
        cancel: &AtomicBool,
    ) -> Result<Self, ExportError> {
        // Editors other than through AAF pick channels and ranges of the
        // original files themselves.
        let wants_aaf = options.wants(TimelineExportFormat::Aaf);
        let needs_drift = |item: &ExportItem| {
            options.correct_drift
                && item.clip.kind == MediaKind::Audio
                && needs_correction_points(&item.mapping_points)
        };
        let aaf_item = |item: &ExportItem| {
            wants_aaf && !item.clip.audio.is_empty() && item.is_enabled(MediaKind::Audio)
        };
        // A camera links its own QuickTime or MP4 file's channels in AAF, as
        // Resolve's AAF does, when its selection lies within the file's
        // sound, which can end before its picture. Other files, such as
        // MXF, whose sound often lives in other files, keep their stems.
        let mut sound_lengths: HashMap<PathBuf, Option<u64>> = HashMap::new();
        if wants_aaf {
            for item in combined.islands.iter().flat_map(|island| &island.clips) {
                if item.clip.video.is_some() && !sound_lengths.contains_key(&item.clip.url) {
                    let length = crate::isobmff::ama_metadata(&item.clip.url).and_then(|meta| {
                        meta["streams"]
                            .as_array()?
                            .iter()
                            .find(|stream| stream["codec_type"] == "audio")?["duration_ts"]
                            .as_u64()
                    });
                    sound_lengths.insert(item.clip.url.clone(), length);
                }
            }
        }
        let aaf_direct = |item: &ExportItem| {
            let rate = item.clip.audio.first().map_or(48_000.0, |a| a.sample_rate);
            let within = sound_lengths
                .get(&item.clip.url)
                .copied()
                .flatten()
                .is_some_and(|length| {
                    ((item.precision_source_start() + item.precision_source_duration()) * rate)
                        .round() as u64
                        <= length
                });
            aaf_item(item)
                && item.clip.video.is_some()
                && within
                && !item.is_retimed(MediaKind::Audio)
        };
        let needs_precision = |item: &ExportItem| aaf_item(item) && !aaf_direct(item);

        // Every item of a corrected clip plays its drift sidecar, and every
        // item of a precision asset its stems.
        let items = || combined.islands.iter().flat_map(|island| &island.clips);
        let corrected_clips: HashSet<&str> = items()
            .filter(|item| needs_drift(item))
            .map(|item| item.clip.id.0.as_str())
            .collect();
        let precision_assets: HashSet<String> = items()
            .filter(|item| needs_precision(item))
            .map(ExportItem::precision_asset_key)
            .collect();

        // Stamp each source once. Unix inode + ctime detect replacements and
        // same-size rewrites even with a restored mtime, without reading video.
        let mut source_tags = HashMap::new();
        for item in items() {
            let needs_file = corrected_clips.contains(item.clip.id.0.as_str())
                || precision_assets.contains(&item.precision_asset_key());
            if needs_file && !source_tags.contains_key(&item.clip.url) {
                source_tags.insert(
                    item.clip.url.clone(),
                    source_revision_tag(&item.clip.url, cancel)?,
                );
            }
        }

        let audio_dir = directory.join("Corrected Audio");
        let precision_dir = directory.join("AAF Audio");
        let mut jobs = Vec::new();
        let mut drift_files: HashMap<&str, PathBuf> = HashMap::new();
        let mut precision_files: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut islands = Vec::with_capacity(combined.islands.len());
        for island in &combined.islands {
            let mut clips = Vec::with_capacity(island.clips.len());
            for item in &island.clips {
                let media = &item.clip.url;
                let id = item.clip.id.0.as_str();
                let mut prepared = item.clone();

                if corrected_clips.contains(id) {
                    let destination = drift_files.entry(id).or_insert_with(|| {
                        let ppm = ((item.mapping_rate - 1.0) * 1_000_000.0).round() as i64;
                        let correction = if item.mapping_points.len() > 2 {
                            "piecewise warp".to_string()
                        } else {
                            format!("drift {ppm:+}ppm")
                        };
                        let destination = audio_dir.join(sidecar_name(
                            media,
                            &correction,
                            &["drift", id, &item.mapping_digest(), &source_tags[media]],
                        ));
                        jobs.push(AudioJob {
                            media: media.clone(),
                            kind: AudioJobKind::Drift {
                                destination: destination.clone(),
                                points: item
                                    .mapping_points
                                    .iter()
                                    .map(|p| (p.source.as_seconds(), p.island.as_seconds()))
                                    .collect(),
                            },
                        });
                        destination
                    });
                    prepared = prepared.with_corrected_audio(destination.clone());
                }

                let key = item.precision_asset_key();
                if precision_assets.contains(&key) {
                    let outputs = match precision_files.get(&key) {
                        Some(outputs) => outputs.clone(),
                        None => {
                            let corrected = prepared.corrected_audio_url.clone();
                            let audio = item.clip.audio.first();
                            // Drift sidecars are always 32-bit float.
                            let (bit_depth, is_float) = match corrected {
                                Some(_) => (Some(32), true),
                                None => (
                                    audio.and_then(|a| a.bit_depth),
                                    audio.and_then(|a| a.is_float).unwrap_or(false),
                                ),
                            };
                            let origin = if corrected.is_some() {
                                "corrected"
                            } else {
                                "original"
                            };
                            let digest = prepared.precision_digest();
                            let outputs: Vec<_> = (0..audio.map_or(0, |a| a.channels))
                                .map(|channel| {
                                    precision_dir.join(sidecar_name(
                                        media,
                                        &format!("channel {}", channel + 1),
                                        &[
                                            "channel",
                                            &channel.to_string(),
                                            id,
                                            &digest,
                                            &source_tags[media],
                                            origin,
                                        ],
                                    ))
                                })
                                .collect();
                            jobs.push(AudioJob {
                                media: media.clone(),
                                kind: AudioJobKind::Stems {
                                    source: corrected.unwrap_or_else(|| media.clone()),
                                    outputs: outputs.clone(),
                                    bit_depth,
                                    is_float,
                                    source_start: prepared.precision_source_start(),
                                    duration: prepared.precision_source_duration(),
                                },
                            });
                            precision_files.insert(key, outputs.clone());
                            outputs
                        }
                    };
                    prepared = prepared.with_precision_audio(outputs);
                }
                clips.push(prepared);
            }
            islands.push(ExportIsland {
                id: island.id,
                clips,
                duration: island.duration,
            });
        }
        Ok(Self {
            timeline: combined.with_islands(islands),
            jobs,
        })
    }
}

impl AudioJob {
    /// Renders the files this job still lacks; existing files are reused.
    /// Source seconds the job decodes, to start the longest jobs first.
    fn seconds(&self) -> f64 {
        match &self.kind {
            AudioJobKind::Drift { points, .. } => match (points.first(), points.last()) {
                (Some(first), Some(last)) => last.0 - first.0,
                _ => 0.0,
            },
            AudioJobKind::Stems { duration, .. } => *duration,
        }
    }

    fn render(
        &self,
        backend: &dyn MediaBackend,
        cancel: &AtomicBool,
        policy: OutputPolicy,
    ) -> Result<(), ExportError> {
        let create_parent = |path: &Path| match path.parent() {
            Some(parent) => std::fs::create_dir_all(parent).map_err(ExportError::Write),
            None => Ok(()),
        };
        match &self.kind {
            AudioJobKind::Drift {
                destination,
                points,
            } => {
                if complete_sidecar(destination) {
                    return Ok(());
                }
                let repair = incomplete_sidecar(destination);
                if !repair {
                    policy.check(destination)?;
                }
                create_parent(destination)?;
                let sidecar_policy = if repair {
                    OutputPolicy::Replace
                } else {
                    policy
                };
                let commit = |staged| sidecar_policy.commit_sidecar(staged, cancel);
                render_drift_with_commit(backend, &self.media, destination, points, cancel, commit)
                    .map_err(|e| ExportError::audio(&self.media, "drift-corrected", e))
            }
            AudioJobKind::Stems {
                source,
                outputs,
                bit_depth,
                is_float,
                source_start,
                duration,
            } => {
                let missing: Vec<_> = outputs
                    .iter()
                    .enumerate()
                    .filter(|(_, path)| !complete_sidecar(path))
                    .map(|(channel, path)| (channel, path.as_path()))
                    .collect();
                let mut repair_paths: HashSet<&Path> = HashSet::new();
                for &(_, path) in &missing {
                    if incomplete_sidecar(path) {
                        repair_paths.insert(path);
                    } else {
                        policy.check(path)?;
                    }
                }
                if let Some((_, first)) = missing.first() {
                    create_parent(first)?;
                }
                let commit = |staged: StagedFile| {
                    let sidecar_policy = if repair_paths.contains(staged.destination()) {
                        OutputPolicy::Replace
                    } else {
                        policy
                    };
                    sidecar_policy.commit_sidecar(staged, cancel)
                };
                render_channels_with_commit(
                    backend,
                    source,
                    &ChannelStems {
                        outputs: &missing,
                        bit_depth: *bit_depth,
                        is_float: *is_float,
                        source_start: *source_start,
                        duration: *duration,
                    },
                    cancel,
                    commit,
                )
                .map_err(|e| ExportError::audio(&self.media, "channel-stem", e))
            }
        }
    }
}

fn write_aaf_manifest(
    manifest: &serde_json::Value,
    url: &Path,
    cancel: &AtomicBool,
    policy: OutputPolicy,
) -> Result<(), ExportError> {
    let bytes = serde_json::to_vec(manifest).map_err(|e| ExportError::Document(e.to_string()))?;
    // Removed when dropped, after the AAF module has read it.
    let manifest_path = tempfile::Builder::new()
        .prefix(".align-aaf-")
        .suffix(".json")
        .tempfile_in(url.parent().unwrap_or_else(|| Path::new(".")))
        .map_err(ExportError::Write)?
        .into_temp_path();
    std::fs::write(&manifest_path, bytes).map_err(ExportError::Write)?;
    let staged = StagedFile::new(url).map_err(ExportError::Write)?;
    crate::aaf::write_audio(&manifest_path, staged.path(), cancel)?;
    check_cancel(cancel)?;
    policy.commit(staged, cancel)
}

#[derive(Clone, Debug)]
struct MediaFilePlan {
    video_url: PathBuf,
    recorder_url: PathBuf,
    recorder_source_in: f64,
    leading_silence: f64,
    recorder_duration: f64,
    video_duration: f64,
    url: PathBuf,
}

/// Identifies the source revision a prepared file was rendered from.
///
/// Unix hashes the inode and change-time stamp from [`align_core::cache::media_revision`].
/// Windows returns the source's full BLAKE3 content digest (matching v0.3.5
/// sidecar names) and avoids re-reading unchanged local NTFS/ReFS sources by
/// caching the digest against a strong USN close-record checkpoint scoped by
/// volume serial, USN journal id, and 128-bit file id.
fn source_revision_tag(path: &Path, cancel: &AtomicBool) -> Result<String, ExportError> {
    check_cancel(cancel)?;
    #[cfg(unix)]
    {
        let revision = align_core::cache::media_revision(path).map_err(ExportError::read(path))?;
        Ok(blake3::hash(revision.as_bytes()).to_hex()[..32].to_string())
    }
    #[cfg(windows)]
    {
        crate::source_digest::source_revision_tag(path, cancel)
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        crate::source_digest::hash_file_path(path, cancel)
    }
}

/// Keep each complete camera file and replace its scratch audio with the
/// first (uppermost) overlapping recorder clip. Shorter recorder clips are
/// padded with silence instead of shortening the camera file. A clip the
/// camera clock placed gets no file: its offset to the recorder is an
/// estimate, which a new media file would present as a synchronization.
fn media_file_plans(timeline: &ExportTimeline, directory: &Path) -> Vec<MediaFilePlan> {
    let combined = timeline.combined_island(1.0);
    let mut planned_video = HashSet::new();
    let mut plans = Vec::new();
    for video in combined
        .clips
        .iter()
        .filter(|item| item.clip.video.is_some())
    {
        if video.is_retimed(align_core::MediaKind::Video)
            || video.camera_clock.is_some()
            || !planned_video.insert(video.clip.id.0.clone())
        {
            continue;
        }
        let video_duration = video.source_duration();
        let video_start = video.start - video.source_in;
        let video_end = video_start + video_duration;
        let recorder = combined
            .clips
            .iter()
            .filter(|item| item.clip.kind == align_core::MediaKind::Audio)
            .filter(|item| !item.is_retimed(align_core::MediaKind::Audio))
            .find(|recorder| {
                let start = recorder.start - recorder.source_in;
                let end = start + recorder.source_duration();
                video_start < end && start < video_end
            });
        let Some(recorder) = recorder else {
            continue;
        };
        let (recorder_url, recorder_start, recorder_end) =
            match recorder.corrected_audio_url.clone() {
                Some(corrected) => {
                    let start = recorder.start - recorder.corrected_source_in();
                    (corrected, start, start + recorder.mapped_duration())
                }
                None => {
                    let start = recorder.start - recorder.source_in;
                    (
                        recorder.clip.url.clone(),
                        start,
                        start + recorder.source_duration(),
                    )
                }
            };
        let overlap_start = video_start.max(recorder_start);
        let overlap_end = video_end.min(recorder_end);
        if overlap_end <= overlap_start {
            continue;
        }
        let stem = video
            .clip
            .url
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("clip");
        let suffix: String = video.clip.id.0.chars().take(8).collect();
        plans.push(MediaFilePlan {
            video_url: video.clip.url.clone(),
            recorder_url,
            recorder_source_in: overlap_start - recorder_start,
            leading_silence: overlap_start - video_start,
            recorder_duration: overlap_end - overlap_start,
            video_duration,
            url: directory.join(format!("{stem} – clean audio – {suffix}.mov")),
        });
    }
    plans
}

/// Remux one complete camera file without re-encoding its video stream. The
/// external track is trimmed sample-accurately, padded to the camera duration,
/// and encoded as uncompressed 32-bit float at the NLE-native 48 kHz rate.
/// QuickTime/MP4 cameras are copied natively; other containers use FFmpeg.
fn export_media_file(
    backend: &dyn MediaBackend,
    plan: &MediaFilePlan,
    cancel: &AtomicBool,
    policy: OutputPolicy,
) -> Result<PathBuf, ExportError> {
    check_cancel(cancel)?;
    let staged = StagedFile::new(&plan.url).map_err(ExportError::Write)?;
    let audio = crate::remux::ReplacementAudio {
        backend,
        source: &plan.recorder_url,
        source_in: plan.recorder_source_in,
        duration: plan.recorder_duration,
        leading_silence: plan.leading_silence,
        total: plan.video_duration,
    };
    match crate::remux::replace_audio(&plan.video_url, staged.path(), &audio, cancel) {
        Ok(()) => {
            check_cancel(cancel)?;
            policy.commit(staged, cancel)?;
            return Ok(plan.url.clone());
        }
        Err(crate::remux::RemuxError::Unsupported(_)) => {}
        Err(crate::remux::RemuxError::Render(error)) => {
            return Err(ExportError::audio(
                &plan.recorder_url,
                "replacement camera",
                error,
            ));
        }
        Err(other) => return Err(ExportError::media(&plan.video_url, other)),
    }
    let ffmpeg = crate::ff::ffmpeg_bin()
        .ok_or_else(|| ExportError::media(&plan.video_url, "FFmpeg was not found."))?;
    // FFmpeg decodes the recorder here, so trim the decoder delay its output
    // keeps (AC-3 in MPEG-TS), as the backends do.
    let decoder_delay = crate::ff::inspect(&plan.recorder_url)
        .map_err(|error| ExportError::media(&plan.recorder_url, error))?
        .audio_streams
        .first()
        .map_or(0.0, |stream| stream.decoder_delay);
    let delay_samples = (plan.leading_silence.max(0.0) * 48_000.0).round() as u64;
    let filter = format!(
        "[1:a:0]atrim=duration={:.9},asetpts=PTS-STARTPTS,aresample=48000,adelay={delay_samples}S:all=1,apad=whole_dur={:.9},atrim=duration={:.9}[clean]",
        plan.recorder_duration, plan.video_duration, plan.video_duration
    );
    let mut child = crate::process::command(ffmpeg)
        .args(["-y", "-v", "error", "-i"])
        .arg(&plan.video_url)
        .args([
            "-ss",
            &format!("{:.9}", plan.recorder_source_in + decoder_delay),
            "-i",
        ])
        .arg(&plan.recorder_url)
        .args(["-filter_complex", &filter])
        .args(["-map", "0:v:0", "-map", "[clean]"])
        .args(["-map_metadata", "0", "-c:v", "copy", "-c:a", "pcm_f32le"])
        .args(["-t", &format!("{:.9}", plan.video_duration)])
        .arg(staged.path())
        .spawn()
        .map_err(|error| ExportError::media(&plan.video_url, error))?;
    let status = crate::process::wait_cancellable(&mut child, cancel)?;
    if !status.success() {
        return Err(ExportError::media(
            &plan.video_url,
            format!("FFmpeg failed ({status})."),
        ));
    }
    check_cancel(cancel)?;
    policy.commit(staged, cancel)?;
    Ok(plan.url.clone())
}

/// Writes the timeline documents from the prepared timeline, which is
/// already combined into the one sequence every writer exports. AAF is
/// written separately, from the prepared audio manifest.
fn write_artifacts(
    combined: &ExportTimeline,
    directory: &Path,
    options: &ExportOptions,
    policy: OutputPolicy,
    cancel: &AtomicBool,
    mut batch: Option<&mut BatchDocuments>,
) -> Result<Vec<ExportArtifact>, ExportError> {
    let media_bins = options.media_bins;
    let premiere = PremiereOptions {
        replaced_sequence: options.include_replaced_sequence,
        media_bins,
    };
    let fcpxml = FcpxmlOptions {
        media_bins,
        ..options.fcpxml
    };
    let mut artifacts = Vec::with_capacity(options.formats.len());
    for &format in &options.formats {
        let bytes = match format {
            TimelineExportFormat::Aaf => continue,
            TimelineExportFormat::ResolveOTIO => {
                align_core::export::otio::data(combined, media_bins)
                    .map_err(ExportError::Document)?
            }
            TimelineExportFormat::ResolveScript => {
                align_core::export::script::write().as_bytes().to_vec()
            }
            TimelineExportFormat::ResolveXML | TimelineExportFormat::PremiereXML => {
                let xml = align_core::export::premiere::write(combined, format, premiere);
                if format == TimelineExportFormat::PremiereXML
                    && let Some(batch) = batch.as_deref_mut()
                {
                    batch.premiere.push((combined.name.clone(), xml));
                    continue;
                }
                xml.into_bytes()
            }
            TimelineExportFormat::FinalCutProXML => {
                let xml = align_core::export::fcpxml::write(combined, fcpxml);
                if let Some(batch) = batch.as_deref_mut() {
                    batch.final_cut.push(xml);
                    continue;
                }
                xml.into_bytes()
            }
        };
        let artifact = document_artifact(directory, format);
        policy.write(
            &artifact.url,
            bytes,
            format == TimelineExportFormat::ResolveScript,
            cancel,
        )?;
        artifacts.push(artifact);
    }
    Ok(artifacts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use align_core::{
        AudioSummary, Clip, ClipId, MediaKind, MediaTime, VideoFrameRateMode, VideoSummary,
    };

    #[test]
    fn source_revision_invalidates_restored_mtime_and_honors_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.wav");
        std::fs::write(&path, b"original").unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let before = source_revision_tag(&path, &cancel).unwrap();
        assert_eq!(source_revision_tag(&path, &cancel).unwrap(), before);
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, b"replaced").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_ne!(source_revision_tag(&path, &cancel).unwrap(), before);
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            source_revision_tag(&path, &cancel),
            Err(ExportError::Cancelled)
        ));
    }

    fn item(id: &str, kind: MediaKind, start: f64, duration: f64) -> ExportItem {
        let audio = AudioSummary {
            sample_rate: 48_000.0,
            channels: 2,
            bit_depth: Some(24),
            is_float: Some(false),
            source_timecode: None,
        };
        let clip = Clip {
            id: ClipId::new(id),
            url: PathBuf::from(format!(
                "/{id}.{}",
                if kind == MediaKind::Video {
                    "mov"
                } else {
                    "wav"
                }
            )),
            kind,
            duration: MediaTime::seconds(duration),
            audio: vec![audio],
            video: (kind == MediaKind::Video).then_some(VideoSummary {
                width: 1920,
                height: 1080,
                frame_duration: Some(MediaTime::new(1, 25)),
                source_timecode: None,
                frame_rate_mode: Some(VideoFrameRateMode::Constant),
            }),
            recorded_at: None,
            recorded_at_source: None,
            source_identifier: None,
            media_span: None,
        };
        ExportItem::new(
            clip,
            start,
            1.0,
            vec![
                align_core::MappingPoint {
                    source: MediaTime::seconds(0.0),
                    island: MediaTime::seconds(start),
                },
                align_core::MappingPoint {
                    source: MediaTime::seconds(duration),
                    island: MediaTime::seconds(start + duration),
                },
            ],
            1.0,
        )
    }

    #[test]
    fn premiere_export_plays_the_recordings_without_copies() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("take.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&src, spec).unwrap();
        for _ in 0..48_000 * 4 * 2 {
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
        // 2.1 frames past the exact take, at 25 fps.
        let mut frac = item("frac", MediaKind::Audio, 5.084, 4.0);
        frac.clip.url = src.clone();
        frac.clip.duration = MediaTime::seconds(4.0);
        let mut exact = item("exact", MediaKind::Audio, 5.0, 4.0);
        exact.clip.url = src.clone();
        exact.clip.duration = MediaTime::seconds(4.0);
        let timeline = ExportTimeline::new(
            vec![ExportIsland {
                id: 0,
                clips: vec![frac, exact],
                duration: 10.0,
            }],
            MediaTime::new(1, 25),
            "frames",
        );
        let out = dir.path().join("out");
        let artifacts = export_prepared_many(
            ExportBatchRequest {
                backend: &crate::portable::PortableBackend,
                timelines: std::slice::from_ref(&timeline),
                directory: &out,
                options: &ExportOptions {
                    formats: vec![
                        TimelineExportFormat::PremiereXML,
                        TimelineExportFormat::ResolveXML,
                    ],
                    correct_drift: false,
                    ..ExportOptions::default()
                },
                cancel: &std::sync::atomic::AtomicBool::new(false),
            },
            None,
        )
        .expect("export");
        // Sound starts on the nearest frame of the original recording.
        assert!(!out.join("Corrected Audio").exists());
        for artifact in &artifacts {
            let xml = std::fs::read_to_string(&artifact.url).unwrap();
            assert!(xml.contains("take.wav") && !xml.contains("pad "), "{xml}");
            assert!(xml.contains("<start>2</start>"), "{xml}");
        }
    }

    #[test]
    fn batch_export_combines_premiere_and_keeps_other_files_per_sequence() {
        let dir = std::env::temp_dir().join(format!("align-multi-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let timeline = |name: &str, id: &str| {
            ExportTimeline::new(
                vec![ExportIsland {
                    id: 0,
                    clips: vec![item(id, MediaKind::Video, 0.0, 1.0)],
                    duration: 1.0,
                }],
                MediaTime::new(1, 25),
                name,
            )
        };
        let timelines = [
            timeline("First/cut", "first"),
            timeline("Second cut", "second"),
        ];
        let artifacts = export_prepared_many(
            ExportBatchRequest {
                backend: &crate::portable::PortableBackend,
                timelines: &timelines,
                directory: &dir,
                options: &ExportOptions {
                    formats: vec![
                        TimelineExportFormat::PremiereXML,
                        TimelineExportFormat::FinalCutProXML,
                        TimelineExportFormat::ResolveOTIO,
                    ],
                    correct_drift: false,
                    ..ExportOptions::default()
                },
                cancel: &std::sync::atomic::AtomicBool::new(false),
            },
            None,
        )
        .expect("batch export");

        let premiere = artifacts
            .iter()
            .find(|artifact| artifact.format == ExportArtifactFormat::PremiereXML)
            .expect("combined Premiere project");
        let xml = std::fs::read_to_string(&premiere.url).unwrap();
        assert_eq!(xml.matches("<sequence id=").count(), 2);
        assert!(xml.contains("<name>First/cut</name>"));
        assert!(xml.contains("<name>Second cut</name>"));
        let fcpxml = artifacts
            .iter()
            .find(|artifact| artifact.format == ExportArtifactFormat::FinalCutProXML)
            .expect("combined Final Cut project");
        let summaries = align_core::timeline_sequence_summaries(&fcpxml.url).unwrap();
        assert_eq!(summaries.len(), 4, "synced + multicam per source sequence");
        assert_eq!(
            artifacts
                .iter()
                .filter(|artifact| artifact.format == ExportArtifactFormat::ResolveOTIO)
                .count(),
            2
        );
        assert!(dir.join("Sequence 01 – First_cut").is_dir());
        assert!(dir.join("Sequence 02 – Second cut").is_dir());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn protected_export_reuses_complete_drift_audio_repairs_truncated_and_preserves_unrelated() {
        use TimelineExportFormat::{PremiereXML, ResolveOTIO};

        let dir = tempfile::tempdir().unwrap();
        let mut clip = item("recording", MediaKind::Audio, 0.0, 3.0);
        clip.clip.url = dir.path().join("recording.wav");
        clip.mapping_points[1].island = MediaTime::seconds(3.03);
        clip.mapping_rate = 1.01;
        let mut writer = hound::WavWriter::create(
            &clip.clip.url,
            hound::WavSpec {
                channels: 2,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for i in 0..3 * 48_000 * 2 {
            writer.write_sample(i as i16).unwrap();
        }
        writer.finalize().unwrap();
        let timelines = [ExportTimeline::new(
            vec![ExportIsland {
                id: 0,
                clips: vec![clip],
                duration: 3.03,
            }],
            MediaTime::new(1, 25),
            "drift",
        )];
        let export = |format, replace| {
            let request = ExportBatchRequest {
                backend: &crate::portable::PortableBackend,
                timelines: &timelines,
                directory: dir.path(),
                options: &ExportOptions {
                    formats: vec![format],
                    ..ExportOptions::default()
                },
                cancel: &AtomicBool::new(false),
            };
            if replace {
                export_prepared_many_replacing(request, None)
            } else {
                export_prepared_many_new(request, None)
            }
        };
        let xml = export(PremiereXML, false).unwrap().remove(0).url;
        assert_eq!(xml, document_path(dir.path(), PremiereXML));
        let audio = std::fs::read_dir(dir.path().join("Corrected Audio"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("recording")
            })
            .unwrap();
        assert_eq!(hound::WavReader::open(&audio).unwrap().duration(), 145_440);
        let file = std::fs::File::options().write(true).open(&audio).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(946684800))
            .unwrap();
        let stamp = file.metadata().unwrap().modified().unwrap();

        // Exporting another format reuses the complete sidecar without rewriting it.
        let otio = export(ResolveOTIO, false).unwrap().remove(0).url;
        assert_eq!(otio, document_path(dir.path(), ResolveOTIO));
        let doc = std::fs::read_to_string(&otio).unwrap();
        assert!(doc.contains(audio.file_name().unwrap().to_str().unwrap()));
        assert_eq!(audio.metadata().unwrap().modified().unwrap(), stamp);

        // Replacing an existing deliverable reports the conflict first, then
        // overwrites the timeline while still reusing the complete sidecar.
        let options = ExportOptions {
            formats: vec![PremiereXML, ResolveOTIO],
            ..ExportOptions::default()
        };
        let conflicts = export_conflicts(&timelines, dir.path(), &options).unwrap();
        assert_eq!(conflicts, vec![xml.clone(), otio.clone()]);
        assert!(matches!(export(ResolveOTIO, false), Err(ExportError::Conflict(p)) if p == otio));
        export(ResolveOTIO, true).unwrap();
        assert_eq!(audio.metadata().unwrap().modified().unwrap(), stamp);

        // A truncated WAV sidecar is repaired automatically on re-export.
        std::fs::remove_file(&otio).unwrap();
        file.set_len(1024).unwrap();
        drop(file);
        assert!(!complete_sidecar(&audio));
        assert!(incomplete_sidecar(&audio));
        export(ResolveOTIO, false).unwrap();
        assert_eq!(hound::WavReader::open(&audio).unwrap().duration(), 145_440);

        // An unfinalized header-only WAV (riff_size = 0, data_size = 0) is also
        // treated as incomplete and repaired.
        std::fs::remove_file(&otio).unwrap();
        let mut header_only = std::fs::read(&audio).unwrap();
        header_only.truncate(80);
        header_only[4..8].copy_from_slice(&0u32.to_le_bytes());
        header_only[76..80].copy_from_slice(&0u32.to_le_bytes());
        std::fs::write(&audio, &header_only).unwrap();
        assert!(!complete_sidecar(&audio));
        assert!(incomplete_sidecar(&audio));
        export(ResolveOTIO, false).unwrap();
        assert_eq!(hound::WavReader::open(&audio).unwrap().duration(), 145_440);

        // An unrelated non-WAV file at the sidecar path is never overwritten.
        std::fs::remove_file(&otio).unwrap();
        std::fs::write(&audio, b"user notes").unwrap();
        assert!(!complete_sidecar(&audio));
        assert!(!incomplete_sidecar(&audio));
        assert!(matches!(export(ResolveOTIO, false), Err(ExportError::Conflict(p)) if p == audio));
        assert!(!otio.exists());
        assert_eq!(std::fs::read(&audio).unwrap(), b"user notes");

        // Replacing still fails cleanly if the folder disappeared.
        let missing = dir.path().join("disconnected");
        let missing_err = export_prepared_many_replacing(
            ExportBatchRequest {
                backend: &crate::portable::PortableBackend,
                timelines: &timelines,
                directory: &missing,
                options: &options,
                cancel: &AtomicBool::new(false),
            },
            None,
        )
        .unwrap_err();
        assert!(matches!(
            missing_err,
            ExportError::DestinationUnavailable { path, .. } if path == missing
        ));
    }

    #[test]
    fn protected_batch_preserves_existing_deliverables_before_writing_new_ones() {
        use TimelineExportFormat::{PremiereXML, ResolveOTIO, ResolveScript};

        let dir = tempfile::tempdir().unwrap();
        let mut camera = item("camera", MediaKind::Video, 0.0, 1.0);
        camera.clip.url = dir.path().join("camera.mov");
        let timelines = [
            ExportTimeline::new(
                vec![ExportIsland {
                    id: 0,
                    clips: vec![item("first", MediaKind::Video, 0.0, 1.0)],
                    duration: 1.0,
                }],
                MediaTime::new(1, 25),
                "First cut",
            ),
            ExportTimeline::new(
                vec![ExportIsland {
                    id: 0,
                    clips: vec![camera, item("recorder", MediaKind::Audio, 0.0, 1.0)],
                    duration: 1.0,
                }],
                MediaTime::new(1, 25),
                "Second cut",
            ),
        ];
        let options = ExportOptions {
            formats: vec![PremiereXML, ResolveOTIO, ResolveScript],
            correct_drift: false,
            include_media_files: true,
            ..ExportOptions::default()
        };
        let cancel = AtomicBool::new(false);
        let request = || ExportBatchRequest {
            backend: &crate::portable::PortableBackend,
            timelines: &timelines,
            directory: dir.path(),
            options: &options,
            cancel: &cancel,
        };
        let first = dir
            .path()
            .join("Sequence 01 – First cut/Align – DaVinci Resolve.otio");
        let second = dir.path().join("Sequence 02 – Second cut");
        let combined = dir.path().join("Align – Adobe Premiere Pro.xml");
        for previous in [
            combined.clone(),
            second.join("Align – DaVinci Resolve.py"),
            second.join("Media Files/camera – clean audio – camera.mov"),
        ] {
            std::fs::create_dir_all(previous.parent().unwrap()).unwrap();
            std::fs::write(&previous, b"previous export").unwrap();
            assert!(matches!(
                export_prepared_many_new(request(), None),
                Err(ExportError::Conflict(path)) if path == previous
            ));
            assert_eq!(std::fs::read(&previous).unwrap(), b"previous export");
            // A conflict anywhere is found before any sequence is set up.
            assert!(!first.parent().unwrap().exists());
            std::fs::remove_file(previous).unwrap();
        }

        // Without an existing collision the job starts, writes XML, and then
        // fails trying to read the absent camera. A retry protects those files.
        assert!(matches!(
            export_prepared_many_new(request(), None),
            Err(ExportError::Media { .. })
        ));
        let previous = std::fs::read(&first).unwrap();
        assert!(matches!(
            export_prepared_many_new(request(), None),
            Err(ExportError::Conflict(path)) if path == first
        ));
        assert_eq!(std::fs::read(first).unwrap(), previous);
        assert!(!combined.exists());
    }

    #[test]
    /// The Resolve script and OTIO play the original stereo file, trimmed,
    /// without copies; AAF links mono stems of its selection, and a second
    /// export renders only the stems it lacks.
    fn resolve_plays_the_original_file_and_aaf_stems_are_reused() {
        let dir = std::env::temp_dir().join(format!("align-resolve-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("source.wav");
        let mut w = hound::WavWriter::create(
            &src,
            hound::WavSpec {
                channels: 2,
                sample_rate: 48000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for i in 0..4800 {
            let value = if i == 3479 || i == 3500 { 16000i16 } else { 0 };
            w.write_sample(value).unwrap();
            w.write_sample(-value).unwrap();
        }
        w.finalize().unwrap();
        let original = std::fs::read(&src).unwrap();
        let mut clip = item("tail", MediaKind::Audio, 0.0, 0.1);
        clip.clip.url = src.clone();
        clip.clip.audio[0].channels = 2;
        clip.clip.audio[0].bit_depth = Some(16);
        clip.source_in = 0.01;
        clip.source_out = 0.0725;
        clip.timeline_duration = 0.0625;
        let timeline = ExportTimeline::new(
            vec![ExportIsland {
                id: 0,
                clips: vec![clip],
                duration: 0.0625,
            }],
            MediaTime::new(1, 25),
            "tail",
        );
        let out = dir.join("out");
        let options = |formats| ExportOptions {
            formats,
            correct_drift: false,
            ..ExportOptions::default()
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        export_prepared_many(
            ExportBatchRequest {
                backend: &crate::portable::PortableBackend,
                timelines: std::slice::from_ref(&timeline),
                directory: &out,
                options: &options(vec![
                    TimelineExportFormat::ResolveScript,
                    TimelineExportFormat::ResolveOTIO,
                ]),
                cancel: &cancel,
            },
            None,
        )
        .unwrap();
        let doc: serde_json::Value = serde_json::from_slice(
            &std::fs::read(out.join("Align – DaVinci Resolve.otio")).unwrap(),
        )
        .unwrap();
        let clips: Vec<&serde_json::Value> = doc["tracks"]["children"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["kind"] == "Audio")
            .flat_map(|t| t["children"].as_array().unwrap())
            .collect();
        assert_eq!(clips.len(), 2);
        for (channel, clip) in clips.iter().enumerate() {
            let reference = &clip["media_references"]["DEFAULT_MEDIA"];
            assert_eq!(reference["target_url"], src.to_string_lossy().as_ref());
            assert_eq!(
                clip["source_range"]["start_time"]["value"].as_f64(),
                Some(0.25)
            );
            assert_eq!(clip["metadata"]["Align"]["Channel"], channel + 1);
            assert_eq!(clip["metadata"]["Align"]["Channels"], 2);
        }
        assert!(!out.join("AAF Audio").exists());
        assert!(!out.join("Corrected Audio").exists());

        let combined = timeline.combined();
        let render = || {
            let plan = AudioPlan::new(
                &combined,
                &options(vec![TimelineExportFormat::Aaf]),
                &out,
                &cancel,
            )
            .unwrap();
            for job in &plan.jobs {
                job.render(
                    &crate::portable::PortableBackend,
                    &cancel,
                    OutputPolicy::Protect,
                )
                .unwrap();
            }
            plan.timeline.islands[0].clips[0]
                .precision_audio_urls
                .clone()
        };
        let stems = render();
        assert_eq!(stems.len(), 2);
        for (channel, path) in stems.iter().enumerate() {
            let reader = hound::WavReader::open(path).unwrap();
            assert_eq!(reader.duration(), 3000);
            let samples: Vec<f32> = reader.into_samples::<f32>().map(Result::unwrap).collect();
            let sign = if channel == 0 { 1.0 } else { -1.0 };
            assert!(samples[2999] * sign > 0.4, "{channel}");
            assert_eq!(samples.iter().filter(|v| **v != 0.0).count(), 1);
        }
        let expected: Vec<_> = stems
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stems[0])
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(946684800))
            .unwrap();
        let modified = std::fs::metadata(&stems[0]).unwrap().modified().unwrap();
        std::fs::remove_file(&stems[1]).unwrap();
        assert_eq!(render(), stems);
        assert_eq!(
            std::fs::metadata(&stems[0]).unwrap().modified().unwrap(),
            modified
        );
        for (path, bytes) in stems.iter().zip(&expected) {
            assert_eq!(&std::fs::read(path).unwrap(), bytes);
        }
        assert_eq!(std::fs::read(src).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn media_plan_keeps_full_video_and_uses_uppermost_audio() {
        let clips = vec![
            item("camera", MediaKind::Video, 10.0, 10.0),
            item("upper", MediaKind::Audio, 12.0, 6.0),
            item("lower", MediaKind::Audio, 10.0, 10.0),
        ];
        let timeline = ExportTimeline::new(
            vec![ExportIsland {
                id: 0,
                clips,
                duration: 20.0,
            }],
            MediaTime::new(1, 25),
            "test",
        );

        let plans = media_file_plans(&timeline, Path::new("/out"));

        assert_eq!(plans.len(), 1);
        let plan = &plans[0];
        assert_eq!(plan.video_url, PathBuf::from("/camera.mov"));
        assert_eq!(plan.recorder_url, PathBuf::from("/upper.wav"));
        assert!((plan.video_duration - 10.0).abs() < 1e-9);
        assert!((plan.leading_silence - 2.0).abs() < 1e-9);
        assert!((plan.recorder_duration - 6.0).abs() < 1e-9);
    }

    #[test]
    fn media_plan_skips_clips_placed_by_the_camera_clock() {
        let mut estimated = item("estimated", MediaKind::Video, 30.0, 10.0);
        estimated.camera_clock = Some(align_core::camera_clock::CameraClockMark {
            before: ClipId::new("camera"),
            after: ClipId::new("camera"),
            tolerance: 1.0,
            assembled_start: None,
        });
        let clips = vec![
            item("camera", MediaKind::Video, 0.0, 10.0),
            estimated,
            item("audio", MediaKind::Audio, 0.0, 60.0),
        ];
        let timeline = ExportTimeline::new(
            vec![ExportIsland {
                id: 0,
                clips,
                duration: 60.0,
            }],
            MediaTime::new(1, 25),
            "test",
        );
        let plans = media_file_plans(&timeline, Path::new("/out"));
        let videos: Vec<_> = plans.iter().map(|plan| plan.video_url.clone()).collect();
        assert_eq!(videos, [PathBuf::from("/camera.mov")]);
    }

    #[test]
    fn media_plan_emits_one_file_per_camera_source() {
        let mut second_edit = item("camera", MediaKind::Video, 20.0, 10.0);
        second_edit.instance_id = "camera-second-edit".into();
        let clips = vec![
            item("camera", MediaKind::Video, 0.0, 10.0),
            item("audio", MediaKind::Audio, 0.0, 30.0),
            second_edit,
        ];
        let timeline = ExportTimeline::new(
            vec![ExportIsland {
                id: 0,
                clips,
                duration: 30.0,
            }],
            MediaTime::new(1, 25),
            "test",
        );

        assert_eq!(media_file_plans(&timeline, Path::new("/out")).len(), 1);
    }

    #[test]
    fn media_export_remuxes_video_and_writes_float_audio() {
        let Some(ffmpeg) = crate::ff::test_ffmpeg() else {
            eprintln!("SKIP: ffmpeg is unavailable");
            return;
        };
        let dir = std::env::temp_dir().join(format!("align-media-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("camera.mov");
        let recorder = dir.join("recorder.wav");
        let video_status = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x90:r=25:d=2",
                "-c:v",
                "mpeg4",
            ])
            .arg(&video)
            .status();
        let audio_status = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:duration=1:sample_rate=48000",
                "-c:a",
                "pcm_s24le",
            ])
            .arg(&recorder)
            .status();
        if !video_status.is_ok_and(|status| status.success())
            || !audio_status.is_ok_and(|status| status.success())
        {
            eprintln!("SKIP: fixture generation is unsupported by this ffmpeg");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let output = dir.join("out.mov");
        std::fs::write(&output, b"stale output").unwrap();
        let plan = MediaFilePlan {
            video_url: video,
            recorder_url: recorder,
            recorder_source_in: 0.0,
            leading_silence: 0.5,
            recorder_duration: 1.0,
            video_duration: 2.0,
            url: output.clone(),
        };

        export_media_file(
            &crate::portable::PortableBackend,
            &plan,
            &std::sync::atomic::AtomicBool::new(false),
            OutputPolicy::Replace,
        )
        .unwrap();
        let report = crate::ff::inspect(&output).unwrap();

        assert!(report.has_video);
        assert_eq!(report.audio_streams.len(), 1);
        assert_eq!(report.audio_streams[0].bit_depth, Some(32));
        assert_eq!(report.audio_streams[0].is_float, Some(true));
        assert!((report.duration_seconds - 2.0).abs() < 0.05);

        let video_digest = |path: &Path| {
            std::process::Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(path)
                .args(["-map", "0:v:0", "-c", "copy", "-f", "md5", "-"])
                .output()
                .unwrap()
                .stdout
        };
        assert_eq!(video_digest(&plan.video_url), video_digest(&output));

        let decoded = std::process::Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&output)
            .args(["-map", "0:a:0", "-f", "f32le", "-c:a", "pcm_f32le", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        let first_signal = decoded
            .stdout
            .as_chunks::<4>()
            .0
            .iter()
            .position(|bytes| f32::from_le_bytes(*bytes).abs() > 0.05)
            .unwrap();
        assert!((24_000..24_100).contains(&first_signal));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FFmpeg remuxes cameras outside QuickTime and MP4 and then decodes the
    /// recorder itself. It must trim the recorder's AC-3 decoder delay as the
    /// backends do, or the clean audio lands 256 samples late.
    #[test]
    fn ffmpeg_remux_trims_the_recorder_decoder_delay() {
        let Some(ffmpeg) = crate::ff::test_ffmpeg() else {
            eprintln!("SKIP: ffmpeg is unavailable");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("camera.mts");
        let recorder = dir.path().join("recorder.mts");
        let video_ok = crate::process::command(&ffmpeg)
            .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
            .arg("color=c=black:s=160x90:r=25:d=2")
            .args(["-c:v", "mpeg2video", "-f", "mpegts"])
            .arg(&video)
            .status()
            .is_ok_and(|status| status.success());
        if !video_ok || !crate::ff::write_ac3_transport_stream(&recorder, 0.25, 1.0) {
            eprintln!("SKIP: fixture generation is unsupported by this ffmpeg");
            return;
        }
        let plan = MediaFilePlan {
            video_url: video,
            recorder_url: recorder,
            recorder_source_in: 0.1,
            leading_silence: 0.5,
            recorder_duration: 0.9,
            video_duration: 2.0,
            url: dir.path().join("out.mov"),
        };

        export_media_file(
            &crate::portable::PortableBackend,
            &plan,
            &std::sync::atomic::AtomicBool::new(false),
            OutputPolicy::Replace,
        )
        .unwrap();

        let mut left = Vec::new();
        crate::portable::PortableBackend
            .decode_native(&plan.url, 0, None, &mut |block| {
                left.extend_from_slice(&block.frames[0]);
                Ok(())
            })
            .unwrap();
        // 0.5 s of leading silence, then the click 0.15 s into the recorder.
        let at = crate::ff::click_at(&left);
        assert!(at.abs_diff(31_200) <= 2, "click at {at}");
    }
}
