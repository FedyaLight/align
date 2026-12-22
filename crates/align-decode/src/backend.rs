//! Media inspection and audio-decoding backends.
//!
//! macOS defaults to AVFoundation; other platforms use the portable backend.
//! `ALIGN_BACKEND=portable` selects portable decoding on macOS. Matching,
//! resampling, and timeline assembly are shared across backends.
//!
//! The interface returns audio samples and timing metadata. Video frames are
//! not decoded for synchronization.

use align_core::{AudioAnalysisSource, MediaTime, SourceTimecode, VideoFrameRateMode};
use std::path::Path;

use crate::DecodeError;

// Decode methods return audio only (8 kHz analysis stream, 16 kHz
// refinement windows); probes inspect video timing metadata without
// decoding picture frames. Full files are never resident: a 3-hour take
// streams through the same bounded blocks as a 10-second clip.

// ------------------------------------------------------------ selection

/// Which media engine to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// Symphonia + FFmpeg sidecar + rubato. Everywhere.
    Portable,
    /// AVFoundation + AVAudioConverter via objc2. macOS only.
    AppleNative,
}

impl BackendKind {
    /// Cache namespace. Bumped independently per engine so an Apple-decoded
    /// fingerprint never collides with a portable-decoded one (converter
    /// numerics differ in the last ulp; peak picking is robust but the cache
    /// must not assume it).
    pub fn cache_tag(&self) -> &'static str {
        match self {
            BackendKind::Portable => "portable4",
            BackendKind::AppleNative => "apple3",
        }
    }
}

/// Pure parser behind [`default_backend_kind`], kept separate so it is
/// unit-testable without touching process-global env vars.
pub fn kind_from_override(value: &str) -> Option<BackendKind> {
    match value.trim().to_lowercase().as_str() {
        "" | "auto" | "native" => None,
        "portable" | "pure-rust" | "pure_rust" => Some(BackendKind::Portable),
        "apple" | "apple-native" | "native-apple" => Some(BackendKind::AppleNative),
        _ => None,
    }
}

pub fn default_backend_kind() -> BackendKind {
    if cfg!(target_os = "macos") {
        let forced = std::env::var("ALIGN_BACKEND")
            .ok()
            .and_then(|v| kind_from_override(&v));
        match forced {
            Some(kind) => kind,
            None => BackendKind::AppleNative,
        }
    } else {
        BackendKind::Portable
    }
}

// ------------------------------------------------------------ traits

/// Minimal probe: enough to build `align_core::Clip` (duration, audio
/// layouts, video presence). Timecode/Sony/BWF enrichment stays shared.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioStreamProbe {
    pub sample_rate: f64,
    pub channels: usize,
    pub bit_depth: Option<u32>,
    pub is_float: Option<bool>,
    /// Seconds of decoder output before the stream's audio starts, which the
    /// FFmpeg tier trims. Nonzero only for AC-3 and E-AC-3 in MPEG-TS
    /// (AVCHD): their 256-sample codec delay is recorded nowhere, and
    /// AVFoundation trims it, so both engines place the audio alike.
    pub decoder_delay: f64,
    /// Declared end of presented audio on the file's timeline, when known.
    /// A video container can continue after its audio track has ended.
    pub end_seconds: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProbeReport {
    pub duration_seconds: f64,
    pub audio_streams: Vec<AudioStreamProbe>,
    pub has_video: bool,
    /// Present when the backend could read video timing without decoding
    /// frames (ffprobe packet walk / AVSampleCursor walk).
    pub video: Option<VideoProbe>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoProbe {
    pub width: u32,
    pub height: u32,
    pub frame_duration: Option<MediaTime>,
    pub mode: VideoFrameRateMode,
    pub source_timecode: Option<SourceTimecode>,
}

/// Window decoder owned by one refinement pass. Dropping it releases idle readers.
pub type WindowDecoder<'a> = Box<
    dyn Fn(&Path, f64, f64, AudioAnalysisSource) -> Result<(f64, Vec<f32>), DecodeError>
        + Send
        + Sync
        + 'a,
>;

pub type TrackConsumer<'a> = &'a mut dyn FnMut(usize, &[f32]) -> Result<(), DecodeError>;

/// Inspection and a lazy opening-window reader. Both live on the inspecting
/// worker so a native asset and its track enumeration can be reused for LTC.
pub type OpeningAudio<'a> = dyn FnMut(usize, &mut dyn FnMut(NativeBlock) -> Result<(), DecodeError>) -> Result<(), DecodeError>
    + 'a;
pub struct Inspection<'a> {
    pub report: ProbeReport,
    pub opening_audio: Box<OpeningAudio<'a>>,
}

type PreparedDecode = Box<
    dyn Fn(
            AudioAnalysisSource,
            &mut dyn FnMut(&[f32]) -> Result<(), DecodeError>,
        ) -> Result<(), DecodeError>
        + Send,
>;

/// Inspected assets retained until this sync reaches fingerprinting. Native
/// readers are created on demand, never parked between phases.
#[derive(Default)]
pub struct PreparedAudio(
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, (String, PreparedDecode)>>,
);

impl PreparedAudio {
    #[cfg(target_os = "macos")]
    pub(crate) fn remember(&self, path: &Path, revision: String, decode: PreparedDecode) {
        let mut entries = self.0.lock().unwrap();
        if entries.len() < 32 {
            entries.insert(path.to_owned(), (revision, decode));
        }
    }
    pub(crate) fn take(&self, path: &Path) -> Option<PreparedDecode> {
        let (revision, decode) = self.0.lock().unwrap().remove(path)?;
        (align_core::cache::media_revision(path).ok()? == revision).then_some(decode)
    }
}

/// The single seam between shared algorithms and OS media stacks.
/// Both backends must honor the same contracts:
/// 8 kHz mono stream / 16 kHz windows, adaptive-mono hysteresis 0.9,
/// cooperative cancellation via the caller's `consume` returning Err.
pub trait MediaBackend: Send + Sync {
    fn kind(&self) -> BackendKind;

    fn inspect(&self, path: &Path) -> Result<ProbeReport, DecodeError>;

    /// Inspect with the current pipeline's disk cache, if available.
    fn inspect_with_cache(
        &self,
        path: &Path,
        _cache: Option<&align_core::FingerprintCache>,
    ) -> Result<ProbeReport, DecodeError> {
        self.inspect(path)
    }

    /// Routes which may run outside the native/sidecar limit. None defers
    /// to the normal backend. Never start an external decoder here.
    fn local_inspection<'a>(&'a self, _path: &'a Path) -> Option<Inspection<'a>> {
        None
    }

    fn local_mono_8k(
        &self,
        _path: &Path,
        _source: AudioAnalysisSource,
        _consume: &mut dyn FnMut(&[f32]) -> Result<(), DecodeError>,
    ) -> Option<Result<(), DecodeError>> {
        None
    }

    fn inspect_for_import<'a>(
        &'a self,
        path: &'a Path,
        _prepared: Option<&'a PreparedAudio>,
        cache: Option<&align_core::FingerprintCache>,
    ) -> Result<Inspection<'a>, DecodeError> {
        Ok(Inspection {
            report: self.inspect_with_cache(path, cache)?,
            opening_audio: Box::new(move |index, consume| {
                self.decode_native(path, index, Some((0., Some(3.))), consume)
                    .map(|_| ())
            }),
        })
    }

    fn decode_mono_8k(
        &self,
        path: &Path,
        source: AudioAnalysisSource,
        consume: &mut dyn FnMut(&[f32]) -> Result<(), DecodeError>,
    ) -> Result<(), DecodeError>;

    /// Batched PCM variants in callback-slot order. Return None only before
    /// emitting anything. On error the caller discards the partial state.
    fn fingerprint_tracks(
        &self,
        _path: &Path,
        _sources: &[AudioAnalysisSource],
        _consume: crate::backend::TrackConsumer<'_>,
    ) -> Option<Result<(), DecodeError>> {
        None
    }

    fn decode_window_16k(
        &self,
        path: &Path,
        start_seconds: f64,
        duration_seconds: f64,
        source: AudioAnalysisSource,
    ) -> Result<(f64, Vec<f32>), DecodeError>;

    fn window_decoder(&self) -> WindowDecoder<'_> {
        Box::new(|path, start, duration, source| {
            self.decode_window_16k(path, start, duration, source)
        })
    }

    /// Full-rate discrete-channel streaming (render path): planar `f32`
    /// blocks at the source rate. `range`: optional (start, duration);
    /// callbacks begin at the nearest requested source sample, with seek lead
    /// discarded by the backend. Returns that selected stream time. Never
    /// loads whole files: blocks stream through the caller.
    fn decode_native(
        &self,
        path: &Path,
        stream_index: usize,
        range: Option<(f64, Option<f64>)>,
        consume: &mut dyn FnMut(NativeBlock) -> Result<(), DecodeError>,
    ) -> Result<f64, DecodeError>;

    /// Same, but 32-bit integer samples for bit-exact stems of 32-bit-int
    /// sources. Other formats convert through f32.
    fn decode_native_i32(
        &self,
        path: &Path,
        stream_index: usize,
        range: Option<(f64, Option<f64>)>,
        consume: &mut dyn FnMut(NativeBlockI32) -> Result<(), DecodeError>,
    ) -> Result<f64, DecodeError>;
}

/// One planar block of native-rate audio.
#[derive(Clone, Debug)]
pub struct NativeBlock {
    pub sample_rate: f64,
    pub channels: usize,
    /// Planar channels (`frames[ch][frame]`).
    pub frames: Vec<Vec<f32>>,
}

#[derive(Clone, Debug)]
pub struct NativeBlockI32 {
    pub sample_rate: f64,
    pub channels: usize,
    pub frames: Vec<Vec<i32>>,
}

// ------------------------------------------------------------ re-exports
// Concrete engines live in their own modules (`portable`, `apple`); the
// trait and selection stay here so `align-core` never names a backend.

// ------------------------------------------------------------ factory

/// Build a backend. Requesting AppleNative off macOS falls back to portable
/// with a warning (documented, never silent-panic).
pub fn create(kind: BackendKind) -> Box<dyn MediaBackend> {
    match kind {
        BackendKind::Portable => Box::new(crate::portable::PortableBackend),
        #[cfg(target_os = "macos")]
        BackendKind::AppleNative => Box::new(crate::apple::AppleNativeBackend),
        #[cfg(not(target_os = "macos"))]
        BackendKind::AppleNative => {
            eprintln!("warning: AppleNative backend requested off macOS; using portable");
            Box::new(crate::portable::PortableBackend)
        }
    }
}

/// Convenience: [`default_backend_kind`] + [`create`].
pub fn default_backend() -> Box<dyn MediaBackend> {
    create(default_backend_kind())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_parser() {
        assert_eq!(kind_from_override(""), None);
        assert_eq!(kind_from_override("auto"), None);
        assert_eq!(kind_from_override("native"), None);
        assert_eq!(kind_from_override("portable"), Some(BackendKind::Portable));
        assert_eq!(kind_from_override("pure-rust"), Some(BackendKind::Portable));
        assert_eq!(kind_from_override("PURE_RUST"), Some(BackendKind::Portable));
        assert_eq!(kind_from_override("apple"), Some(BackendKind::AppleNative));
        assert_eq!(kind_from_override("bogus"), None);
    }

    #[test]
    fn cache_tags_differ_per_engine() {
        assert_ne!(
            BackendKind::Portable.cache_tag(),
            BackendKind::AppleNative.cache_tag()
        );
    }

    #[test]
    fn factory_matches_kind() {
        assert_eq!(create(BackendKind::Portable).kind(), BackendKind::Portable);
        // On macOS returns AppleNative, elsewhere falls back to portable.
        let native = create(BackendKind::AppleNative);
        if cfg!(target_os = "macos") {
            assert_eq!(native.kind(), BackendKind::AppleNative);
        } else {
            assert_eq!(native.kind(), BackendKind::Portable);
        }
    }
}
