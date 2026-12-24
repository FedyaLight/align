//! AVFoundation media inspection and audio decoding through `objc2`.
//!
//! Outputs attach to audio tracks. Video tracks provide presence, timecode,
//! and sample timing without decoding picture frames. Audio passes through
//! the shared channel selection and delay-compensated resampling chain.
//!
//! Track loading uses completion handlers across a raw-pointer channel;
//! returned Objective-C objects are retained before crossing the boundary.
//! Decoder concurrency is bounded by the pipeline.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use align_core::AudioAnalysisSource;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAssetReader, AVAssetReaderTrackOutput, AVAssetTrack, AVMediaTypeAudio, AVMediaTypeVideo,
    AVURLAsset,
};
use objc2_core_audio_types::{
    AudioStreamBasicDescription, kAudioFormatFlagIsFloat, kAudioFormatLinearPCM,
};
use objc2_core_foundation::CGSize;
use objc2_core_media::{
    CMAudioFormatDescription, CMAudioFormatDescriptionGetStreamBasicDescription, CMTime,
    CMTimeCodeFormatDescription, CMTimeCodeFormatDescriptionGetTimeCodeFlags, CMTimeFlags,
    CMTimeRange, kCMTimeCodeFlag_DropFrame,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL};

use crate::DecodeError;
use crate::backend::{AudioStreamProbe, BackendKind, MediaBackend, ProbeReport, VideoProbe};

// ------------------------------------------------------------ asset plumbing

/// Construct a Foundation file URL from a filesystem path.
pub fn file_url(path: &Path) -> Option<Retained<NSURL>> {
    NSURL::from_file_path(path)
}

fn apple_error(context: &str, err: Option<Retained<objc2_foundation::NSError>>) -> DecodeError {
    DecodeError::Apple(match err {
        Some(e) => format!("{context}: {}", e.localizedDescription()),
        None => context.to_string(),
    })
}

fn open_asset(path: &Path) -> Result<Retained<AVURLAsset>, DecodeError> {
    if !path.is_file() {
        return Err(DecodeError::NoAudio(path.display().to_string()));
    }
    let url = file_url(path).ok_or_else(|| DecodeError::NoAudio(path.display().to_string()))?;
    // SAFETY: url is a valid file URL; nil options = defaults.
    Ok(unsafe { AVURLAsset::URLAssetWithURL_options(&url, None) })
}

/// Track loading crosses threads (completion handler fires on an internal
/// queue) but `NSArray<AVAssetTrack>` is not `Send`, so ownership hops as a
/// raw pointer: retained in the callback, `from_raw` on receipt. Balanced
/// by construction; a 60 s timeout turns a lost callback into an error.
fn load_tracks(
    asset: &AVURLAsset,
    media_type: &objc2_av_foundation::AVMediaType,
) -> Result<Vec<Retained<AVAssetTrack>>, DecodeError> {
    let (tx, rx) = mpsc::channel::<*mut NSArray<AVAssetTrack>>();
    let block: RcBlock<dyn Fn(*mut NSArray<AVAssetTrack>, *mut objc2_foundation::NSError)> =
        RcBlock::new(move |tracks, _error| {
            let ptr = unsafe { Retained::retain(tracks) }
                .map(Retained::into_raw)
                .unwrap_or_else(std::ptr::null_mut);
            let _ = tx.send(ptr);
        });
    // SAFETY: block outlives the call (held below until received); the
    // callback retains before sending, so the pointer stays valid.
    unsafe { asset.loadTracksWithMediaType_completionHandler(media_type, &block) };
    let ptr = rx
        .recv_timeout(Duration::from_secs(60))
        .map_err(|_| DecodeError::Apple("track load timed out".into()))?;
    drop(block);
    if ptr.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: non-null pointer retained in the callback; single ownership
    // transfer to this `Retained`.
    let retained: Retained<NSArray<AVAssetTrack>> =
        unsafe { Retained::from_raw(ptr) }.ok_or(DecodeError::InvalidPcm)?;
    Ok((0..retained.count())
        .map(|i| retained.objectAtIndex(i))
        .collect())
}

/// The number of audio streams `inspect` reports for a file other than MXF,
/// without its video and timecode probes: an All Mix decode asks for it on
/// every window.
fn audio_stream_count(path: &Path) -> Result<usize, DecodeError> {
    if let Some(wave) = crate::pcm::PcmTrack::inspection_wave(path) {
        return Ok(wave.probe().audio_streams.len());
    }
    let asset = open_asset(path)?;
    Ok(audio_tracks(&asset)?.len())
}

fn audio_tracks(asset: &AVURLAsset) -> Result<Vec<Retained<AVAssetTrack>>, DecodeError> {
    // SAFETY: framework-provided media-type constant (copied pointer).
    let mt_opt = unsafe { AVMediaTypeAudio };
    let mt = mt_opt
        .as_ref()
        .ok_or_else(|| DecodeError::Apple("AVMediaTypeAudio unavailable".into()))?;
    load_tracks(asset, mt)
}

/// Video timing without decoding frames: nominal rate + full
/// `AVSampleCursor` duration/PTS walk feeding the shared classifier.
/// Mirrors `VideoTimingInspector.inspect` (same thresholds, same early
/// evidence rules). Returns `None` when the asset has no video track.
fn video_probe(
    asset: &AVURLAsset,
    path: &Path,
    cache: Option<&align_core::FingerprintCache>,
) -> Result<Option<VideoProbe>, DecodeError> {
    use align_core::{VideoFrameRateMode, canonical_frame_duration};

    let revision = align_core::cache::media_revision(path).ok();
    let mt_opt = unsafe { AVMediaTypeVideo };
    let Some(mt) = mt_opt.as_ref() else {
        return Ok(None);
    };
    let tracks = load_tracks(asset, mt)?;
    let Some(track) = tracks.first() else {
        return Ok(None);
    };
    // SAFETY: plain-data property getters (may block on slow assets).
    let size: CGSize = unsafe { track.naturalSize() };
    let nominal = unsafe { track.nominalFrameRate() } as f64;
    let minimum = unsafe { track.minFrameDuration() };
    let fallback = (minimum.timescale > 0 && minimum.value > 0)
        .then(|| align_core::MediaTime::new(minimum.value, minimum.timescale));
    let frame_duration = canonical_frame_duration(nominal, fallback);

    let mode = if unsafe { track.canProvideSampleCursors() } {
        // SAFETY: cursor walk over plain-data CMTime getters.
        let range = unsafe { track.timeRange() };
        match table_frame_rate_mode(path, track, range) {
            Some(mode) if cursor_frame_rate_mode_available(track, range) => mode,
            _ => {
                let entry = cache.and_then(|c| {
                    c.for_backend("apple-timing1")
                        .video_timing_entry(path, "avsamplecursor-v1")
                });
                if let Some(timing) = entry.as_ref().and_then(|e| e.load()) {
                    timing.mode
                } else {
                    let mode = cursor_frame_rate_mode(track, range);
                    if revision.is_some()
                        && revision == align_core::cache::media_revision(path).ok()
                        && let Some(entry) = entry
                    {
                        entry.save(align_core::VideoTimingInspection {
                            frame_duration,
                            mode,
                        });
                    }
                    mode
                }
            }
        }
    } else {
        VideoFrameRateMode::Unknown
    };
    Ok(Some(VideoProbe {
        width: size.width.abs().round() as u32,
        height: size.height.abs().round() as u32,
        frame_duration,
        mode,
        // Standard timecode track first (Sony tail enriches in pipeline).
        source_timecode: standard_timecode(asset),
    }))
}

fn cursor_frame_rate_mode_available(track: &AVAssetTrack, range: CMTimeRange) -> bool {
    // SAFETY: creates a cursor over the loaded track; no frames are decoded.
    unsafe { track.makeSampleCursorWithPresentationTimeStamp(range.start) }.is_some()
}

/// Frame timing from AVFoundation's sample cursor: every sample's duration
/// and presentation spacing, in presentation order.
fn cursor_frame_rate_mode(
    track: &AVAssetTrack,
    range: CMTimeRange,
) -> align_core::VideoFrameRateMode {
    use align_core::{RangeAccumulator, VideoFrameRateMode};
    // SAFETY: cursor walk over plain-data CMTime getters.
    let Some(cursor) = (unsafe { track.makeSampleCursorWithPresentationTimeStamp(range.start) })
    else {
        return VideoFrameRateMode::Unknown;
    };
    unsafe {
        let mut durations = RangeAccumulator::new();
        let mut deltas = RangeAccumulator::new();
        let mut previous: Option<CMTime> = None;
        loop {
            let duration = cursor.currentSampleDuration();
            if is_numeric(duration) && duration.value > 0 {
                durations.observe(duration.value as f64 / duration.timescale as f64);
            }
            let pts = cursor.presentationTimeStamp();
            if let Some(prev) = previous
                && is_numeric(pts)
                && is_numeric(prev)
            {
                // Plain-data arithmetic (outer block is unsafe).
                let delta = pts.subtract(prev);
                if is_numeric(delta) && delta.value > 0 {
                    deltas.observe(delta.value as f64 / delta.timescale as f64);
                }
            }
            previous = Some(pts);
            if cursor.stepInPresentationOrderByCount(1) != 1 {
                break;
            }
        }
        let enough = durations.count().max(deltas.count()) >= 2;
        if !enough {
            VideoFrameRateMode::Unknown
        } else if durations.is_variable() || deltas.is_variable() {
            VideoFrameRateMode::Variable
        } else {
            VideoFrameRateMode::Constant
        }
    }
}

// With no reordering or edits, every positive PTS spacing is also an stts
// duration. Use the native classifier on its extrema, after checking that
// the table covers exactly the selected track on AVFoundation's timeline.
fn table_frame_rate_mode(
    path: &Path,
    track: &AVAssetTrack,
    range: CMTimeRange,
) -> Option<align_core::VideoFrameRateMode> {
    use align_core::{RangeAccumulator, VideoFrameRateMode};
    if !crate::isobmff::is_candidate(path)
        || !is_numeric(range.start)
        || range.start.value != 0
        || !is_numeric(range.duration)
        || range.duration.value <= 0
    {
        return None;
    }
    let movie = crate::isobmff::shared_movie(path)?;
    let id = u32::try_from(unsafe { track.trackID() }).ok()?;
    let mut tracks = movie.tracks.iter().filter(|t| t.id == id);
    let t = tracks.next()?;
    if tracks.next().is_some()
        || t.kind != crate::isobmff::TrackKind::Video
        || !t.linear_pcm_layout
        || !t.composition_offsets.is_empty()
        || t.timescale == 0
        || !(2..=4_000_000).contains(&t.sample_sizes.count())
        || t.sample_count() != t.sample_sizes.count() as u64
        || i128::from(range.duration.value) * i128::from(t.timescale)
            != i128::from(range.duration.timescale) * i128::from(t.media_duration)
    {
        return None;
    }
    let mut durations = RangeAccumulator::new();
    let mut duration = 0_u64;
    for &(count, delta) in &t.time_to_sample {
        if count == 0 || delta == 0 {
            return None;
        }
        duration = duration.checked_add(u64::from(count) * u64::from(delta))?;
        durations.observe(f64::from(delta) / f64::from(t.timescale));
    }
    if duration != t.media_duration
        || !t.chunks()?.into_iter().all(|(offset, size, _)| {
            let i = movie.media_ranges.partition_point(|r| r.end <= offset);
            size > 0
                && movie.media_ranges.get(i).is_some_and(|r| {
                    r.contains(&offset) && offset.checked_add(size).is_some_and(|end| end <= r.end)
                })
        })
    {
        return None;
    }
    Some(if durations.is_variable() {
        VideoFrameRateMode::Variable
    } else {
        VideoFrameRateMode::Constant
    })
}

/// Standard timecode track read: each tmcd sample is a big-endian frame
/// number (QuickTime File Format, Timecode media), interpreted as the
/// elapsed count at the description's true rate through the shared
/// `SourceTimecode` constructors — the same math and validation as the
/// ffprobe path. Returns None for files without a timecode track.
fn standard_timecode(asset: &AVURLAsset) -> Option<align_core::SourceTimecode> {
    // SAFETY: framework constant (copied pointer, bound locally).
    let mt_opt = unsafe { objc2_av_foundation::AVMediaTypeTimecode };
    let mt = mt_opt.as_ref()?;
    let tracks = load_tracks(asset, mt).ok()?;
    let track = tracks.first()?;
    // SAFETY: reader lifecycle mirrors open_reader (no gate needed: one
    // buffer, bounded work).
    let reader = unsafe { AVAssetReader::assetReaderWithAsset_error(asset) }.ok()?;
    let output = unsafe {
        AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(track, None)
    };
    if unsafe { !reader.canAddOutput(&output) } {
        return None;
    }
    unsafe { reader.addOutput(&output) };
    if unsafe { !reader.startReading() } {
        return None;
    }
    // Take the first buffer carrying data (skip marker-only buffers).
    let sbuf = loop {
        let sbuf = (unsafe { output.copyNextSampleBuffer() })?;
        // SAFETY: plain-data getter on a live buffer.
        if unsafe { sbuf.data_buffer() }.is_some() {
            break sbuf;
        }
        unsafe { sbuf.invalidate() };
    };
    let result = (|| {
        // Track-level description (samples don't always carry one).
        let track_descs = unsafe { track.formatDescriptions() };
        if track_descs.count() == 0 {
            return None;
        }
        let first: Retained<AnyObject> = track_descs.objectAtIndex(0);
        // SAFETY: a timecode track's description is a
        // CMTimeCodeFormatDescription (same CF-pointer cast pattern as
        // the audio path); fields copied out immediately.
        let tc_desc: &CMTimeCodeFormatDescription =
            unsafe { &*(&*first as *const AnyObject as *const CMTimeCodeFormatDescription) };
        let block = unsafe { sbuf.data_buffer() }?;
        let total = unsafe { block.data_length() };
        if total < 4 {
            return None;
        }
        let mut word = [0u8; 4];
        let dest =
            unsafe { std::ptr::NonNull::new_unchecked(word.as_mut_ptr() as *mut std::ffi::c_void) };
        if unsafe { block.copy_data_bytes(0, 4, dest) } != 0 {
            return None;
        }
        let sample = u32::from_be_bytes(word);
        // SAFETY: plain-data getters.
        let duration = unsafe { CMTime::code_format_description_get_frame_duration(tc_desc) };
        if duration.timescale <= 0 {
            return None;
        }
        // A DF flag at a non-DF rate sanitizes to NDF inside the shared
        // constructor (the count stays authoritative).
        let duration = align_core::MediaTime::new(duration.value, duration.timescale);
        let flags = unsafe { CMTimeCodeFormatDescriptionGetTimeCodeFlags(tc_desc) };
        let drop_frame = flags & kCMTimeCodeFlag_DropFrame != 0;
        align_core::SourceTimecode::from_frame_number(sample as i64, duration, drop_frame)
    })();
    unsafe { sbuf.invalidate() };
    result
}

fn is_numeric(time: CMTime) -> bool {
    time.timescale != 0
        && time.flags.contains(CMTimeFlags::Valid)
        && !time.flags.intersects(
            CMTimeFlags::Indefinite | CMTimeFlags::PositiveInfinity | CMTimeFlags::NegativeInfinity,
        )
}
/// Native (rate, channels, bits, float?) from the track's first format
/// description. The array contains `CMAudioFormatDescription` objects.
fn stream_format(
    track: &AVAssetTrack,
) -> Result<(f64, usize, Option<u32>, Option<bool>), DecodeError> {
    let descs = unsafe { track.formatDescriptions() };
    if descs.count() == 0 {
        return Err(DecodeError::InvalidPcm);
    }
    let first: Retained<AnyObject> = descs.objectAtIndex(0);
    // SAFETY: element of an audio track's formatDescriptions is always a
    // CMAudioFormatDescription; raw CF pointers of distinct CF types share
    // representation, and we only read through it.
    let desc: &CMAudioFormatDescription =
        unsafe { &*(&*first as *const AnyObject as *const CMAudioFormatDescription) };
    let asbd_ptr = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(desc) };
    // SAFETY: non-null for audio descriptions (checked); fields copied out
    // immediately, no borrow retained.
    let asbd: AudioStreamBasicDescription = unsafe { asbd_ptr.as_ref() }
        .copied()
        .ok_or(DecodeError::InvalidPcm)?;
    if asbd.mSampleRate <= 0.0 || asbd.mChannelsPerFrame == 0 {
        return Err(DecodeError::InvalidPcm);
    }
    let is_float = if asbd.mFormatID == kAudioFormatLinearPCM {
        Some(asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0)
    } else {
        None
    };
    let bits = if asbd.mBitsPerChannel > 0 {
        Some(asbd.mBitsPerChannel)
    } else {
        None
    };
    Ok((
        asbd.mSampleRate,
        asbd.mChannelsPerFrame as usize,
        bits,
        is_float,
    ))
}

// ------------------------------------------------------------ reader

/// kAudioFormatLinearPCM + native rate/channels, f32 interleaved.
/// Key strings are created by value (AVFoundation compares string content,
/// so this is identical to referencing the missing `AVFormatIDKey` statics).
fn pcm_settings(sample_rate: f64, channels: usize) -> Retained<NSDictionary<NSString, AnyObject>> {
    let keys = [
        NSString::from_str("AVFormatIDKey"),
        NSString::from_str("AVSampleRateKey"),
        NSString::from_str("AVNumberOfChannelsKey"),
        NSString::from_str("AVLinearPCMBitDepthKey"),
        NSString::from_str("AVLinearPCMIsFloatKey"),
        NSString::from_str("AVLinearPCMIsBigEndianKey"),
        NSString::from_str("AVLinearPCMIsNonInterleaved"),
    ];
    let v_format = NSNumber::numberWithUnsignedInt(0x6C70636D); // kAudioFormatLinearPCM
    let v_rate = NSNumber::numberWithDouble(sample_rate);
    let v_channels = NSNumber::numberWithUnsignedInteger(channels);
    let v_32 = NSNumber::numberWithInt(32);
    let v_float = NSNumber::numberWithBool(true);
    let v_no = NSNumber::numberWithBool(false);
    let values: [&AnyObject; 7] = [
        &v_format,
        &v_rate,
        &v_channels,
        &v_32,
        &v_float,
        &v_no,
        &v_no,
    ];
    let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
    NSDictionary::from_slices(&key_refs, &values)
}

struct Reader {
    reader: Retained<AVAssetReader>,
    output: Retained<AVAssetReaderTrackOutput>,
    channels: usize,
}

fn open_reader(
    path: &Path,
    stream_index: usize,
    window: Option<(f64, f64)>,
) -> Result<(Reader, f64), DecodeError> {
    let asset = open_asset(path)?;
    let tracks = audio_tracks(&asset)?;
    let track = tracks
        .get(stream_index)
        .ok_or_else(|| DecodeError::NoAudio(path.display().to_string()))?;
    reader_for_track(&asset, track, window)
}

fn reader_for_track(
    asset: &AVURLAsset,
    track: &AVAssetTrack,
    window: Option<(f64, f64)>,
) -> Result<(Reader, f64), DecodeError> {
    let (sample_rate, channels, _, _) = stream_format(track)?;
    let settings = pcm_settings(sample_rate, channels);
    reader_with_settings(asset, track, sample_rate, channels, &settings, window)
}

fn reader_with_settings(
    asset: &AVURLAsset,
    track: &AVAssetTrack,
    sample_rate: f64,
    channels: usize,
    settings: &NSDictionary<NSString, AnyObject>,
    window: Option<(f64, f64)>,
) -> Result<(Reader, f64), DecodeError> {
    // SAFETY: objects valid; reader creation copies settings.
    let reader = unsafe { AVAssetReader::assetReaderWithAsset_error(asset) }
        .map_err(|e| apple_error("AVAssetReader", Some(e)))?;
    // SAFETY: track belongs to reader's asset; settings dict well-formed.
    let output = unsafe {
        AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
            track,
            Some(settings),
        )
    };
    unsafe { output.setAlwaysCopiesSampleData(false) };
    if !unsafe { reader.canAddOutput(&output) } {
        return Err(DecodeError::UnsupportedOutput);
    }
    unsafe { reader.addOutput(&output) };
    if let Some((start, duration)) = window {
        // SAFETY: plain-data constructors; timescale/values finite.
        let range = unsafe {
            CMTimeRange::new(
                CMTime::new(
                    (start.max(0.0) * sample_rate).round() as i64,
                    sample_rate.round() as i32,
                ),
                CMTime::new(
                    (duration * sample_rate).round() as i64,
                    sample_rate.round() as i32,
                ),
            )
        };
        unsafe { reader.setTimeRange(range) };
    }
    if !unsafe { reader.startReading() } {
        let err = unsafe { reader.error() };
        return Err(apple_error("startReading", err));
    }
    Ok((
        Reader {
            reader,
            output,
            channels,
        },
        sample_rate,
    ))
}

fn check_completed(reader: &AVAssetReader, path: &Path) -> Result<(), DecodeError> {
    // SAFETY: status/error are thread-safe plain getters.
    let status = unsafe { reader.status() }.0;
    if status == 2 {
        // Completed.
        return Ok(());
    }
    let err = unsafe { reader.error() };
    Err(apple_error(
        &format!("reader status {status} for {}", path.display()),
        err,
    ))
}

/// Copy the framework block directly into aligned reusable f32 storage.
fn next_buffer(
    session: &Reader,
    first_pts: &mut Option<f64>,
    samples: &mut Vec<f32>,
) -> Result<bool, DecodeError> {
    loop {
        // SAFETY: output is reading; every taken buffer is invalidated below.
        let Some(sbuf) = (unsafe { session.output.copyNextSampleBuffer() }) else {
            return Ok(false);
        };
        if first_pts.is_none() {
            // SAFETY: plain-data getter on a live buffer.
            let pts = unsafe { sbuf.presentation_time_stamp() };
            if pts.timescale > 0 {
                *first_pts = Some(pts.value as f64 / pts.timescale as f64);
            }
        }
        let data = unsafe { sbuf.data_buffer() };
        // None = marker-only buffer (skipped below); InvalidPcm = corrupt.
        let result: Result<bool, DecodeError> = (|| {
            let Some(block) = data.as_deref() else {
                return Ok(false);
            };
            // SAFETY: plain getter on a live buffer.
            let total = unsafe { block.data_length() };
            if total == 0 {
                return Ok(false);
            }
            if !total.is_multiple_of(4 * session.channels) {
                return Err(DecodeError::InvalidPcm);
            }
            samples.resize(total / 4, 0.0);
            let dest = unsafe {
                std::ptr::NonNull::new_unchecked(samples.as_mut_ptr() as *mut std::ffi::c_void)
            };
            // SAFETY: dest is a valid writable allocation of total bytes.
            let status = unsafe { block.copy_data_bytes(0, total, dest) };
            if status != 0 {
                return Err(DecodeError::InvalidPcm);
            }
            Ok(true)
        })();
        unsafe { sbuf.invalidate() };
        match result {
            Ok(true) => return Ok(true),
            Ok(false) => continue, // marker-only buffer
            Err(e) => return Err(e),
        }
    }
}

/// How long a window read through AVFoundation may take; reads normally
/// take milliseconds.
const WINDOW_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
/// How long an idle AVFoundation window worker keeps thread-local assets.
const WINDOW_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Reserve before launching: even simultaneous timeouts can leave at most
/// four live window readers. A late return (or panic) releases its slot.
struct WindowReaders {
    inner: std::sync::Arc<PoolInner>,
    idle_timeout: std::time::Duration,
}

impl Default for WindowReaders {
    fn default() -> Self {
        Self::with_idle_timeout(WINDOW_IDLE_TIMEOUT)
    }
}

#[derive(Default)]
struct PoolInner {
    state: std::sync::Mutex<PoolState>,
    wake: std::sync::Condvar,
}

struct IdleWorker {
    id: u64,
    sender: mpsc::Sender<WindowTask>,
    exited: mpsc::Receiver<()>,
}

#[derive(Default)]
struct PoolState {
    active: Vec<std::sync::Arc<WindowRead>>,
    idle: Vec<IdleWorker>,
    sessions: usize,
    next_worker_id: u64,
}

struct WindowRead {
    path: PathBuf,
    timed_out: std::sync::atomic::AtomicBool,
}

static WINDOW_READERS: std::sync::LazyLock<WindowReaders> =
    std::sync::LazyLock::new(Default::default);
const WINDOW_LIMIT: usize = 4;

struct WindowSession<'a>(&'a WindowReaders);

impl<'a> WindowSession<'a> {
    fn new(readers: &'a WindowReaders) -> Self {
        let mut state = readers
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.sessions += 1;
        drop(state);
        Self(readers)
    }
}

impl Drop for WindowSession<'_> {
    fn drop(&mut self) {
        let idle = {
            let mut state = self
                .0
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.sessions = state.sessions.saturating_sub(1);
            if state.sessions == 0 {
                std::mem::take(&mut state.idle)
            } else {
                Vec::new()
            }
        };
        let waiters: Vec<_> = idle.into_iter().map(|worker| worker.exited).collect();
        let deadline = std::time::Instant::now() + self.0.idle_timeout;
        for exited in waiters {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let _ = exited.recv_timeout(remaining);
        }
    }
}

struct WindowTask {
    guard: ReleaseGuard,
    run: Box<dyn FnOnce() + Send>,
    done: mpsc::Sender<()>,
}

struct ReleaseGuard {
    read: Option<std::sync::Arc<WindowRead>>,
    worker: Option<IdleWorker>,
    pool: std::sync::Arc<PoolInner>,
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        use std::sync::{Arc, atomic::Ordering};
        let Some(read) = self.read.take() else {
            return;
        };
        let discarded = {
            let mut state = self
                .pool
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let timed_out = read.timed_out.load(Ordering::Relaxed);
            state.active.retain(|r| !Arc::ptr_eq(r, &read));
            let worker = self.worker.take();
            let discarded = if !timed_out
                && !std::thread::panicking()
                && state.sessions > 0
                && state.idle.len() < WINDOW_LIMIT
            {
                if let Some(worker) = worker {
                    state.idle.push(worker);
                }
                None
            } else {
                worker
            };
            self.pool.wake.notify_all();
            discarded
        };
        drop(discarded);
    }
}

impl WindowReaders {
    fn with_idle_timeout(idle_timeout: std::time::Duration) -> Self {
        Self {
            inner: std::sync::Arc::default(),
            idle_timeout,
        }
    }

    fn has_session(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            > 0
    }

    fn within<T: Send + 'static>(
        &self,
        path: &Path,
        limit: std::time::Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        use std::sync::{Arc, Mutex, atomic::Ordering};
        let wait_deadline = std::time::Instant::now() + limit;
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let timed_out = state
                .active
                .iter()
                .filter(|r| r.timed_out.load(Ordering::Relaxed))
                .collect::<Vec<_>>();
            if timed_out.iter().any(|r| r.path == path) || timed_out.len() >= WINDOW_LIMIT {
                return None;
            }
            drop(timed_out);
            if state.active.len() < WINDOW_LIMIT {
                break;
            }
            let remaining = wait_deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next, timeout) = self
                .inner
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next;
            if timeout.timed_out() {
                return None;
            }
        }
        let read = Arc::new(WindowRead {
            path: path.to_owned(),
            timed_out: false.into(),
        });
        let slot = Arc::new(Mutex::new(None));
        let out = slot.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let mut pending = Some(WindowTask {
            guard: ReleaseGuard {
                read: Some(read.clone()),
                worker: None,
                pool: self.inner.clone(),
            },
            run: Box::new(move || {
                let result = work();
                *out.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
            }),
            done: done_tx,
        });
        while let Some(worker) = state.idle.pop() {
            let mut task = pending.take().unwrap();
            let sender = worker.sender.clone();
            task.guard.worker = Some(worker);
            match sender.send(task) {
                Ok(()) => break,
                Err(err) => {
                    let mut task = err.0;
                    task.guard.worker = None;
                    pending = Some(task);
                }
            }
        }
        if let Some(mut task) = pending {
            let (sender, receive) = mpsc::channel::<WindowTask>();
            let (exit_tx, exited) = mpsc::channel::<()>();
            let idle_timeout = self.idle_timeout;
            let pool = self.inner.clone();
            let id = state.next_worker_id;
            state.next_worker_id += 1;
            if std::thread::Builder::new()
                .name("align-avfoundation-window".into())
                .spawn(move || {
                    loop {
                        let task = match receive.recv_timeout(idle_timeout) {
                            Ok(task) => task,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                // Remove ourselves under the pool lock so a caller
                                // cannot send a task into an expiring worker.
                                let removed = {
                                    let mut state = pool
                                        .state
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    state
                                        .idle
                                        .iter()
                                        .position(|w| w.id == id)
                                        .map(|pos| state.idle.swap_remove(pos))
                                };
                                drop(removed);
                                match receive.try_recv() {
                                    Ok(task) => task,
                                    Err(_) => break,
                                }
                            }
                        };
                        let guard = task.guard;
                        let run = task.run;
                        let done = task.done;
                        objc2::rc::autoreleasepool(|_| run());
                        drop(guard);
                        let _ = done.send(());
                    }
                    drop(receive);
                    objc2::rc::autoreleasepool(|_| {
                        ASSET_CACHE.with_borrow_mut(|cache| cache.clear());
                    });
                    drop(exit_tx);
                })
                .is_err()
            {
                task.guard.read.take();
                return None;
            }
            task.guard.worker = Some(IdleWorker {
                id,
                sender: sender.clone(),
                exited,
            });
            if let Err(err) = sender.send(task) {
                let mut task = err.0;
                task.guard.worker = None;
                task.guard.read.take();
                return None;
            }
        }
        state.active.push(read.clone());
        drop(state);
        // Queue wait time must not eat into the fresh AVFoundation read budget.
        match done_rx.recv_timeout(limit) {
            Ok(()) => slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _state = self
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                read.timed_out.store(true, Ordering::Relaxed);
                self.inner.wake.notify_all();
                drop(_state);
                eprintln!(
                    "warning: AVFoundation timed out reading {}; using portable decoding",
                    path.display()
                );
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        }
    }
}

/// A window decoded to 16 kHz mono through AVFoundation.
fn avfoundation_window(
    path: &Path,
    start_seconds: f64,
    duration_seconds: f64,
    source: AudioAnalysisSource,
) -> Result<(f64, Vec<f32>), DecodeError> {
    let (session, sample_rate) = open_reader(
        path,
        source.stream_index(),
        Some((start_seconds, duration_seconds)),
    )?;
    decode_window_reader(
        path,
        start_seconds,
        duration_seconds,
        source,
        session,
        sample_rate,
    )
}

struct CachedTrack {
    track: Retained<AVAssetTrack>,
    sample_rate: f64,
    channels: usize,
    settings: Retained<NSDictionary<NSString, AnyObject>>,
}

struct CachedAsset {
    path: PathBuf,
    revision: String,
    asset: Retained<AVURLAsset>,
    tracks: Vec<CachedTrack>,
}

thread_local! {
    static ASSET_CACHE: std::cell::RefCell<std::collections::VecDeque<CachedAsset>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

fn reader_for_cached_track(
    asset: &AVURLAsset,
    cached: &CachedTrack,
    window: Option<(f64, f64)>,
) -> Result<(Reader, f64), DecodeError> {
    reader_with_settings(
        asset,
        &cached.track,
        cached.sample_rate,
        cached.channels,
        &cached.settings,
        window,
    )
}

fn cached_window(
    entry: &CachedAsset,
    path: &Path,
    start: f64,
    duration: f64,
    source: AudioAnalysisSource,
) -> Result<(f64, Vec<f32>), DecodeError> {
    let track = entry
        .tracks
        .get(source.stream_index())
        .ok_or_else(|| DecodeError::NoAudio(path.display().to_string()))?;
    let (reader, rate) = reader_for_cached_track(&entry.asset, track, Some((start, duration)))?;
    decode_window_reader(path, start, duration, source, reader, rate)
}

fn avfoundation_window_cached(
    path: &Path,
    start_seconds: f64,
    duration_seconds: f64,
    source: AudioAnalysisSource,
) -> Result<(f64, Vec<f32>), DecodeError> {
    // Only ISO-BMFF containers carry an upfront sample table; stream formats
    // such as MP3 and MPEG-TS build lazy seek state that shifts with read order.
    if !crate::isobmff::is_candidate(path) {
        return avfoundation_window(path, start_seconds, duration_seconds, source);
    }
    let Some(revision) = align_core::cache::media_revision(path).ok() else {
        return avfoundation_window(path, start_seconds, duration_seconds, source);
    };
    ASSET_CACHE.with_borrow_mut(|cache| {
        if let Some(index) = cache
            .iter()
            .position(|entry| entry.path == path && entry.revision == revision)
        {
            let entry = cache.remove(index).unwrap();
            let result = cached_window(&entry, path, start_seconds, duration_seconds, source);
            if result.is_ok() {
                cache.push_back(entry);
                return result;
            }
        }
        let asset = open_asset(path)?;
        let tracks = audio_tracks(&asset)?
            .into_iter()
            .map(|track| {
                let (sample_rate, channels, _, _) = stream_format(&track)?;
                Ok(CachedTrack {
                    track,
                    sample_rate,
                    channels,
                    settings: pcm_settings(sample_rate, channels),
                })
            })
            .collect::<Result<Vec<_>, DecodeError>>()?;
        let entry = CachedAsset {
            path: path.to_owned(),
            revision,
            asset,
            tracks,
        };
        let result = cached_window(&entry, path, start_seconds, duration_seconds, source);
        if result.is_ok() {
            cache.retain(|old| old.path != path);
            if cache.len() == 32 {
                cache.pop_front();
            }
            cache.push_back(entry);
        }
        result
    })
}

fn decode_window_reader(
    path: &Path,
    start_seconds: f64,
    duration_seconds: f64,
    source: AudioAnalysisSource,
    session: Reader,
    sample_rate: f64,
) -> Result<(f64, Vec<f32>), DecodeError> {
    let want = (duration_seconds * 16_000.0).ceil() as usize + 64;
    let samples = std::cell::RefCell::new(Vec::with_capacity(want.min(16_000 * 12)));
    let mut pipe = crate::mono::MonoPipe::new(
        sample_rate,
        16_000.0,
        session.channels,
        source.selected_channel(),
        source.mixes_channels(),
        |s: &[f32]| {
            samples.borrow_mut().extend_from_slice(s);
            Ok(())
        },
    )?;
    // Read presentation timestamps from the sample buffers.
    let mut actual_start = None::<f64>;
    let mut block = Vec::new();
    while samples.borrow().len() < want && next_buffer(&session, &mut actual_start, &mut block)? {
        pipe.push_interleaved(&block)?;
    }
    check_completed(&session.reader, path)?;
    pipe.finish()?;
    let mut samples = samples.into_inner();
    samples.truncate(want);
    Ok((actual_start.unwrap_or(start_seconds.max(0.0)), samples))
}

fn fingerprint_reader(
    path: &Path,
    session: Reader,
    sample_rate: f64,
    source: AudioAnalysisSource,
    consume: &mut dyn FnMut(&[f32]) -> Result<(), DecodeError>,
) -> Result<(), DecodeError> {
    let mut pipe = crate::mono::MonoPipe::new(
        sample_rate,
        8000.0,
        session.channels,
        source.selected_channel(),
        source.mixes_channels(),
        consume,
    )?;
    let mut pts = None;
    let mut block = Vec::new();
    while next_buffer(&session, &mut pts, &mut block)? {
        pipe.push_interleaved(&block)?;
    }
    check_completed(&session.reader, path)?;
    pipe.finish()
}

fn native_blocks(
    path: &Path,
    session: Reader,
    sample_rate: f64,
    consume: &mut dyn FnMut(crate::backend::NativeBlock) -> Result<(), DecodeError>,
) -> Result<Option<f64>, DecodeError> {
    let mut actual = None;
    let mut floats = Vec::new();
    while next_buffer(&session, &mut actual, &mut floats)? {
        consume(crate::backend::NativeBlock {
            sample_rate,
            channels: session.channels,
            frames: crate::mono::deinterleave_f32(&floats, session.channels),
        })?;
    }
    check_completed(&session.reader, path)?;
    Ok(actual)
}

// ------------------------------------------------------------ backend

pub struct AppleNativeBackend;

/// Route MXF through the portable engine (AVFoundation cannot open it).
fn is_mxf(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mxf"))
}

impl AppleNativeBackend {
    fn window(
        &self,
        use_cache: bool,
        path: &Path,
        start_seconds: f64,
        duration_seconds: f64,
        source: AudioAnalysisSource,
    ) -> Result<(f64, Vec<f32>), DecodeError> {
        if is_mxf(path) {
            return crate::portable::PortableBackend.decode_window_16k(
                path,
                start_seconds,
                duration_seconds,
                source,
            );
        }
        if source == AudioAnalysisSource::AllMixed {
            let stream_count = audio_stream_count(path)?;
            return crate::mix::decode_all_streams_window_16k(
                self,
                path,
                stream_count,
                start_seconds,
                duration_seconds,
            );
        }
        // Reuse the PCM reader selected for this window. Compressed movies
        // retain AVFoundation's native timeline and seek behavior.
        let stream = source.stream_index();
        let reader = if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
        {
            crate::sym::AudioReader::validated(path, stream).ok()
        } else {
            crate::sym::AudioReader::pcm(path, stream)
        };
        if let Some(reader) = reader
            && let Ok(window) = reader.decode_window(start_seconds, duration_seconds, source)
        {
            return Ok(window);
        }
        // AVAssetReader has been seen to block for good inside startReading
        // and copyNextSampleBuffer. A window it does not deliver in time is
        // read by the portable engine, and the blocked reader is left behind.
        let portable = || {
            crate::portable::PortableBackend.decode_window_16k(
                path,
                start_seconds,
                duration_seconds,
                source,
            )
        };
        let owned = path.to_path_buf();
        WINDOW_READERS
            .within(path, WINDOW_DEADLINE, move || {
                if use_cache {
                    avfoundation_window_cached(&owned, start_seconds, duration_seconds, source)
                } else {
                    avfoundation_window(&owned, start_seconds, duration_seconds, source)
                }
            })
            .unwrap_or_else(portable)
    }
}

impl MediaBackend for AppleNativeBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::AppleNative
    }

    fn inspect(&self, path: &Path) -> Result<ProbeReport, DecodeError> {
        if is_mxf(path) {
            return crate::portable::PortableBackend.inspect(path);
        }
        self.inspect_for_import(path, None, None)
            .map(|inspection| inspection.report)
    }

    fn local_inspection<'a>(&'a self, path: &'a Path) -> Option<crate::backend::Inspection<'a>> {
        use crate::backend::{Inspection, NativeBlock};
        if is_mxf(path) {
            return None;
        }
        let Some(mut wave) = crate::pcm::PcmTrack::inspection_wave(path) else {
            return crate::isobmff::local_iso_inspection(path, true);
        };
        let report = wave.probe();
        let sample_rate = wave.sample_rate;
        let channels = wave.channels;
        Some(Inspection {
            report,
            opening_audio: Box::new(move |index, consume| {
                if index != 0 {
                    return Err(DecodeError::InvalidPcm);
                }
                wave.read_f32(0, Some((3. * sample_rate) as u64), &mut |planes| {
                    consume(NativeBlock {
                        sample_rate,
                        channels,
                        frames: std::mem::take(planes),
                    })
                })
            }),
        })
    }
    fn local_mono_8k(
        &self,
        path: &Path,
        source: AudioAnalysisSource,
        consume: &mut dyn FnMut(&[f32]) -> Result<(), DecodeError>,
    ) -> Option<Result<(), DecodeError>> {
        let mut pcm = crate::pcm::PcmTrack::open(path, source.stream_index())?;
        Some(pcm.fingerprint(source, consume))
    }
    fn inspect_for_import<'a>(
        &'a self,
        path: &'a Path,
        prepared: Option<&'a crate::backend::PreparedAudio>,
        cache: Option<&align_core::FingerprintCache>,
    ) -> Result<crate::backend::Inspection<'a>, DecodeError> {
        use crate::backend::Inspection;
        if is_mxf(path) {
            return crate::portable::PortableBackend.inspect_for_import(path, None, cache);
        }
        if let Some(inspection) = self.local_inspection(path) {
            return Ok(inspection);
        }
        let revision = prepared.and_then(|_| align_core::cache::media_revision(path).ok());
        let asset = open_asset(path)?;
        // SAFETY: plain-data property getter.
        let duration = unsafe { asset.duration() };
        if duration.timescale <= 0 {
            return Err(DecodeError::InvalidPcm);
        }
        let seconds = duration.value as f64 / duration.timescale as f64;
        // NaN/infinite durations are rejected (plain `<=` lets NaN through).
        if !seconds.is_finite() || seconds <= 0.0 {
            return Err(DecodeError::InvalidPcm);
        }
        let audio = audio_tracks(&asset)?;
        let video = video_probe(&asset, path, cache)?;
        if audio.is_empty() && video.is_none() {
            return Err(DecodeError::NoAudio(path.display().to_string()));
        }
        let mut audio_streams = Vec::with_capacity(audio.len());
        for track in &audio {
            let (sample_rate, channels, bit_depth, is_float) = stream_format(track)?;
            // SAFETY: plain-data getters on a loaded audio track.
            let end = unsafe { track.timeRange().end() };
            audio_streams.push(AudioStreamProbe {
                sample_rate,
                channels,
                bit_depth,
                is_float,
                decoder_delay: 0.0,
                end_seconds: is_numeric(end)
                    .then(|| end.value as f64 / end.timescale as f64)
                    .filter(|end| end.is_finite() && *end > 0.0),
            });
        }

        let reusable =
            revision.filter(|_| audio_streams.len() == 1 && audio_streams[0].is_float.is_none());
        // Fingerprinting reuses the opened asset whether or not the opening
        // is read for LTC, which a file with timecode skips.
        if let (Some(prepared), Some(stamp)) = (prepared, reusable) {
            let asset = asset.clone();
            let file = path.to_owned();
            prepared.remember(
                path,
                stamp,
                Box::new(move |source, sink| {
                    let tracks = audio_tracks(&asset)?;
                    let track = tracks
                        .get(source.stream_index())
                        .ok_or(DecodeError::InvalidPcm)?;
                    let (reader, rate) = reader_for_track(&asset, track, None)?;
                    fingerprint_reader(&file, reader, rate, source, sink)
                }),
            );
        }
        let report = ProbeReport {
            duration_seconds: seconds,
            audio_streams,
            has_video: video.is_some(),
            video,
        };
        Ok(Inspection {
            report,
            opening_audio: Box::new(move |index, consume| {
                let track = audio.get(index).ok_or(DecodeError::InvalidPcm)?;
                let (session, rate) = reader_for_track(&asset, track, Some((0., 3.)))?;
                native_blocks(path, session, rate, consume)?;
                Ok(())
            }),
        })
    }

    fn fingerprint_tracks(
        &self,
        path: &Path,
        sources: &[AudioAnalysisSource],
        consume: crate::backend::TrackConsumer<'_>,
    ) -> Option<Result<(), DecodeError>> {
        crate::pcm::fingerprint_tracks(path, sources, &mut *consume).or_else(|| {
            is_mxf(path)
                .then(|| crate::ff::fingerprint_tracks(path, sources, consume))
                .flatten()
        })
    }

    fn decode_mono_8k(
        &self,
        path: &Path,
        source: AudioAnalysisSource,
        consume: &mut dyn FnMut(&[f32]) -> Result<(), DecodeError>,
    ) -> Result<(), DecodeError> {
        if is_mxf(path) {
            return crate::portable::PortableBackend.decode_mono_8k(path, source, consume);
        }
        if source == AudioAnalysisSource::AllMixed {
            let stream_count = audio_stream_count(path)?;
            return crate::mix::decode_all_streams_mono_8k(self, path, stream_count, consume);
        }
        if let Some(result) = self.local_mono_8k(path, source, consume) {
            return result;
        }
        let (session, sample_rate) = open_reader(path, source.stream_index(), None)?;
        fingerprint_reader(path, session, sample_rate, source, consume)
    }

    fn decode_window_16k(
        &self,
        path: &Path,
        start_seconds: f64,
        duration_seconds: f64,
        source: AudioAnalysisSource,
    ) -> Result<(f64, Vec<f32>), DecodeError> {
        self.window(
            WINDOW_READERS.has_session(),
            path,
            start_seconds,
            duration_seconds,
            source,
        )
    }

    fn window_decoder(&self) -> crate::backend::WindowDecoder<'_> {
        let session = WindowSession::new(&WINDOW_READERS);
        Box::new(move |path, start, duration, source| {
            let _ = &session;
            self.window(true, path, start, duration, source)
        })
    }

    fn decode_native(
        &self,
        path: &Path,
        stream_index: usize,
        range: Option<(f64, Option<f64>)>,
        consume: &mut dyn FnMut(crate::backend::NativeBlock) -> Result<(), DecodeError>,
    ) -> Result<f64, DecodeError> {
        if is_mxf(path) {
            return crate::portable::PortableBackend.decode_native(
                path,
                stream_index,
                range,
                consume,
            );
        }
        let window = range.map(|(start, duration)| (start, duration.unwrap_or(1e9)));
        let (session, sample_rate) = open_reader(path, stream_index, window)?;
        Ok(native_blocks(path, session, sample_rate, consume)?
            .unwrap_or(range.map_or(0.0, |(s, _)| s.max(0.0))))
    }

    fn decode_native_i32(
        &self,
        path: &Path,
        stream_index: usize,
        range: Option<(f64, Option<f64>)>,
        consume: &mut dyn FnMut(crate::backend::NativeBlockI32) -> Result<(), DecodeError>,
    ) -> Result<f64, DecodeError> {
        // AVFoundation's PCM conversion rounds some 32-bit integer values.
        // Keep integer stems on the bit-exact Symphonia/PCM/FFmpeg path.
        crate::portable::PortableBackend.decode_native_i32(path, stream_index, range, consume)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MediaBackend;

    #[test]
    fn mxf_extension_is_case_insensitive() {
        assert!(is_mxf(Path::new("clip.MXF")));
        assert!(is_mxf(Path::new("clip.mxf")));
        assert!(!is_mxf(Path::new("clip.MTS")));
        assert!(!is_mxf(Path::new("clip.m2TS")));
        assert!(!is_mxf(Path::new("clip.mov")));
    }

    /// The sample tables classify picture timing exactly as AVFoundation's
    /// cursor walk does, and are used for movies with compressed sound or
    /// none, not only for movies with PCM sound.
    #[test]
    fn table_picture_timing_matches_the_cursor_without_pcm_audio() {
        let Some(ffmpeg) = crate::ff::test_ffmpeg() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let picture = ["-f", "lavfi", "-i", "testsrc2=s=64x36:r=25:d=2"];
        let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=2", "-c:a", "aac"];
        let variable = ["-vf", "setpts='if(lt(N,20),N/25/TB,(N+N/3)/25/TB)'"];
        let mut cases: Vec<(&str, Vec<&str>)> = vec![
            ("aac.mp4", [&picture[..], &sound[..]].concat()),
            ("silent.mov", picture.to_vec()),
            (
                "variable.mp4",
                [
                    &picture[..],
                    &sound[..],
                    &variable[..],
                    &["-fps_mode", "vfr"][..],
                ]
                .concat(),
            ),
        ];
        for (name, args) in &mut cases {
            let name = *name;
            args.extend(["-c:v", "mpeg4", "-bf", "0", "-shortest"]);
            let path = dir.path().join(name);
            let status = std::process::Command::new(&ffmpeg)
                .args(["-y", "-v", "error"])
                .args(&*args)
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success(), "{name}");
            let asset = open_asset(&path).unwrap();
            let video = load_tracks(&asset, unsafe { AVMediaTypeVideo }.unwrap()).unwrap();
            let track = &video[0];
            let range = unsafe { track.timeRange() };
            let table = table_frame_rate_mode(&path, track, range);
            // The tables may decline, as for this variable-rate edit; they
            // never disagree.
            if name != "variable.mp4" {
                assert!(table.is_some(), "{name}");
            }
            assert!(
                table.is_none_or(|mode| mode == cursor_frame_rate_mode(track, range)),
                "{name}"
            );
        }
    }

    fn fixture_wav(
        dir: &std::path::Path,
        name: &str,
        rate: u32,
        secs: u64,
        seed: u64,
    ) -> std::path::PathBuf {
        let path = dir.join(name);
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut s = seed;
        let mut next = move || {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((s >> 33) as f32 / u32::MAX as f32) * 2.0 - 1.0
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        for _ in 0..rate as u64 * secs {
            let v = next();
            w.write_sample(v).unwrap();
            w.write_sample(v).unwrap();
        }
        w.finalize().unwrap();
        path
    }

    fn fixture_dir(tag: &str) -> std::path::PathBuf {
        // Unique per test: parallel tests share the process (and pid) and
        // must never delete each other's fixtures mid-decode.
        let dir = std::env::temp_dir().join(format!("align-apple-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn foundation_linkage_works() {
        let url = file_url(Path::new("/tmp/clip.wav")).expect("file url");
        assert!(url.isFileURL());
    }

    #[test]
    fn standard_timecode_track_reads() {
        let ffmpeg = match crate::ff::test_ffmpeg() {
            Some(b) => b,
            None => {
                eprintln!("SKIP: no ffmpeg binary");
                return;
            }
        };
        let dir = fixture_dir("tmcd");
        let mp4 = dir.join("tc.mp4");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x480:rate=25:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "mpeg4",
                "-c:a",
                "aac",
                "-timecode",
                "01:02:03:04",
                "-shortest",
            ])
            .arg(&mp4)
            .status()
            .expect("spawn ffmpeg");
        if !status.success() {
            eprintln!("SKIP: ffmpeg tmcd generation failed");
            return;
        }
        let probe = AppleNativeBackend.inspect(&mp4).expect("inspect");
        assert!(probe.has_video);
        let tc = probe
            .video
            .as_ref()
            .and_then(|v| v.source_timecode.clone())
            .expect("timecode");
        assert_eq!(tc.text, "01:02:03:04");
        assert!(!tc.drop_frame);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_frame_timecode_agrees_across_backends() {
        // Same 29.97 DF file through AVFoundation tmcd and ffprobe tags:
        // labels and elapsed must agree exactly (shared constructors).
        let ffmpeg = match crate::ff::test_ffmpeg() {
            Some(b) => b,
            None => {
                eprintln!("SKIP: no ffmpeg binary");
                return;
            }
        };
        let dir = fixture_dir("tmcd-df");
        let mp4 = dir.join("tc-df.mp4");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x480:rate=30000/1001:duration=4",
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
                "-timecode",
                "01:00:00;00",
                "-shortest",
            ])
            .arg(&mp4)
            .status()
            .expect("spawn ffmpeg");
        if !status.success() {
            eprintln!("SKIP: ffmpeg DF tmcd generation failed");
            return;
        }
        let apple = AppleNativeBackend.inspect(&mp4).expect("apple inspect");
        let portable = crate::portable::PortableBackend
            .inspect(&mp4)
            .expect("portable inspect");
        let (Some(atc), Some(ptc)) = (
            apple.video.as_ref().and_then(|v| v.source_timecode.clone()),
            portable
                .video
                .as_ref()
                .and_then(|v| v.source_timecode.clone()),
        ) else {
            eprintln!("SKIP: DF tmcd not round-tripped by ffmpeg");
            return;
        };
        assert_eq!(atc, ptc, "apple={atc:?} portable={ptc:?}");
        assert!(atc.drop_frame);
        assert_eq!(atc.frame_duration, align_core::MediaTime::new(1001, 30_000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AVFoundation cannot open MXF; the macOS engine reads it through
    /// FFmpeg, with the same results as the portable engine.
    #[test]
    fn mxf_is_read_through_ffmpeg() {
        let (Some(ffmpeg), Some(_)) = (crate::ff::test_ffmpeg(), crate::ff::test_ffprobe()) else {
            return;
        };
        let dir = fixture_dir("mxf");
        let mxf = dir.join("A001C001.MXF");
        let ok = std::process::Command::new(ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=320x240:rate=25")
            .args(["-f", "lavfi", "-i", "anoisesrc=r=48000:a=0.3", "-t", "2"])
            .args(["-map", "0:v", "-map", "1:a", "-map", "1:a", "-ac", "1"])
            .args(["-c:v", "mpeg2video", "-c:a", "pcm_s24le"])
            .arg(&mxf)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("SKIP: FFmpeg without MXF support");
            return;
        }
        let apple = AppleNativeBackend
            .inspect(&mxf)
            .expect("MXF inspects on macOS");
        let portable = crate::portable::PortableBackend.inspect(&mxf).unwrap();
        assert_eq!(apple, portable);
        assert_eq!(apple.audio_streams.len(), 2);
        let mut samples = 0;
        AppleNativeBackend
            .decode_mono_8k(&mxf, AudioAnalysisSource::Automatic, &mut |block| {
                samples += block.len();
                Ok(())
            })
            .unwrap();
        assert!(samples.abs_diff(16_000) < 100, "{samples} samples");
        let (_, window) = AppleNativeBackend
            .decode_window_16k(&mxf, 0.5, 1.0, AudioAnalysisSource::Automatic)
            .unwrap();
        assert!(window.len() >= 16_000, "{} window samples", window.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_matches_portable() {
        let dir = fixture_dir("probe");
        let wav = fixture_wav(&dir, "probe.wav", 44100, 3, 7);
        let apple = AppleNativeBackend.inspect(&wav).expect("apple inspect");
        let portable = crate::portable::PortableBackend
            .inspect(&wav)
            .expect("portable inspect");
        assert!((apple.duration_seconds - portable.duration_seconds).abs() < 1e-6);
        assert_eq!(apple.audio_streams, portable.audio_streams);
        assert_eq!(apple.has_video, portable.has_video);
        assert_eq!(apple.audio_streams.len(), 1);
        assert_eq!(apple.audio_streams[0].sample_rate, 44100.0);
        assert_eq!(apple.audio_streams[0].channels, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_decode_is_bit_identical_to_portable() {
        // Same PCM source + shared resample chain ⇒ identical streams.
        // This is the load-bearing conformance property: fingerprints and
        // caches stay comparable across engines.
        let dir = fixture_dir("stream");
        let wav = fixture_wav(&dir, "stream.wav", 48000, 5, 0xA);
        let mut a = Vec::new();
        AppleNativeBackend
            .decode_mono_8k(&wav, AudioAnalysisSource::Automatic, &mut |s| {
                a.extend_from_slice(s);
                Ok(())
            })
            .expect("apple decode");
        let mut p = Vec::new();
        crate::portable::PortableBackend
            .decode_mono_8k(&wav, AudioAnalysisSource::Automatic, &mut |s| {
                p.extend_from_slice(s);
                Ok(())
            })
            .expect("portable decode");
        assert_eq!(a.len(), p.len(), "lengths differ");
        assert_eq!(a, p, "streams differ");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Work that finishes in time gives its result; work that blocks past
    /// the limit gives none, and the caller goes on without it.
    #[test]
    fn timed_out_windows_release_capacity_when_the_worker_returns() {
        use std::sync::mpsc;
        use std::time::Duration;
        let readers = WindowReaders::default();
        let path = Path::new("camera.mov");
        let (release, blocked) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        assert_eq!(
            readers.within(path, Duration::from_millis(20), move || {
                blocked.recv().unwrap();
                finished.send(()).unwrap();
                7
            }),
            None
        );
        assert_eq!(readers.within(path, Duration::from_secs(1), || 8), None);
        assert_eq!(
            readers.within(Path::new("other.mov"), Duration::from_secs(1), || 9),
            Some(9)
        );
        release.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(2)).unwrap();
        let start = std::time::Instant::now();
        while readers
            .within(path, Duration::from_secs(1), || ())
            .is_none()
        {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "late reader still occupies a slot"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn fifth_waiter_wakes_promptly_when_one_of_four_slots_frees() {
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};
        let readers = Arc::new(WindowReaders::default());
        let (started_tx, started_rx) = mpsc::channel();
        let mut releases = Vec::new();
        let mut handles = Vec::new();
        for i in 0..WINDOW_LIMIT {
            let readers = readers.clone();
            let started = started_tx.clone();
            let (release_tx, release_rx) = mpsc::channel();
            releases.push(release_tx);
            handles.push(std::thread::spawn(move || {
                let path = PathBuf::from(format!("busy-{i}.mov"));
                readers.within(&path, Duration::from_secs(5), move || {
                    started.send(()).unwrap();
                    release_rx.recv().unwrap();
                    i
                })
            }));
        }
        for _ in 0..WINDOW_LIMIT {
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let waiter_readers = readers.clone();
        let waiter = std::thread::spawn(move || {
            let start = Instant::now();
            let value =
                waiter_readers.within(Path::new("fifth.mov"), Duration::from_secs(5), || 42);
            (value, start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(25));
        releases[0].send(()).unwrap();
        let (value, elapsed) = waiter.join().unwrap();
        assert_eq!(value, Some(42));
        assert!(
            elapsed < Duration::from_secs(2),
            "fifth waiter stalled: {elapsed:?}"
        );
        for release in &releases[1..] {
            release.send(()).unwrap();
        }
        for handle in handles {
            assert!(handle.join().unwrap().is_some());
        }
    }

    fn process_holds_file(target: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(expected) = std::fs::canonicalize(target) else {
            return false;
        };
        let Ok(entries) = std::fs::read_dir("/dev/fd") else {
            return false;
        };
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        for entry in entries.flatten() {
            let Some(fd) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<i32>().ok())
            else {
                continue;
            };
            let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
            if rc == 0 {
                let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                let opened = Path::new(std::ffi::OsStr::from_bytes(&buf[..len]));
                if opened == expected {
                    return true;
                }
            }
        }
        false
    }

    #[test]
    fn requests_at_idle_expiry_boundary_never_drop_tasks() {
        use std::sync::Arc;
        use std::time::Duration;
        let readers = Arc::new(WindowReaders::with_idle_timeout(Duration::from_millis(2)));
        let session = WindowSession::new(&readers);
        std::thread::scope(|scope| {
            for t in 0..4usize {
                let readers = readers.clone();
                scope.spawn(move || {
                    for i in 0..15usize {
                        std::thread::sleep(Duration::from_millis(((t + i) % 4 + 1) as u64));
                        let path = PathBuf::from(format!("expiry-{t}-{i}.mov"));
                        let value = readers.within(&path, Duration::from_secs(2), move || {
                            std::thread::sleep(Duration::from_millis(1));
                            t * 100 + i
                        });
                        assert_eq!(value, Some(t * 100 + i));
                    }
                });
            }
        });
        drop(session);
        assert!(
            readers
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .idle
                .is_empty()
        );
    }

    #[test]
    fn queue_wait_does_not_consume_read_timeout() {
        use std::sync::{Arc, mpsc};
        use std::time::Duration;
        let readers = Arc::new(WindowReaders::default());
        let (started_tx, started_rx) = mpsc::channel();
        let mut handles = Vec::new();
        for i in 0..WINDOW_LIMIT {
            let readers = readers.clone();
            let started = started_tx.clone();
            handles.push(std::thread::spawn(move || {
                let path = PathBuf::from(format!("hold-{i}.mov"));
                readers.within(&path, Duration::from_secs(2), move || {
                    started.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(35));
                    i
                })
            }));
        }
        for _ in 0..WINDOW_LIMIT {
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        // Waiting ~35 ms plus running ~35 ms exceeds the 60 ms limit if shared.
        let value = readers.within(Path::new("queued.mov"), Duration::from_millis(60), || {
            std::thread::sleep(Duration::from_millis(35));
            99
        });
        assert_eq!(value, Some(99));
        for handle in handles {
            assert!(handle.join().unwrap().is_some());
        }
    }

    #[test]
    fn window_decoder_and_idle_expiry_release_open_movie_handles() {
        use std::time::{Duration, Instant};
        let Some(ffmpeg) = crate::ff::test_ffmpeg() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("cached.mp4");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x36:rate=25:duration=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=3",
                "-c:v",
                "mpeg4",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&mp4)
            .status()
            .unwrap();
        assert!(status.success(), "could not create AAC fixture");

        let decoder = AppleNativeBackend.window_decoder();
        decoder(&mp4, 0.2, 0.8, AudioAnalysisSource::Automatic).unwrap();
        decoder(&mp4, 1.0, 0.8, AudioAnalysisSource::Automatic).unwrap();
        drop(decoder);
        assert!(
            WINDOW_READERS
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .idle
                .is_empty()
        );
        let start = Instant::now();
        while process_holds_file(&mp4) {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "AVURLAsset handle remained open after dropping window_decoder"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let readers = WindowReaders::with_idle_timeout(Duration::from_millis(50));
        let session = WindowSession::new(&readers);
        for window_start in [0.2, 1.0] {
            let owned = mp4.clone();
            readers
                .within(&mp4, WINDOW_DEADLINE, move || {
                    avfoundation_window_cached(
                        &owned,
                        window_start,
                        0.8,
                        AudioAnalysisSource::Automatic,
                    )
                })
                .expect("window completed")
                .unwrap();
        }
        std::thread::sleep(Duration::from_millis(120));
        let start = Instant::now();
        while process_holds_file(&mp4) {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "AVURLAsset handle remained open after idle worker expiry"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let owned = mp4.clone();
        readers
            .within(&mp4, WINDOW_DEADLINE, move || {
                avfoundation_window_cached(&owned, 0.5, 0.5, AudioAnalysisSource::Automatic)
            })
            .expect("respawned worker completed")
            .unwrap();
        drop(session);
        let start = Instant::now();
        while process_holds_file(&mp4) {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "AVURLAsset handle remained open after dropping session"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn non_canonical_frame_rate_movie_keeps_avfoundation_frame_duration() {
        let Some(ffmpeg) = crate::ff::test_ffmpeg() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mov = dir.path().join("fps15.mov");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x36:r=15:d=1",
                "-f",
                "lavfi",
                "-i",
                "sine=r=48000:d=1",
                "-c:v",
                "mpeg4",
                "-c:a",
                "pcm_s16le",
                "-shortest",
            ])
            .arg(&mov)
            .status()
            .unwrap();
        assert!(status.success(), "could not create 15 fps fixture");
        assert!(AppleNativeBackend.local_inspection(&mov).is_none());
        let report = AppleNativeBackend.inspect(&mov).unwrap();
        let duration = report
            .video
            .unwrap()
            .frame_duration
            .expect("15 fps frame duration");
        assert_eq!(duration.value * 15, i64::from(duration.timescale));
    }

    #[test]
    fn window_matches_portable() {
        let dir = fixture_dir("win");
        let wav = fixture_wav(&dir, "win.wav", 44100, 10, 0xB);
        let (a_start, a_win) = AppleNativeBackend
            .decode_window_16k(&wav, 3.0, 2.0, AudioAnalysisSource::Automatic)
            .expect("apple window");
        let (p_start, p_win) = crate::portable::PortableBackend
            .decode_window_16k(&wav, 3.0, 2.0, AudioAnalysisSource::Automatic)
            .expect("portable window");
        assert_eq!(a_start, p_start);
        assert_eq!(a_win, p_win);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
