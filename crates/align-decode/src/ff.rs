//! FFmpeg tier of the portable backend: header inspect via `ffprobe` JSON
//! and audio extraction via an `ffmpeg` stdout pipe for containers Symphonia
//! cannot demux (MTS/MXF/R3D, odd MP4s).
//!
//! Resource discipline: the child is killed on `Drop` (no zombies), stdout
//! is consumed in 64 KiB chunks (a 3-hour take never sits in RAM), and a
//! non-zero exit becomes [`DecodeError::Incomplete`] instead of silent
//! truncation. Decoded bytes are native-rate discrete-channel `f32le` —
//! resampling and mono selection stay in [`crate::mono`] for identical
//! numerics on every path.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::DecodeError;
use crate::backend::{AudioStreamProbe, ProbeReport, VideoProbe};
use crate::process::command;

const MAX_WINDOW_PROCESSES: usize = 4;
static WINDOW_PROCESSES: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

struct WindowPermit;

impl WindowPermit {
    fn acquire() -> Self {
        let (lock, ready) = &WINDOW_PROCESSES;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= MAX_WINDOW_PROCESSES {
            active = ready.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        Self
    }
}

impl Drop for WindowPermit {
    fn drop(&mut self) {
        let (lock, ready) = &WINDOW_PROCESSES;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active -= 1;
        ready.notify_one();
    }
}

/// Locate `ffprobe`/`ffmpeg`: explicit env override → executable's dir
/// (bundled sidecar layout) → PATH.
pub fn resolve_bin(env_var: &str, name: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(env_var) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate in [dir.join(name), dir.join(format!("{name}.exe"))] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|directory| find_in_directory(&directory, name))
    })
}

fn find_in_directory(directory: &Path, name: &str) -> Option<PathBuf> {
    let plain = directory.join(name);
    if plain.is_file() {
        return Some(plain);
    }
    #[cfg(windows)]
    {
        let executable = directory.join(format!("{name}.exe"));
        if executable.is_file() {
            return Some(executable);
        }
    }
    None
}

pub fn ffprobe_bin() -> Option<PathBuf> {
    resolve_bin("ALIGN_FFPROBE", "ffprobe")
}

pub fn ffmpeg_bin() -> Option<PathBuf> {
    resolve_bin("ALIGN_FFMPEG", "ffmpeg")
}

/// FFmpeg (or ffprobe) for a test that generates fixtures. Without it the
/// test is skipped with a notice, or fails when `ALIGN_REQUIRE_FFMPEG` is set
/// (as in CI), so a missing tool never lets a test pass silently.
#[cfg(test)]
pub(crate) fn test_tool(found: Option<PathBuf>, name: &str) -> Option<PathBuf> {
    if found.is_none() {
        assert!(
            std::env::var_os("ALIGN_REQUIRE_FFMPEG").is_none(),
            "{name} is required (ALIGN_REQUIRE_FFMPEG) but was not found"
        );
        eprintln!("skipped: {name} was not found");
    }
    found
}

#[cfg(test)]
pub(crate) fn test_ffmpeg() -> Option<PathBuf> {
    test_tool(ffmpeg_bin(), "FFmpeg")
}

#[cfg(test)]
pub(crate) fn test_ffprobe() -> Option<PathBuf> {
    test_tool(ffprobe_bin(), "ffprobe")
}

/// Headers already read, by file and revision: decoding a file's windows,
/// and each stage of a run, asked ffprobe for the same header again.
static PROBED: std::sync::LazyLock<std::sync::Mutex<ProbedHeaders>> =
    std::sync::LazyLock::new(Default::default);
/// ffprobe JSON and the revision it describes, by file.
type ProbedHeaders = std::collections::HashMap<PathBuf, (String, Vec<u8>)>;
/// Headers kept at most; a long session starts over past it.
const PROBED_LIMIT: usize = 4096;

/// Format and stream headers as ffprobe JSON. Each ffprobe start analyses
/// the opening packets (about 0.3 s for 4:2:2 10-bit camera video), so
/// inspection asks once and parses this for audio and video alike, and
/// asks again only once the file changes.
fn probe_json(path: &Path) -> Result<Vec<u8>, DecodeError> {
    let revision = media_revision(path);
    if let Some(json) = revision
        .as_deref()
        .and_then(|revision| probed_json(path, revision))
    {
        return Ok(json);
    }
    let json = run_probe(path)?;
    remember_probe_json(path, revision, &json);
    Ok(json)
}

fn probed() -> std::sync::MutexGuard<'static, ProbedHeaders> {
    PROBED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn probed_json(path: &Path, revision: &str) -> Option<Vec<u8>> {
    probed()
        .get(path)
        .filter(|(cached, _)| cached == revision)
        .map(|(_, json)| json.clone())
}

/// The header this run already read for the file as it is now.
pub(crate) fn cached_probe_json(path: &Path) -> Option<Vec<u8>> {
    probed_json(path, &media_revision(path)?)
}

/// Keeps a header read with the same ffprobe arguments, so later stages
/// do not ask again. `revision` is the file's revision from before the
/// read: a file that changed while ffprobe read it may have been read in
/// either state, and its header is not kept.
pub(crate) fn remember_probe_json(path: &Path, revision: Option<String>, json: &[u8]) {
    if let Some(revision) =
        revision.filter(|revision| media_revision(path).as_ref() == Some(revision))
    {
        let mut probed = probed();
        if probed.len() >= PROBED_LIMIT {
            probed.clear();
        }
        probed.insert(path.to_path_buf(), (revision, json.to_vec()));
    }
}

fn run_probe(path: &Path) -> Result<Vec<u8>, DecodeError> {
    let bin =
        ffprobe_bin().ok_or_else(|| DecodeError::FfmpegMissing("ffprobe not found".into()))?;
    let out = command(bin)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .map_err(DecodeError::Io)?;
    if !out.status.success() {
        return Err(DecodeError::Incomplete(format!(
            "ffprobe failed for {}",
            path.display()
        )));
    }
    Ok(out.stdout)
}

/// Header-only inspect. No sample data is read (audio-only invariant).
pub fn inspect(path: &Path) -> Result<ProbeReport, DecodeError> {
    // Clip IDs and source-time exports use the container's original duration.
    // Gapless trimming belongs to decoded PCM, not to source metadata.
    parse_ffprobe_json(&probe_json(path)?)
        .ok_or_else(|| DecodeError::Incomplete(format!("ffprobe JSON for {}", path.display())))
}

pub(crate) fn probed_sbr(path: &Path, index: usize) -> Option<bool> {
    let header: serde_json::Value = serde_json::from_slice(&probe_json(path).ok()?).ok()?;
    let stream = header["streams"]
        .as_array()?
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .nth(index)?;
    match stream["profile"].as_str()? {
        "HE-AAC" | "HE-AACv2" => Some(true),
        "LC" => Some(false),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct GaplessAudio {
    lead: f64,
    duration: f64,
}

/// Apple's single-track dual-rate HE-AAC stores the gapless counts in core
/// samples. FFmpeg 7 and 9 trim different counts automatically. For this
/// specific layout use the raw packet clock and trim exactly once.
fn apple_gapless(path: &Path, header: &serde_json::Value) -> Option<GaplessAudio> {
    let tag = header["format"]["tags"]["iTunSMPB"].as_str()?;
    let [stream] = header["streams"].as_array()?.as_slice() else {
        return None;
    };
    if stream["profile"] != "HE-AAC" {
        return None;
    }
    let movie = crate::isobmff::shared_movie(path)?;
    let [track] = movie.tracks.as_slice() else {
        return None;
    };
    let rate = num(&stream["sample_rate"])?;
    if track.edited_duration.is_some()
        || track.timescale == 0
        || rate != f64::from(track.timescale) * 2.0
    {
        return None;
    }
    let mut counts = tag
        .split_ascii_whitespace()
        .skip(1)
        .map(|s| u64::from_str_radix(s, 16).ok());
    let (priming, padding, valid) = (counts.next()??, counts.next()??, counts.next()??);
    if priming == 0
        || valid == 0
        || priming.checked_add(valid)?.checked_add(padding)? != track.media_duration
        || track.sample_count().checked_mul(1024)? != track.media_duration
    {
        return None;
    }
    // The Apple counts describe the core. Dual-rate SBR synthesis adds 481
    // core samples (ISO/IEC TR 14496-24). Edit lists and other encoders may
    // already include it, which is why they don't enter this path.
    let core_rate = f64::from(track.timescale);
    Some(GaplessAudio {
        lead: (priming as f64 + 481.) / core_rate,
        duration: valid as f64 / core_rate,
    })
}

fn num(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// An audio stream ending at least this long before its container has a
/// shorter track rather than an imprecise duration estimate.
const EARLY_AUDIO_END: f64 = 0.1;

/// Pure parser (unit-tested without a binary on disk).
pub fn parse_ffprobe_json(json: &[u8]) -> Option<ProbeReport> {
    parse_header(&serde_json::from_slice(json).ok()?)
}

fn parse_header(v: &serde_json::Value) -> Option<ProbeReport> {
    let streams = v.get("streams")?.as_array()?;
    // MPEG-TS records no edit list, so FFmpeg's output keeps AC-3's codec
    // delay; in MP4 and MOV FFmpeg trims it through the edit list.
    let transport_stream = v
        .get("format")
        .and_then(|f| f.get("format_name"))
        .and_then(|n| n.as_str())
        .is_some_and(|n| n.split(',').any(|n| n == "mpegts"));
    let format_start = v
        .get("format")
        .and_then(|f| num(f.get("start_time")?))
        .unwrap_or(0.0);
    let mut audio_streams = Vec::new();
    let mut has_video = false;
    for s in streams {
        match s.get("codec_type")?.as_str()? {
            "audio" => {
                let codec = s.get("codec_name").and_then(|c| c.as_str()).unwrap_or("");
                let is_float = if codec.contains("f32") || codec.contains("f64") {
                    Some(true)
                } else if codec.starts_with("pcm_") {
                    Some(false)
                } else {
                    None
                };
                let sample_rate = num(s.get("sample_rate")?)?;
                let decoder_delay = if transport_stream && matches!(codec, "ac3" | "eac3") {
                    256.0 / sample_rate
                } else {
                    0.0
                };
                audio_streams.push(AudioStreamProbe {
                    sample_rate,
                    channels: s.get("channels")?.as_u64()? as usize,
                    bit_depth: s
                        .get("bits_per_sample")
                        .and_then(|b| b.as_u64())
                        .map(|b| b as u32),
                    is_float,
                    decoder_delay,
                    // Kept below only for a track that ends early.
                    end_seconds: s.get("duration").and_then(num).map(|duration| {
                        s.get("start_time").and_then(num).unwrap_or(format_start) - format_start
                            + duration
                    }),
                })
            }
            "video" => {
                // Attached pictures (album art) are not video tracks.
                let attached = s
                    .get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                has_video |= attached != 1;
            }
            _ => {}
        }
    }
    if audio_streams.is_empty() && !has_video {
        return None;
    }
    let duration_seconds = num(v.get("format")?.get("duration")?)
        .or_else(|| {
            streams
                .iter()
                .filter_map(|s| num(s.get("duration")?))
                .fold(None::<f64>, |acc, d| Some(acc.map_or(d, |a: f64| a.max(d))))
        })
        .filter(|d| *d > 0.0)?;
    // FFmpeg's stream extents are estimates in some containers (MPEG-TS,
    // MXF) and may differ from the decodable audio by a few samples. Declare
    // an end only for an audio track that clearly stops before its
    // container, as a camera's can; otherwise rendering keeps its
    // container-end tolerance.
    for stream in &mut audio_streams {
        stream.end_seconds = stream.end_seconds.filter(|end| {
            end.is_finite() && *end > 0.0 && *end < duration_seconds - EARLY_AUDIO_END
        });
    }
    Some(ProbeReport {
        duration_seconds,
        audio_streams,
        has_video,
        video: None, // filled by inspect_full() from the same JSON
    })
}

/// Header inspect + video timing walk. Pure-header fast path when the
/// container has no video track.
pub fn inspect_full(path: &Path) -> Result<ProbeReport, DecodeError> {
    let cache = align_core::CacheSettings::load()
        .enabled
        .then(|| align_core::FingerprintCache::new(None));
    inspect_full_with_cache(path, cache.as_ref())
}

pub(crate) fn inspect_full_with_cache(
    path: &Path,
    cache: Option<&align_core::FingerprintCache>,
) -> Result<ProbeReport, DecodeError> {
    // Taken before the header is read: the cached timing walk includes the
    // header's frame rate.
    let revision = cache.and_then(|_| media_revision(path));
    let json = probe_json(path)?;
    let mut report = parse_ffprobe_json(&json)
        .ok_or_else(|| DecodeError::Incomplete(format!("ffprobe JSON for {}", path.display())))?;
    if report.has_video {
        report.video = parse_video_stream(&json)
            .and_then(|header| video_probe(path, &header, revision, cache));
    }
    Ok(report)
}

struct FfVideoStream {
    width: u32,
    height: u32,
    avg_fps: Option<f64>,
    timecode: Option<String>,
}

/// First video stream's header facts + optional `timecode` tag. MXF keeps
/// the timecode in the format tags, which need `-show_format`.
fn parse_video_stream(json: &[u8]) -> Option<FfVideoStream> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let stream = v.get("streams")?.as_array()?.iter().find(|s| {
        s.get("codec_type").and_then(|c| c.as_str()) == Some("video")
            && s.get("disposition")
                .and_then(|d| d.get("attached_pic"))
                .and_then(|a| a.as_u64())
                != Some(1)
    })?;
    Some(FfVideoStream {
        width: stream.get("width")?.as_u64()? as u32,
        height: stream.get("height")?.as_u64()? as u32,
        avg_fps: stream.get("avg_frame_rate").and_then(parse_rational),
        timecode: stream
            .get("tags")
            .and_then(|t| t.get("timecode"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .or_else(|| {
                v.get("format")?
                    .get("tags")?
                    .get("timecode")?
                    .as_str()
                    .map(str::to_string)
            }),
    })
}

fn parse_rational(value: &serde_json::Value) -> Option<f64> {
    let text = value.as_str()?;
    let (num, den) = text.split_once('/')?;
    let (num, den): (f64, f64) = (num.parse().ok()?, den.parse().ok()?);
    if den == 0.0 {
        return None;
    }
    Some(num / den)
}

/// Packet order follows decoding, which can differ from presentation
/// order for B-frames. Store timestamps only (8 bytes per frame), then
/// compare adjacent presentation times after sorting. No video is decoded.
pub(crate) struct PacketTiming {
    durations: align_core::RangeAccumulator,
    presentation_times: Vec<f64>,
}

impl Default for PacketTiming {
    fn default() -> Self {
        Self {
            durations: align_core::RangeAccumulator::new(),
            presentation_times: Vec::new(),
        }
    }
}

impl PacketTiming {
    pub(crate) fn observe(&mut self, pts: f64, duration: f64) {
        self.durations.observe(duration);
        if pts.is_finite() {
            self.presentation_times.push(pts);
        }
    }

    pub(crate) fn mode(mut self) -> align_core::VideoFrameRateMode {
        use align_core::{RangeAccumulator, VideoFrameRateMode};
        self.presentation_times.sort_unstable_by(f64::total_cmp);
        let mut deltas = RangeAccumulator::new();
        for pair in self.presentation_times.windows(2) {
            deltas.observe(pair[1] - pair[0]);
        }
        if self.durations.is_variable() || deltas.is_variable() {
            VideoFrameRateMode::Variable
        } else if self.durations.count().max(deltas.count()) >= 2 {
            VideoFrameRateMode::Constant
        } else {
            VideoFrameRateMode::Unknown
        }
    }
}

/// Nominal rate from the header, snapped through the broadcast table.
fn header_frame_duration(header: &FfVideoStream) -> Option<align_core::MediaTime> {
    align_core::canonical_frame_duration(header.avg_fps?, None)
}

pub(crate) fn media_revision(path: &Path) -> Option<String> {
    align_core::cache::media_revision(path).ok()
}

/// The walk is cached per file revision; `frame_duration` runs only when
/// it is not. `revision` is the file's revision from before its header was
/// read, so a header and a walk of different versions are never cached.
fn cached_video_timing(
    path: &Path,
    revision: Option<String>,
    cache: Option<&align_core::FingerprintCache>,
    frame_duration: impl FnOnce(&Path) -> Result<Option<align_core::MediaTime>, DecodeError>,
) -> Result<align_core::VideoTimingInspection, DecodeError> {
    let bin =
        ffprobe_bin().ok_or_else(|| DecodeError::FfmpegMissing("ffprobe not found".into()))?;
    let entry = cache.and_then(|cache| {
        let bin = bin.canonicalize().ok()?;
        let decoder = format!("{}:{}", bin.display(), media_revision(&bin)?);
        cache
            .for_backend("portable-timing1")
            .video_timing_entry(path, &decoder)
    });
    if let Some(timing) = entry.as_ref().and_then(|e| e.load()) {
        return Ok(timing);
    }
    let timing = video_timing_uncached(path, &bin, frame_duration(&bin)?)?;
    // A scan racing a media rewrite must not publish a cached classification.
    if revision.is_some()
        && revision == media_revision(path)
        && let Some(entry) = entry
    {
        entry.save(timing);
    }
    Ok(timing)
}

fn video_timing_uncached(
    path: &Path,
    bin: &Path,
    frame_duration: Option<align_core::MediaTime>,
) -> Result<align_core::VideoTimingInspection, DecodeError> {
    use std::io::BufRead;

    let mut child = command(bin)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time,duration_time",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(DecodeError::Io)?;
    let stdout = child.stdout.take().ok_or(DecodeError::UnsupportedOutput)?;

    let mut timing = PacketTiming::default();
    let read_result = (|| {
        for line in std::io::BufReader::new(stdout).lines() {
            let line = line.map_err(DecodeError::Io)?;
            let mut fields = line.split(',');
            let mut next_number = || {
                fields
                    .next()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .unwrap_or(f64::NAN)
            };
            timing.observe(next_number(), next_number());
            if timing.durations.is_variable() {
                break;
            }
        }
        Ok::<(), DecodeError>(())
    })();
    let early = timing.durations.is_variable() || read_result.is_err();
    if early {
        let _ = child.kill();
    }
    let status = child.wait().map_err(DecodeError::Io)?;
    read_result?;
    if !early && !status.success() {
        return Err(DecodeError::Incomplete(format!(
            "ffprobe packet timing failed for {}",
            path.display()
        )));
    }
    Ok(align_core::VideoTimingInspection {
        frame_duration,
        mode: timing.mode(),
    })
}

/// Full video probe: header facts + timing walk + timecode tag.
fn video_probe(
    path: &Path,
    header: &FfVideoStream,
    revision: Option<String>,
    cache: Option<&align_core::FingerprintCache>,
) -> Option<VideoProbe> {
    let timing =
        cached_video_timing(path, revision, cache, |_| Ok(header_frame_duration(header))).ok()?;
    Some(VideoProbe {
        width: header.width,
        height: header.height,
        frame_duration: timing.frame_duration,
        mode: timing.mode,
        source_timecode: timecode_from_header(header),
    })
}

/// Timecode tag at the header's true rate: `avg_frame_rate` snaps through
/// the canonical broadcast table (29.97 → `1001/30000`, never rounded to
/// `1/30`), then the label validates as NDF/DF. `None` when the rate is
/// unknown or the label is forbidden — never guessed. Pure (no binary).
fn timecode_from_header(header: &FfVideoStream) -> Option<align_core::SourceTimecode> {
    let duration = header_frame_duration(header)?;
    align_core::SourceTimecode::from_label(header.timecode.as_deref()?, duration)
}

pub type AudioPipe = PcmPipe<f32>;
pub type AudioPipeI32 = PcmPipe<i32>;

pub trait PipeSample: Sized {
    const FORMAT: &'static str;
    const CODEC: &'static str;
    fn decode(bytes: [u8; 4]) -> Self;
}

impl PipeSample for f32 {
    const FORMAT: &'static str = "f32le";
    const CODEC: &'static str = "pcm_f32le";
    fn decode(bytes: [u8; 4]) -> Self {
        Self::from_le_bytes(bytes)
    }
}
impl PipeSample for i32 {
    const FORMAT: &'static str = "s32le";
    const CODEC: &'static str = "pcm_s32le";
    fn decode(bytes: [u8; 4]) -> Self {
        Self::from_le_bytes(bytes)
    }
}
pub struct PcmPipe<T> {
    sample: std::marker::PhantomData<T>,
    child: Child,
    stdout: Box<dyn Read + Send>,
    retry: Option<(Command, usize)>,
    late_by: f64,
    channels: usize,
    leftover: Vec<u8>,
}

impl<T: PipeSample> PcmPipe<T> {
    /// Native-rate, discrete-channel PCM. Window times are relative to the
    /// file presentation origin (format start). A bounded sparse read may
    /// seek the demuxer, then trim by timestamp after decoder preroll.
    pub fn spawn(
        path: &Path,
        stream_index: usize,
        window: Option<(f64, f64)>,
        channels: usize,
    ) -> Result<Self, DecodeError> {
        Self::presented(path, stream_index, window, channels, 0.)
    }

    pub(crate) fn presented(
        path: &Path,
        stream_index: usize,
        window: Option<(f64, f64)>,
        channels: usize,
        decoder_delay: f64,
    ) -> Result<Self, DecodeError> {
        let bin =
            ffmpeg_bin().ok_or_else(|| DecodeError::FfmpegMissing("ffmpeg not found".into()))?;
        let header: Option<serde_json::Value> = path
            .is_file()
            .then(|| probe_json(path).ok())
            .flatten()
            .and_then(|raw| serde_json::from_slice(&raw).ok());
        let header = header.as_ref();
        let format = header.map(|h| &h["format"]);
        let stream = header.and_then(|h| h["streams"].as_array()).and_then(|s| {
            s.iter()
                .filter(|s| s["codec_type"] == "audio")
                .nth(stream_index)
        });
        let starts = stream
            .and_then(|s| num(&s["start_time"]))
            .zip(format.and_then(|f| num(&f["start_time"])));
        let gapless = header.and_then(|h| apple_gapless(path, h));
        // A TS demuxer may rebase on the *mapped* track after stream
        // selection. Preserve original packet timestamps and explicitly trim
        // on the container clock instead of relying on that shifting origin.
        let absolute = format
            .and_then(|f| f["format_name"].as_str())
            .is_some_and(|n| matches!(n, "mpegts" | "mxf"))
            && starts.is_some();
        let requested = window.map_or(0., |(s, _)| s.max(0.));
        let late_by = if absolute {
            starts.map_or(0., |(stream, format)| (stream - format - requested).max(0.))
        } else {
            0.
        };
        let window = if let Some(audio) = gapless {
            let length = window.map_or(audio.duration, |(_, length)| length);
            Some((
                requested + audio.lead,
                length.min((audio.duration - requested).max(0.)),
            ))
        } else if window.is_some() || decoder_delay > 0. {
            let origin = if absolute {
                starts.map_or(0., |(_, f)| f)
            } else {
                0.
            };
            Some((
                origin + requested + late_by + decoder_delay,
                (window.map_or(WHOLE_FILE, |(_, d)| d) - late_by).max(0.),
            ))
        } else {
            None
        };
        let make_command = |seek: Option<f64>| {
            let mut cmd = command(&bin);
            cmd.args(["-v", "error", "-hide_banner"]);
            if gapless.is_some() {
                cmd.args(["-flags2", "+skip_manual", "-copyts"]);
            } else if absolute {
                cmd.arg("-copyts");
            } else if seek.is_some() {
                cmd.args(["-copyts", "-start_at_zero"]);
            }
            if let Some(seek) = seek {
                cmd.arg("-ss").arg(seek.to_string());
            }
            cmd.arg("-i").arg(path);
            if let Some((start, duration)) = window {
                cmd.arg("-ss")
                    .arg(start.to_string())
                    .arg("-t")
                    .arg(duration.to_string());
            }
            cmd.args(["-map", &format!("0:a:{stream_index}"), "-vn"])
                .args([
                    "-f",
                    T::FORMAT,
                    "-acodec",
                    T::CODEC,
                    "-ac",
                    &channels.to_string(),
                    "pipe:1",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            cmd
        };
        let sparse = window.and_then(|(start, duration)| {
            // Small windows can be validated in full before emitting anything.
            // Keep large exports streaming, including unbounded ranges.
            let rate = num(&stream?["sample_rate"])?;
            let bytes = ((duration * rate).round() as usize)
                .checked_mul(channels)?
                .checked_mul(4)?;
            let max_sparse_bytes = (16 * 1024 * 1024).max(channels.min(32) * 2 * 1024 * 1024);
            if start < 4. || !(1..=max_sparse_bytes).contains(&bytes) || !path.is_file() {
                return None;
            }
            let format_name = format?["format_name"].as_str()?;
            let regular = matches!(format_name, "mpegts" | "mxf")
                || (format_name.split(',').any(|n| n == "mov")
                    && crate::isobmff::shared_movie(path).is_some());
            let (_, format_start) = starts?;
            // Input -ss is relative to format start. Tagged Apple AAC uses
            // original packet timestamps for its output trim.
            let input = start
                - if gapless.is_some() || absolute {
                    format_start
                } else {
                    0.
                };
            (regular && input >= 4.).then_some((input - 3., bytes))
        });
        let retry = sparse.map(|(_, bytes)| (make_command(None), bytes));
        Self::start(
            make_command(sparse.map(|(seek, _)| seek)),
            channels,
            retry,
            late_by,
        )
    }

    fn start(
        mut cmd: Command,
        channels: usize,
        retry: Option<(Command, usize)>,
        late_by: f64,
    ) -> Result<Self, DecodeError> {
        let mut child = cmd.spawn().map_err(DecodeError::Io)?;
        let stdout = child.stdout.take().ok_or(DecodeError::UnsupportedOutput)?;
        Ok(Self {
            child,
            late_by,
            retry,
            stdout: Box::new(stdout),
            channels,
            leftover: Vec::new(),
            sample: std::marker::PhantomData,
        })
    }

    pub(crate) fn actual_start(&self, requested: f64) -> f64 {
        requested.max(0.) + self.late_by
    }

    /// Pump stdout through `consume` as interleaved native frames until EOF.
    /// Returns `true` when the child exited successfully.
    pub fn pump(
        &mut self,
        consume: &mut dyn FnMut(&[T]) -> Result<(), DecodeError>,
    ) -> Result<bool, DecodeError> {
        if let Some((fallback, expected)) = self.retry.take() {
            let frame_bytes = self.channels * 4;
            // One byte beyond the tolerance distinguishes EOF from a long
            // producer. Only wait once the entire accepted output was read.
            let read_limit = expected + frame_bytes + 1;
            let mut candidate = Vec::with_capacity(read_limit);
            let complete = self
                .stdout
                .by_ref()
                .take(read_limit as u64)
                .read_to_end(&mut candidate)
                .is_ok()
                && !candidate.is_empty()
                && candidate.len().is_multiple_of(frame_bytes)
                && candidate.len().abs_diff(expected) <= frame_bytes
                && self.child.wait().is_ok_and(|status| status.success());
            if complete {
                candidate.truncate(expected);
                self.stdout = Box::new(std::io::Cursor::new(candidate));
            } else {
                // EOF, a failed demuxer seek or insufficient preroll. No
                // consumer has seen the speculative bytes. Drop reaps the child.
                *self = Self::start(fallback, self.channels, None, self.late_by)?;
            }
        }
        let mut chunk = vec![0u8; 65536];
        let mut frames = Vec::<T>::with_capacity(16384);
        loop {
            let n = self.stdout.read(&mut chunk).map_err(DecodeError::Io)?;
            if n == 0 {
                break;
            }
            self.leftover.extend_from_slice(&chunk[..n]);
            let usable = complete_frame_bytes(self.leftover.len(), self.channels)?;
            frames.clear();
            frames.extend(
                self.leftover[..usable]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| T::decode(*b)),
            );
            self.leftover.drain(..usable);
            if !frames.is_empty() {
                debug_assert_eq!(frames.len() % self.channels, 0);
                consume(&frames)?;
            }
        }
        let status = self.child.wait().map_err(DecodeError::Io)?;
        if !self.leftover.is_empty() {
            return Err(DecodeError::InvalidPcm);
        }
        Ok(status.success())
    }
}

impl<T> Drop for PcmPipe<T> {
    fn drop(&mut self) {
        // Never leave a zombie transcoder behind (cancel path included).
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn complete_frame_bytes(bytes: usize, channels: usize) -> Result<usize, DecodeError> {
    let frame_bytes = channels
        .checked_mul(4)
        .filter(|&n| n > 0)
        .ok_or(DecodeError::InvalidPcm)?;
    Ok(bytes / frame_bytes * frame_bytes)
}

/// A window duration that reaches the end of any file.
pub(crate) const WHOLE_FILE: f64 = 1e9;

#[cfg(not(unix))]
pub(crate) fn fingerprint_tracks(
    _path: &Path,
    _sources: &[align_core::AudioAnalysisSource],
    _consume: crate::backend::TrackConsumer<'_>,
) -> Option<Result<(), DecodeError>> {
    None
}

#[cfg(unix)]
pub(crate) fn fingerprint_tracks(
    path: &Path,
    sources: &[align_core::AudioAnalysisSource],
    consume: crate::backend::TrackConsumer<'_>,
) -> Option<Result<(), DecodeError>> {
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    if !(2..=16).contains(&sources.len()) || !path.is_file() {
        return None;
    }
    let bin = ffmpeg_bin()?;
    let raw = probe_json(path).ok()?;
    let header: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let probe = parse_header(&header)?;
    if apple_gapless(path, &header).is_some() {
        return None;
    }
    let absolute = header["format"]["format_name"]
        .as_str()
        .is_some_and(|n| matches!(n, "mpegts" | "mxf"));
    let format_start = num(&header["format"]["start_time"]);
    let mut streams = Vec::with_capacity(sources.len());
    for source in sources {
        let stream = probe.audio_streams.get(source.stream_index())?;
        if !stream.sample_rate.is_finite()
            || stream.sample_rate <= 0.0
            || stream.channels == 0
            || stream.decoder_delay != 0.0
        {
            return None;
        }
        if absolute {
            let start = header["streams"]
                .as_array()?
                .iter()
                .filter(|s| s["codec_type"] == "audio")
                .nth(source.stream_index())
                .and_then(|s| num(&s["start_time"]))?;
            if start > format_start? {
                return None;
            }
        }
        streams.push((stream.sample_rate, stream.channels, *source));
    }

    Some((|| {
        let temp = tempfile::tempdir().map_err(DecodeError::Io)?;
        let mut paths = Vec::with_capacity(streams.len());
        for slot in 0..streams.len() {
            let fifo = temp.path().join(format!("s{slot}.pcm"));
            let name = std::ffi::CString::new(fifo.as_os_str().as_bytes())
                .map_err(|_| DecodeError::InvalidPcm)?;
            if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
                return Err(DecodeError::Io(std::io::Error::last_os_error()));
            }
            paths.push(fifo);
        }
        let mut cmd = command(&bin);
        cmd.args(["-v", "error", "-hide_banner"]);
        if absolute {
            cmd.arg("-copyts");
        }
        cmd.arg("-i").arg(path);
        for (slot, (_, channels, source)) in streams.iter().enumerate() {
            cmd.args(["-map", &format!("0:a:{}", source.stream_index()), "-vn"])
                .args([
                    "-f",
                    "f32le",
                    "-acodec",
                    "pcm_f32le",
                    "-ac",
                    &channels.to_string(),
                    "-y",
                ])
                .arg(&paths[slot]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(DecodeError::Io)?;
        let opened: Vec<AtomicBool> = (0..streams.len()).map(|_| AtomicBool::new(false)).collect();
        let finished: Vec<AtomicBool> =
            (0..streams.len()).map(|_| AtomicBool::new(false)).collect();
        let abort = AtomicBool::new(false);
        type StreamChunk = Result<(usize, Vec<f32>), DecodeError>;
        let (tx, rx) = mpsc::sync_channel::<StreamChunk>(128);
        struct FinishedGuard<'a>(&'a AtomicBool);
        impl Drop for FinishedGuard<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        struct FifoGuard<'a> {
            child: &'a mut std::process::Child,
            abort: &'a AtomicBool,
            opened: &'a [AtomicBool],
            finished: &'a [AtomicBool],
            paths: &'a [std::path::PathBuf],
            rx: Option<mpsc::Receiver<StreamChunk>>,
            reaped: bool,
        }
        impl FifoGuard<'_> {
            fn wake_unopened(&self) {
                for (slot, fifo) in self.paths.iter().enumerate() {
                    if !self.opened[slot].load(Ordering::Acquire) {
                        let _ = std::fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(fifo);
                    }
                }
            }
        }
        impl Drop for FifoGuard<'_> {
            fn drop(&mut self) {
                self.abort.store(true, Ordering::Release);
                let _ = self.child.kill();
                drop(self.rx.take());
                while self.finished.iter().any(|f| !f.load(Ordering::Acquire)) {
                    self.wake_unopened();
                    std::thread::sleep(Duration::from_millis(1));
                }
                if !self.reaped {
                    let _ = self.child.wait();
                }
            }
        }
        std::thread::scope(|scope| {
            for (slot, (rate, channels, source)) in streams.into_iter().enumerate() {
                let tx = tx.clone();
                let fifo = &paths[slot];
                let opened = &opened[slot];
                let finished = &finished[slot];
                let abort = &abort;
                scope.spawn(move || {
                    let _done = FinishedGuard(finished);
                    let read = || -> Result<(), DecodeError> {
                        if abort.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        let mut file = std::fs::File::open(fifo).map_err(DecodeError::Io)?;
                        opened.store(true, Ordering::Release);
                        if abort.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        let mut batch = Vec::with_capacity(8192);
                        let mut mono = crate::mono::MonoPipe::new(
                            rate,
                            8000.0,
                            channels,
                            source.selected_channel(),
                            source.mixes_channels(),
                            |samples: &[f32]| {
                                for sample in samples {
                                    batch.push(*sample);
                                    if batch.len() == 8192 {
                                        tx.send(Ok((slot, std::mem::take(&mut batch)))).map_err(
                                            |_| {
                                                DecodeError::Incomplete(
                                                    "fingerprint cancelled".into(),
                                                )
                                            },
                                        )?;
                                    }
                                }
                                Ok(())
                            },
                        )?;
                        let mut chunk = vec![0u8; 65536];
                        let mut leftover = Vec::new();
                        let mut frames = Vec::<f32>::with_capacity(16_384);
                        loop {
                            if abort.load(Ordering::Acquire) {
                                return Ok(());
                            }
                            let n = file.read(&mut chunk).map_err(DecodeError::Io)?;
                            if n == 0 {
                                break;
                            }
                            leftover.extend_from_slice(&chunk[..n]);
                            let usable = complete_frame_bytes(leftover.len(), channels)?;
                            frames.clear();
                            frames.extend(
                                leftover[..usable]
                                    .as_chunks::<4>()
                                    .0
                                    .iter()
                                    .map(|b| f32::from_le_bytes(*b)),
                            );
                            leftover.drain(..usable);
                            if !frames.is_empty() {
                                mono.push_interleaved(&frames)?;
                            }
                        }
                        if !leftover.is_empty() {
                            return Err(DecodeError::InvalidPcm);
                        }
                        mono.finish()?;
                        if !batch.is_empty() {
                            let _ = tx.send(Ok((slot, batch)));
                        }
                        Ok(())
                    };
                    if let Err(error) = read() {
                        let _ = tx.send(Err(error));
                    }
                });
            }
            drop(tx);
            let mut guard = FifoGuard {
                child: &mut child,
                abort: &abort,
                opened: &opened,
                finished: &finished,
                paths: &paths,
                rx: Some(rx),
                reaped: false,
            };
            let mut failure = None;
            let mut exited = false;
            loop {
                let message = guard
                    .rx
                    .as_ref()
                    .expect("receiver live in loop")
                    .recv_timeout(Duration::from_millis(10));
                match message {
                    Ok(Ok((slot, samples))) if failure.is_none() => {
                        if let Err(error) = consume(slot, &samples) {
                            failure = Some(error);
                        }
                    }
                    Ok(Err(error)) if failure.is_none() => failure = Some(error),
                    Ok(_) => {}
                    Err(RecvTimeoutError::Timeout) => {
                        if failure.is_none() {
                            if let Err(error) = consume(0, &[]) {
                                failure = Some(error);
                            }
                            exited |= guard.child.try_wait().ok().flatten().is_some();
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if failure.is_some() {
                    guard.abort.store(true, Ordering::Release);
                    let _ = guard.child.kill();
                }
                if failure.is_some() || exited {
                    guard.wake_unopened();
                }
            }
            let status = guard.child.wait().map_err(DecodeError::Io)?;
            guard.reaped = true;
            if let Some(error) = failure {
                return Err(error);
            }
            if !status.success() {
                return Err(DecodeError::Incomplete(format!(
                    "ffmpeg decode of {}",
                    path.display()
                )));
            }
            Ok(())
        })
    })())
}

/// Full-file fallback decode to 8 kHz mono (fingerprint path).
pub fn decode_mono_8k(
    path: &Path,
    stream_index: usize,
    channels: usize,
    explicit_channel: Option<usize>,
    mix_channels: bool,
    consume: &mut dyn FnMut(&[f32]) -> Result<(), DecodeError>,
) -> Result<(), DecodeError> {
    // Native rate unknown here — inspect first (header-only, cheap).
    let probe = inspect(path)?;
    let (sample_rate, delay) = probe
        .audio_streams
        .get(stream_index)
        .map_or((0.0, 0.0), |s| (s.sample_rate, s.decoder_delay));
    if sample_rate <= 0.0 {
        return Err(DecodeError::InvalidPcm);
    }
    let mut pipe = AudioPipe::presented(path, stream_index, None, channels, delay)?;
    let mut mono = crate::mono::MonoPipe::new(
        sample_rate,
        8000.0,
        channels,
        explicit_channel,
        mix_channels,
        consume,
    )?;
    if !pipe.pump(&mut |frames| mono.push_interleaved(frames))? {
        return Err(DecodeError::Incomplete(format!(
            "ffmpeg decode of {}",
            path.display()
        )));
    }
    mono.finish()
}

/// Window fallback decode to 16 kHz mono (refine path).
pub fn decode_window(
    path: &Path,
    start: f64,
    duration: f64,
    stream_index: usize,
    channels: usize,
    explicit_channel: Option<usize>,
    mix_channels: bool,
) -> Result<(f64, Vec<f32>), DecodeError> {
    let probe = inspect(path)?;
    let (sample_rate, delay) = probe
        .audio_streams
        .get(stream_index)
        .map_or((0.0, 0.0), |s| (s.sample_rate, s.decoder_delay));
    if sample_rate <= 0.0 {
        return Err(DecodeError::InvalidPcm);
    }
    let actual_start = start.max(0.0);
    let mut samples = Vec::new();
    let permit = WindowPermit::acquire();
    let mut pipe = AudioPipe::presented(
        path,
        stream_index,
        Some((actual_start, duration)),
        channels,
        delay,
    )?;
    let mut mono = crate::mono::MonoPipe::new(
        sample_rate,
        16_000.0,
        channels,
        explicit_channel,
        mix_channels,
        |s: &[f32]| {
            samples.extend_from_slice(s);
            Ok(())
        },
    )?;
    if !pipe.pump(&mut |frames| mono.push_interleaved(frames))? {
        return Err(DecodeError::Incomplete(format!(
            "ffmpeg window of {}",
            path.display()
        )));
    }
    drop(permit);
    mono.finish()?;
    Ok((pipe.actual_start(actual_start), samples))
}

/// Write stereo 48 kHz AC-3 in MPEG-TS, silent except for a 2 ms click at
/// `click` seconds. False (the test skips) without an AC-3 encoder.
#[cfg(test)]
pub(crate) fn write_ac3_transport_stream(path: &Path, click: f64, seconds: f64) -> bool {
    let Some(ffmpeg) = test_ffmpeg() else {
        return false;
    };
    let source = format!(
        "aevalsrc='if(between(t,{click},{}),0.9,0)':s=48000:d={seconds}",
        click + 0.002
    );
    let ok = command(&ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
        .args(["-ac", "2", "-c:a", "ac3", "-b:a", "448k", "-f", "mpegts"])
        .arg(path)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIP: no AC-3 encoder");
    }
    ok
}

/// Index of the first sample of a `write_ac3_transport_stream` click.
#[cfg(test)]
pub(crate) fn click_at(samples: &[f32]) -> usize {
    samples.iter().position(|s| s.abs() > 0.3).unwrap()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn multi_stream_mxf_fingerprints_match_individual_decodes() {
        use align_core::AudioAnalysisSource;
        let (Some(ffmpeg), Some(_)) = (super::test_ffmpeg(), super::test_ffprobe()) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("two.mxf");
        let status = crate::process::command(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=25",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args(["-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000"])
            .args(["-t", "1", "-map", "0:v", "-map", "1:a", "-map", "2:a"])
            .args(["-c:v", "mpeg2video", "-c:a", "pcm_s16le"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success(), "could not generate MXF fixture");
        let sources = [
            AudioAnalysisSource::Stream {
                index: 0,
                channel: None,
            },
            AudioAnalysisSource::Stream {
                index: 1,
                channel: None,
            },
        ];
        let mut actual = [Vec::new(), Vec::new()];
        super::fingerprint_tracks(&clip, &sources, &mut |slot, samples| {
            actual[slot].extend_from_slice(samples);
            Ok(())
        })
        .expect("multi-stream path declined")
        .unwrap();
        for (slot, actual_samples) in actual.iter().enumerate() {
            let mut expected = Vec::new();
            super::decode_mono_8k(&clip, slot, 1, None, false, &mut |samples| {
                expected.extend_from_slice(samples);
                Ok(())
            })
            .unwrap();
            assert_eq!(
                actual_samples
                    .iter()
                    .map(|s| s.to_bits())
                    .collect::<Vec<_>>(),
                expected.iter().map(|s| s.to_bits()).collect::<Vec<_>>()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn panicking_consumer_in_multi_stream_fingerprint_unwinds_cleanly() {
        use align_core::AudioAnalysisSource;
        let (Some(ffmpeg), Some(_)) = (super::test_ffmpeg(), super::test_ffprobe()) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("panic.mxf");
        let status = crate::process::command(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=25",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args(["-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000"])
            .args(["-t", "5", "-map", "0:v", "-map", "1:a", "-map", "2:a"])
            .args(["-c:v", "mpeg2video", "-c:a", "pcm_s16le"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success(), "could not generate MXF fixture");
        let sources = [
            AudioAnalysisSource::Stream {
                index: 0,
                channel: None,
            },
            AudioAnalysisSource::Stream {
                index: 1,
                channel: None,
            },
        ];
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = super::fingerprint_tracks(&clip, &sources, &mut |_, samples| {
                    if !samples.is_empty() {
                        panic!("consumer boom");
                    }
                    Ok(())
                });
            }));
            let _ = tx.send(outcome.is_err());
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(true),
            "fingerprint_tracks hung on consumer panic"
        );
        handle.join().unwrap();
    }

    /// AC-3 decodes 256 samples late, and MPEG-TS records it nowhere (MP4
    /// and MOV use an edit list, which FFmpeg applies). AVCHD audio must sit
    /// where AVFoundation places it: on its timeline, not 5.3 ms early.
    #[test]
    fn ac3_in_transport_streams_starts_on_time() {
        use crate::backend::MediaBackend;
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("00001.MTS");
        if !write_ac3_transport_stream(&clip, 1.5, 4.0) {
            return;
        }
        let backend = crate::portable::PortableBackend;
        for start in [0.0, 0.7] {
            let mut left = Vec::new();
            let actual = backend
                .decode_native(&clip, 0, Some((start, None)), &mut |block| {
                    left.extend_from_slice(&block.frames[0]);
                    Ok(())
                })
                .unwrap();
            let at = click_at(&left) + (actual * 48_000.0).round() as usize;
            assert!(at.abs_diff(72_000) <= 2, "from {start} s: click at {at}");
        }
        let (window_start, window) = backend
            .decode_window_16k(&clip, 1.0, 1.0, align_core::AudioAnalysisSource::default())
            .unwrap();
        let at = window_start * 1000.0 + click_at(&window) as f64 / 16.0;
        assert!((at - 1500.0).abs() < 0.3, "window click at {at} ms");
    }

    #[test]
    fn delayed_transport_stream_reports_first_pcm_time_and_seeks_late_click() {
        use crate::backend::MediaBackend;
        let Some(ffmpeg) = test_ffmpeg() else { return };
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("two.mts");
        assert!(
            command(ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=48000:cl=mono:d=22",
                    "-itsoffset",
                    "2",
                    "-f",
                    "lavfi",
                    "-i",
                    "aevalsrc='if(between(t,16.5,16.502),0.85,0)':s=48000:d=18",
                    "-map",
                    "0:a",
                    "-map",
                    "1:a",
                    "-c:a",
                    "ac3",
                    "-f",
                    "mpegts"
                ])
                .arg(&clip)
                .status()
                .unwrap()
                .success()
        );
        let backend = crate::portable::PortableBackend;
        for (start, length) in [(0., 20.), (18., 1.)] {
            let mut samples = Vec::new();
            let actual = backend
                .decode_native(&clip, 1, Some((start, Some(length))), &mut |block| {
                    samples.extend_from_slice(&block.frames[0]);
                    Ok(())
                })
                .unwrap();
            let click = (actual * 48000.).round() as usize + click_at(&samples);
            assert!(
                click.abs_diff(888000) <= 2,
                "from {actual}: click at {click}"
            );
        }
    }

    #[test]
    fn sparse_pcm_mxf_window_and_short_eof_match_continuous_i32() {
        let Some(ffmpeg) = test_ffmpeg() else { return };
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("pcm.mxf");
        assert!(
            command(ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "anoisesrc=duration=10:sample_rate=48000:seed=73",
                    "-ac",
                    "1",
                    "-c:a",
                    "pcm_s24le",
                    "-f",
                    "mxf_opatom"
                ])
                .arg(&clip)
                .status()
                .unwrap()
                .success()
        );
        let decode = |window| {
            let mut output = Vec::new();
            let mut pipe = AudioPipeI32::spawn(&clip, 0, window, 1).unwrap();
            assert!(
                pipe.pump(&mut |samples| {
                    output.extend_from_slice(samples);
                    Ok(())
                })
                .unwrap()
            );
            output
        };
        let reference = decode(None);
        for (start, length) in [(8., 0.25), (9.75, 1.)] {
            let first = (start * 48000.) as usize;
            let end = (first + (length * 48000.) as usize).min(reference.len());
            assert_eq!(decode(Some((start, length))), reference[first..end]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn sparse_pipe_accepts_one_whole_frame_of_rounding_before_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let seek = dir.path().join("seek.pcm");
        let full = dir.path().join("full.pcm");
        let channels = 4;
        let frame_bytes = channels * 4;
        let samples: Vec<i32> = (1..=12).collect();
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let fallback = [99_i32; 8];
        std::fs::write(&full, 99_i32.to_le_bytes().repeat(fallback.len())).unwrap();

        // The second producer has distinguishable PCM so a fallback, or
        // delivery of any unvalidated prefix, is observable at the callback.
        let cat = |path: &Path| {
            let mut cmd = Command::new("cat");
            cmd.arg(path).stdout(Stdio::piped()).stderr(Stdio::null());
            cmd
        };
        for (wanted, received, success, expected) in [
            (2, frame_bytes, true, &samples[..4]),
            (2, 2 * frame_bytes, true, &samples[..8]),
            (2, 3 * frame_bytes, true, &samples[..8]),
            (1, 0, true, &fallback[..]),
            (3, frame_bytes, true, &fallback[..]),
            (2, frame_bytes + 4, true, &fallback[..]),
            (2, 3 * frame_bytes + 1, true, &fallback[..]),
            (2, 1 << 20, true, &fallback[..]),
            (2, 2 * frame_bytes, false, &fallback[..]),
        ] {
            let mut input = bytes.clone();
            input.resize(received, 0);
            std::fs::write(&seek, input).unwrap();
            let mut candidate = cat(&seek);
            if !success {
                candidate.arg(dir.path().join("missing"));
            }
            let mut pipe = AudioPipeI32::start(
                candidate,
                channels,
                Some((cat(&full), wanted * frame_bytes)),
                0.,
            )
            .unwrap();
            let mut got = Vec::new();
            assert!(
                pipe.pump(&mut |block| {
                    got.extend_from_slice(block);
                    Ok(())
                })
                .unwrap()
            );
            assert_eq!(
                got, expected,
                "wanted {wanted} frames, received {received} bytes, success {success}"
            );
        }
    }

    #[test]
    fn pipe_fragments_preserve_complete_multichannel_frames() {
        for channels in [1, 2, 3, 6, 8] {
            let original: Vec<u8> = (0..channels * 4 * 37).map(|n| n as u8).collect();
            for chunk_size in [1, 3, 4, 7, 13, 64, 257] {
                let mut pending = Vec::new();
                let mut reconstructed = Vec::new();
                for chunk in original.chunks(chunk_size) {
                    pending.extend_from_slice(chunk);
                    let usable = super::complete_frame_bytes(pending.len(), channels).unwrap();
                    assert_eq!(usable % (channels * 4), 0);
                    reconstructed.extend(pending.drain(..usable));
                }
                assert!(pending.is_empty());
                assert_eq!(reconstructed, original);
            }
        }
        assert!(super::complete_frame_bytes(4, 0).is_err());
    }

    #[test]
    fn executable_lookup_uses_platform_suffix() {
        let directory =
            std::env::temp_dir().join(format!("align-bin-lookup-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let name = if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        };
        let binary = directory.join(name);
        std::fs::write(&binary, b"fixture").unwrap();
        assert_eq!(
            super::find_in_directory(&directory, "ffprobe"),
            Some(binary)
        );
        assert!(super::find_in_directory(&directory, "missing").is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn packet_timing_sorts_b_frames_but_detects_presentation_gaps() {
        use align_core::VideoFrameRateMode;
        // Actual first packets of the user's CFR MP4, in decode order.
        let pts = [
            0.08, 0.0, 0.04, 0.20, 0.12, 0.16, 0.32, 0.24, 0.28, 0.44, 0.36, 0.40,
        ];
        let mut constant = super::PacketTiming::default();
        let mut gap = super::PacketTiming::default();
        let mut durations = super::PacketTiming::default();
        for p in pts {
            constant.observe(p, 0.04);
            gap.observe(if p >= 0.24 { p + 0.04 } else { p }, 0.04);
            durations.observe(p, if p == 0.24 { 0.08 } else { 0.04 });
        }
        assert_eq!(constant.mode(), VideoFrameRateMode::Constant);
        assert_eq!(gap.mode(), VideoFrameRateMode::Variable);
        assert_eq!(durations.mode(), VideoFrameRateMode::Variable);
        let mut missing = super::PacketTiming::default();
        missing.observe(f64::NAN, f64::NAN);
        assert_eq!(missing.mode(), VideoFrameRateMode::Unknown);
    }

    use super::*;

    const SAMPLE: &[u8] = br#"{
        "streams": [
            {"index": 0, "codec_type": "video", "disposition": {"attached_pic": 0}},
            {"index": 1, "codec_type": "audio", "sample_rate": "48000", "channels": 2},
            {"index": 2, "codec_type": "audio", "sample_rate": 44100, "channels": 6}
        ],
        "format": {"duration": "123.456"}
    }"#;

    /// A file's header is read once while the file stays the same, and read
    /// again once it changes.
    #[test]
    fn headers_are_read_again_only_once_a_file_changes() {
        if test_ffprobe().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.wav");
        let write = |rate: u32| {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: rate,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(&path, spec).unwrap();
            for _ in 0..rate / 10 {
                writer.write_sample(0i16).unwrap();
            }
            writer.finalize().unwrap();
        };
        write(48_000);
        assert_eq!(
            inspect(&path).unwrap().audio_streams[0].sample_rate,
            48_000.0
        );
        let cached = PROBED.lock().unwrap().get(&path).cloned();
        assert!(cached.is_some());
        assert_eq!(
            inspect(&path).unwrap().audio_streams[0].sample_rate,
            48_000.0
        );
        assert_eq!(PROBED.lock().unwrap().get(&path).cloned(), cached);
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(44_100);
        assert_eq!(
            inspect(&path).unwrap().audio_streams[0].sample_rate,
            44_100.0
        );
    }

    #[test]
    fn parses_ffprobe_json() {
        let r = parse_ffprobe_json(SAMPLE).expect("parse");
        assert!((r.duration_seconds - 123.456).abs() < 1e-9);
        assert!(r.has_video);
        assert_eq!(r.audio_streams.len(), 2);
        assert_eq!(r.audio_streams[0].sample_rate, 48000.0);
        assert_eq!(r.audio_streams[1].channels, 6);
    }

    #[test]
    fn timecode_tag_uses_true_rate_and_validates_df() {
        // 29.97 DF: true 1001/30000 rate, drop-compensated elapsed count.
        let json = br#"{"streams": [{"codec_type": "video", "width": 1920,
            "height": 1080, "avg_frame_rate": "30000/1001",
            "tags": {"timecode": "01:00:00;00"}}]}"#;
        let header = parse_video_stream(json).expect("header");
        assert!((header.avg_fps.unwrap() - 29.97).abs() < 0.01);
        let tc = timecode_from_header(&header).expect("tc");
        assert_eq!(tc.text, "01:00:00;00");
        assert!(tc.drop_frame);
        assert_eq!(tc.frame_number, 107_892);
        assert_eq!(tc.frame_duration, align_core::MediaTime::new(1001, 30_000));
        // Skipped DF label at a non-10th minute: forbidden, never guessed.
        let bad = br#"{"streams": [{"codec_type": "video", "width": 1920,
            "height": 1080, "avg_frame_rate": "30000/1001",
            "tags": {"timecode": "00:01:00;00"}}]}"#;
        assert!(timecode_from_header(&parse_video_stream(bad).expect("header")).is_none());
        // 59.94 DF anchor.
        let h59 = br#"{"streams": [{"codec_type": "video", "width": 1920,
            "height": 1080, "avg_frame_rate": "60000/1001",
            "tags": {"timecode": "01:00:00;00"}}]}"#;
        let tc59 = timecode_from_header(&parse_video_stream(h59).expect("header")).expect("tc");
        assert_eq!(tc59.frame_number, 216_000 - 216);
        assert_eq!(
            tc59.frame_duration,
            align_core::MediaTime::new(1001, 60_000)
        );
        // 25 fps NDF stays exact at 1/25.
        let ndf = br#"{"streams": [{"codec_type": "video", "width": 1280,
            "height": 720, "avg_frame_rate": "25/1",
            "disposition": {"attached_pic": 0},
            "tags": {"timecode": "01:02:03:04"}}]}"#;
        let tc25 = timecode_from_header(&parse_video_stream(ndf).expect("header")).expect("tc");
        assert!(!tc25.drop_frame);
        assert_eq!(tc25.frame_number, (62 * 60 + 3) * 25 + 4);
        // Unknown rate: no timecode rather than a guessed one.
        let norate = br#"{"streams": [{"codec_type": "video", "width": 1280,
            "height": 720, "avg_frame_rate": "0/0",
            "tags": {"timecode": "01:02:03:04"}}]}"#;
        assert!(timecode_from_header(&parse_video_stream(norate).expect("header")).is_none());
    }

    #[test]
    fn audio_end_is_declared_only_for_a_track_that_ends_early() {
        let json = br#"{"streams": [
            {"codec_type": "video", "disposition": {}},
            {"codec_type": "audio", "sample_rate": "48000", "channels": 2,
             "start_time": "1.400000", "duration": "8.000000"},
            {"codec_type": "audio", "sample_rate": "48000", "channels": 2,
             "start_time": "1.400000", "duration": "9.980000"},
            {"codec_type": "audio", "sample_rate": "48000", "channels": 2}],
            "format": {"start_time": "1.400000", "duration": "10.000000"}}"#;
        let ends: Vec<_> = parse_ffprobe_json(json)
            .expect("parse")
            .audio_streams
            .iter()
            .map(|stream| stream.end_seconds)
            .collect();
        assert_eq!(ends, [Some(8.0), None, None]);
    }

    #[test]
    fn attached_pic_is_not_video() {
        let json = br#"{"streams": [
            {"codec_type": "video", "disposition": {"attached_pic": 1}},
            {"codec_type": "audio", "sample_rate": "44100", "channels": 2}],
            "format": {"duration": "10.0"}}"#;
        let r = parse_ffprobe_json(json).expect("parse");
        assert!(!r.has_video);
    }

    #[test]
    fn rejects_missing_media_or_duration() {
        let no_media = br#"{"streams": [{"codec_type": "video", "disposition": {"attached_pic": 1}}], "format": {"duration": "5"}}"#;
        assert!(parse_ffprobe_json(no_media).is_none());
        let no_dur = br#"{"streams": [{"codec_type": "audio", "sample_rate": "48000", "channels": 1}], "format": {}}"#;
        assert!(parse_ffprobe_json(no_dur).is_none());
    }

    #[test]
    fn ffmpeg_pipe_roundtrips_wav() {
        if crate::ff::test_ffmpeg().is_none() {
            eprintln!("SKIP: no ffmpeg binary");
            return;
        }
        let dir = std::env::temp_dir().join(format!("align-ff-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("tone.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for i in 0..8000 {
            w.write_sample((2.0 * std::f32::consts::PI * 440.0 * i as f32 / 8000.0).sin())
                .unwrap();
        }
        w.finalize().unwrap();

        // Native rate equals target: pipe → mono passthrough must be exact.
        let mut got = Vec::new();
        let mut pipe = AudioPipe::spawn(&wav, 0, None, 1).expect("spawn");
        assert!(
            pipe.pump(&mut |f| {
                got.extend_from_slice(f);
                Ok(())
            })
            .expect("pump")
        );
        assert_eq!(got.len(), 8000);
        let peak = got.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
        assert!((peak - 1.0).abs() < 0.01, "peak={peak}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// MXF stores its start timecode with the material package, which
    /// ffprobe reports in the format tags rather than on the video stream.
    #[test]
    fn mxf_timecode_comes_from_the_format_tags() {
        let (Some(ffmpeg), Some(_)) = (crate::ff::test_ffmpeg(), crate::ff::test_ffprobe()) else {
            return;
        };
        let lists = |kind: &str| {
            command(&ffmpeg)
                .args(["-hide_banner", kind])
                .output()
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                .unwrap_or_default()
        };
        if !lists("-muxers").contains(" mxf ") || !lists("-encoders").contains(" mpeg2video ") {
            eprintln!("SKIP: FFmpeg without MXF or MPEG-2 support");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("A001C001.MXF");
        let ok = command(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=320x240:rate=25")
            .args(["-f", "lavfi", "-i", "sine=r=48000", "-t", "1"])
            .args(["-c:v", "mpeg2video", "-c:a", "pcm_s16le"])
            .args(["-timecode", "10:20:30:12"])
            .arg(&clip)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "FFmpeg could not write the MXF fixture");
        let video = inspect_full(&clip).unwrap().video.expect("video probe");
        let timecode = video.source_timecode.expect("container timecode");
        assert_eq!(timecode.text, "10:20:30:12");
        assert_eq!(
            video.frame_duration,
            Some(align_core::MediaTime::new(1, 25))
        );
    }
}
