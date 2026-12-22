//! Persistent fingerprint and video-timing cache.
//!
//! Fingerprint keys include the cache version, backend, analysis variant,
//! normalized media path, metadata, and samples from the first and last MiB.
//! Video-timing entries also identify the probe executable. Entries use
//! versioned bincode payloads and atomic writes in the OS cache directory.

use crate::fingerprint::Fingerprint;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const CACHE_VERSION: u32 = 6;
pub const CACHE_MAX_AGE_DAYS: u64 = 7;
const LEGACY_CACHE_VERSION: u32 = 5;
const HEAD_TAIL_BYTES: u64 = 1_048_576;

#[derive(Serialize, Deserialize)]
struct Payload {
    version: u32,
    backend_tag: String,
    media_path: PathBuf,
    fingerprints: Vec<Fingerprint>,
}

#[derive(Serialize)]
struct PayloadRef<'a> {
    version: u32,
    backend_tag: &'a str,
    media_path: &'a Path,
    fingerprints: &'a [Fingerprint],
}

/// The fields bincode writes before a payload's fingerprints, so a cleanup
/// that only needs the media path does not read or decode the rest.
#[derive(Deserialize)]
struct PayloadHeader {
    version: u32,
    _backend_tag: String,
    media_path: PathBuf,
}

/// The media path of a timing or LTC entry, without the rest of it.
#[derive(Deserialize)]
struct MediaPathOnly {
    media_path: PathBuf,
}

/// Restarts an entry's retention period when it is used. Retention counts
/// from the last use, so media worked on every day stays cached.
pub fn touch(path: &Path) {
    let _ = std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()));
}

/// The media an entry file belongs to, read from its first bytes.
fn entry_media_path(path: &Path) -> Option<PathBuf> {
    use std::io::Read;
    let file = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    match path.extension().and_then(|value| value.to_str()) {
        Some("timing" | "ltc") => serde_json::from_reader::<_, MediaPathOnly>(file)
            .ok()
            .map(|entry| entry.media_path),
        // Payload headers are a few hundred bytes; the limit bounds a
        // damaged length prefix.
        _ => bincode::deserialize_from::<_, PayloadHeader>(file.take(1 << 16))
            .ok()
            .filter(|header| header.version == CACHE_VERSION)
            .map(|header| header.media_path),
    }
}

#[derive(Serialize, Deserialize)]
struct TimingPayload {
    media_path: PathBuf,
    timing: crate::VideoTimingInspection,
}

#[derive(Serialize, Deserialize)]
struct LtcPayload {
    media_path: PathBuf,
    detection: Option<(usize, crate::SourceTimecode)>,
}

/// The same bytes and metadata used by the on-disk v5 and v6 formats.
/// Keep these only for the duration of one clip's fingerprint pass.
#[derive(PartialEq)]
pub struct MediaSample {
    revision: Option<String>,
    path: PathBuf,
    size: u64,
    mtime: f64,
    bytes: Vec<u8>,
}

impl MediaSample {
    pub fn read(media: &Path) -> std::io::Result<Self> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(media)?;
        let meta = file.metadata()?;
        let revision = file_revision(&file, &meta).ok();
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_secs_f64());
        let head = size.min(HEAD_TAIL_BYTES) as usize;
        let tail = if size > HEAD_TAIL_BYTES {
            HEAD_TAIL_BYTES as usize
        } else {
            0
        };
        let mut bytes = vec![0; head + tail];
        file.read_exact(&mut bytes[..head])?;
        if tail > 0 {
            let overlap = (head + tail).saturating_sub(usize::try_from(size).unwrap_or(usize::MAX));
            if overlap > 0 {
                // Preserve the overlapping bytes in the v5/v6 hash input.
                bytes.copy_within(head - overlap..head, head);
            } else {
                file.seek(SeekFrom::End(-(tail as i64)))?;
            }
            file.read_exact(&mut bytes[head + overlap..])?;
        }
        Ok(Self {
            revision,
            path: normalized_path(media),
            size,
            mtime,
            bytes,
        })
    }
    fn is_current(&self) -> bool {
        match &self.revision {
            Some(revision) => media_revision(&self.path).as_ref().ok() == Some(revision),
            // Some filesystems do not expose a change time. Keep v5/v6
            // caching available and recheck the sampled identity before writing.
            None => Self::read(&self.path).is_ok_and(|sample| sample == *self),
        }
    }
}

pub struct FingerprintEntry<'a> {
    cache: &'a FingerprintCache,
    sample: &'a MediaSample,
    path: PathBuf,
    variant: &'a str,
    /// The v5 key hashes the sampled bytes again; compute it at most once.
    legacy_path: std::cell::OnceCell<PathBuf>,
}

/// v5 omitted the media path but its fingerprints remain valid. Keep this
/// reader so an upgrade does not re-analyse hours-long recordings.
#[derive(Serialize, Deserialize)]
struct LegacyPayload {
    version: u32,
    backend_tag: String,
    fingerprints: Vec<Fingerprint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheSettings {
    pub enabled: bool,
    /// `None` keeps cached analysis until the user clears it.
    pub retention_days: Option<u64>,
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: Some(CACHE_MAX_AGE_DAYS),
        }
    }
}

impl CacheSettings {
    pub fn load() -> Self {
        Self::load_from(&settings_file())
    }

    pub fn save(self) -> std::io::Result<()> {
        self.save_to(&settings_file())
    }

    pub fn load_from(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save_to(self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        crate::staged::write(path, &serde_json::to_vec_pretty(&self)?)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheStatistics {
    pub file_count: usize,
    pub total_bytes: u64,
}

pub struct FingerprintCache {
    dir: PathBuf,
    /// Namespaces entries per media engine (`portable1`, `apple1`, …).
    /// Decode converters differ in the last ulp across engines, so entries
    /// must never be shared between them even though peak picking is robust.
    backend_tag: String,
}

impl FingerprintCache {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self::with_backend(dir, "portable1")
    }

    pub fn with_backend(dir: Option<PathBuf>, backend_tag: &str) -> Self {
        let dir = dir.unwrap_or_else(default_dir);
        Self {
            dir,
            backend_tag: backend_tag.to_string(),
        }
    }

    /// Keep unaffected generations readable when a decoder changes for one codec.
    pub fn decoder_variant(&self, variant: &str) -> Self {
        self.for_backend(format!("{}:{variant}", self.backend_tag))
    }

    /// Use another analysis namespace in the same cache directory.
    pub fn for_backend(&self, backend_tag: impl Into<String>) -> Self {
        Self {
            dir: self.dir.clone(),
            backend_tag: backend_tag.into(),
        }
    }

    pub fn statistics(&self) -> CacheStatistics {
        let mut st = CacheStatistics::default();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return st;
        };
        for e in entries.flatten() {
            let p = e.path();
            if !matches!(
                p.extension().and_then(|s| s.to_str()),
                Some("bin" | "timing" | "ltc")
            ) {
                continue;
            }
            st.file_count += 1;
            st.total_bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            for ext in ["waveform", "flux1"] {
                st.total_bytes += std::fs::metadata(p.with_extension(ext)).map_or(0, |m| m.len());
            }
        }
        st
    }

    pub fn clear(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Remove all backend and analysis variants belonging to `media`.
    pub fn clear_media(&self, media: &[PathBuf]) -> CacheStatistics {
        let media: std::collections::HashSet<PathBuf> =
            media.iter().map(|path| normalized_path(path)).collect();
        let mut removed = CacheStatistics::default();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return removed;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !matches!(
                path.extension().and_then(|value| value.to_str()),
                Some("bin" | "timing" | "ltc")
            ) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Some(media_path) = entry_media_path(&path) else {
                continue;
            };
            if media.contains(&normalized_path(&media_path)) && std::fs::remove_file(path).is_ok() {
                removed.file_count += 1;
                removed.total_bytes += metadata.len();
                for ext in ["waveform", "flux1"] {
                    let sidecar = entry.path().with_extension(ext);
                    if let Ok(metadata) = std::fs::metadata(&sidecar)
                        && std::fs::remove_file(sidecar).is_ok()
                    {
                        removed.total_bytes += metadata.len();
                    }
                }
            }
        }
        removed
    }

    /// Remove entries unused for `max_age` without touching any other file
    /// in the cache directory. Loading an entry restarts its period. This is
    /// synchronous but runs only when a production pipeline is created,
    /// never on a timer.
    pub fn prune_older_than(&self, max_age: std::time::Duration) -> CacheStatistics {
        let mut removed = CacheStatistics::default();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return removed;
        };
        let now = std::time::SystemTime::now();
        for entry in entries.flatten() {
            let path = entry.path();
            if !matches!(
                path.extension().and_then(|value| value.to_str()),
                Some("bin" | "timing" | "ltc")
            ) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let expired = metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= max_age);
            if expired && std::fs::remove_file(path).is_ok() {
                removed.file_count += 1;
                removed.total_bytes += metadata.len();
                for ext in ["waveform", "flux1"] {
                    let sidecar = entry.path().with_extension(ext);
                    if let Ok(metadata) = std::fs::metadata(&sidecar)
                        && std::fs::remove_file(sidecar).is_ok()
                    {
                        removed.total_bytes += metadata.len();
                    }
                }
            }
        }
        removed
    }

    /// Packet timing shares cache clearing/retention with fingerprints.
    /// `decoder` includes the resolved ffprobe executable's identity.
    pub fn load_video_timing(
        &self,
        media: &Path,
        decoder: &str,
    ) -> Option<crate::VideoTimingInspection> {
        self.video_timing_entry(media, decoder)?.load()
    }

    pub fn save_video_timing(
        &self,
        media: &Path,
        decoder: &str,
        timing: crate::VideoTimingInspection,
    ) {
        if let Some(entry) = self.video_timing_entry(media, decoder) {
            entry.save(timing);
        }
    }

    pub fn video_timing_entry(&self, media: &Path, decoder: &str) -> Option<VideoTimingEntry> {
        let sample = MediaSample::read(media).ok()?;
        let revision = sample.revision.as_ref()?;
        let variant = format!("video-timing-v1:{decoder}:{revision}");
        let path = self
            .path_for_version(&sample, &variant, CACHE_VERSION)
            .with_extension("timing");
        Some(VideoTimingEntry {
            path,
            media_path: sample.path,
            revision: sample.revision?,
        })
    }

    pub fn entry<'a>(&'a self, sample: &'a MediaSample, variant: &'a str) -> FingerprintEntry<'a> {
        FingerprintEntry {
            cache: self,
            sample,
            variant,
            path: self.path_for_version(sample, variant, CACHE_VERSION),
            legacy_path: std::cell::OnceCell::new(),
        }
    }

    fn path_for_version(&self, sample: &MediaSample, variant: &str, version: u32) -> PathBuf {
        let MediaSample {
            path,
            size,
            mtime,
            bytes,
            ..
        } = sample;
        let mut hasher = blake3::Hasher::new();
        let prefix = if version == LEGACY_CACHE_VERSION {
            format!(
                "fingerprints-{version}\0{}\0{variant}\0{size}\0{mtime}",
                self.backend_tag
            )
        } else {
            format!(
                "fingerprints-{version}\0{}\0{variant}\0{}\0{size}\0{mtime}",
                self.backend_tag,
                path.to_string_lossy()
            )
        };
        hasher.update(prefix.as_bytes());
        hasher.update(bytes);
        self.dir.join(format!("{}.bin", hasher.finalize().to_hex()))
    }

    /// LTC is independent of fingerprint accuracy and channel selection.
    /// Unix change time also detects rewrites with a restored mtime.
    pub fn ltc_entry(&self, media: &Path) -> Option<LtcEntry> {
        let media_path = normalized_path(media);
        let revision = media_revision(&media_path).ok()?;
        let mut key = blake3::Hasher::new();
        key.update(b"ltc-v1\0");
        key.update(self.backend_tag.as_bytes());
        key.update(&[0]);
        key.update(media_path.as_os_str().as_encoded_bytes());
        key.update(&[0]);
        key.update(revision.as_bytes());
        Some(LtcEntry {
            path: self.dir.join(format!("{}.ltc", key.finalize())),
            media_path,
            revision,
        })
    }
}

pub struct VideoTimingEntry {
    path: PathBuf,
    media_path: PathBuf,
    revision: String,
}

impl VideoTimingEntry {
    pub fn load(&self) -> Option<crate::VideoTimingInspection> {
        let bytes = std::fs::read(&self.path).ok()?;
        let timing = serde_json::from_slice::<TimingPayload>(&bytes).ok()?.timing;
        touch(&self.path);
        Some(timing)
    }

    pub fn save(&self, timing: crate::VideoTimingInspection) {
        if media_revision(&self.media_path).ok().as_ref() != Some(&self.revision) {
            return;
        }
        let payload = TimingPayload {
            media_path: self.media_path.clone(),
            timing,
        };
        if let Ok(bytes) = serde_json::to_vec(&payload)
            && let Some(dir) = self.path.parent()
            && std::fs::create_dir_all(dir).is_ok()
        {
            let _ = crate::staged::write(&self.path, &bytes);
        }
    }
}

pub struct LtcEntry {
    path: PathBuf,
    media_path: PathBuf,
    revision: String,
}

impl LtcEntry {
    pub fn load(&self) -> Option<Option<(usize, crate::SourceTimecode)>> {
        let detection = serde_json::from_slice::<LtcPayload>(&std::fs::read(&self.path).ok()?)
            .ok()?
            .detection;
        touch(&self.path);
        Some(detection)
    }

    pub fn save(&self, detection: Option<(usize, crate::SourceTimecode)>) {
        if media_revision(&self.media_path).ok().as_ref() != Some(&self.revision) {
            return;
        }
        let payload = LtcPayload {
            media_path: self.media_path.clone(),
            detection,
        };
        if let Ok(bytes) = serde_json::to_vec(&payload)
            && let Some(dir) = self.path.parent()
            && std::fs::create_dir_all(dir).is_ok()
        {
            let _ = crate::staged::write(&self.path, &bytes);
        }
    }
}

impl FingerprintEntry<'_> {
    fn legacy_path(&self) -> &Path {
        self.legacy_path.get_or_init(|| {
            self.cache
                .path_for_version(self.sample, self.variant, LEGACY_CACHE_VERSION)
        })
    }

    pub fn exists(&self) -> bool {
        self.path.is_file() || self.legacy_path().is_file()
    }

    pub fn load(&self) -> Option<Vec<Fingerprint>> {
        if let Ok(bytes) = std::fs::read(&self.path)
            && let Ok(payload) = bincode::deserialize::<Payload>(&bytes)
            && payload.version == CACHE_VERSION
            && payload.backend_tag == self.cache.backend_tag
        {
            // Sidecars are removed with their payload, so one touch keeps
            // the whole entry.
            touch(&self.path);
            return Some(payload.fingerprints);
        }

        // Promote v5 in place after the first successful read. The legacy
        // key still validates backend, variant, metadata, and sampled bytes.
        let legacy_url = self.legacy_path();
        let bytes = std::fs::read(legacy_url).ok()?;
        let payload: LegacyPayload = bincode::deserialize(&bytes).ok()?;
        if payload.version != LEGACY_CACHE_VERSION || payload.backend_tag != self.cache.backend_tag
        {
            return None;
        }
        self.save(&payload.fingerprints);
        if self.path.exists() {
            let _ = std::fs::remove_file(legacy_url);
        }
        Some(payload.fingerprints)
    }

    pub fn save(&self, fingerprints: &[Fingerprint]) {
        if !self.sample.is_current() || std::fs::create_dir_all(&self.cache.dir).is_err() {
            return;
        }
        let payload = PayloadRef {
            version: CACHE_VERSION,
            backend_tag: &self.cache.backend_tag,
            media_path: &self.sample.path,
            fingerprints,
        };
        let _ = (|| -> Result<(), Box<dyn std::error::Error>> {
            let staged = crate::staged::StagedFile::new(&self.path)?;
            let file = std::fs::File::create(staged.path())?;
            let mut writer = std::io::BufWriter::new(file);
            bincode::serialize_into(&mut writer, &payload)?;
            drop(writer.into_inner()?);
            staged.commit()?;
            Ok(())
        })();
    }

    pub fn load_flux(&self, limit: usize) -> Option<Vec<u8>> {
        use std::io::Read;
        let file = std::fs::File::open(self.path.with_extension("flux1")).ok()?;
        let limit = limit.min(crate::fingerprint::MAX_FLUX_HOPS);
        if file.metadata().ok()?.len() > limit as u64 {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() <= limit).then_some(bytes)
    }

    pub fn save_flux(&self, bytes: &[u8]) {
        if bytes.len() <= crate::fingerprint::MAX_FLUX_HOPS
            && self.path.is_file()
            && self.sample.is_current()
        {
            let _ = crate::staged::write(&self.path.with_extension("flux1"), bytes);
        }
    }

    /// Load the compact amplitude envelope stored beside a fingerprint entry.
    pub fn load_waveform(&self) -> Option<Vec<f32>> {
        let url = self.path.with_extension("waveform");
        let waveform: Vec<f32> = bincode::deserialize(&std::fs::read(url).ok()?).ok()?;
        (!waveform.is_empty()
            && waveform.len() <= 4_096
            && waveform
                .iter()
                .all(|value| value.is_finite() && (0.0..=1.0).contains(value)))
        .then_some(waveform)
    }

    /// Store a session waveform without changing the fingerprint payload.
    pub fn save_waveform(&self, waveform: &[f32]) {
        if waveform.is_empty()
            || waveform.len() > 4_096
            || !waveform
                .iter()
                .all(|value| value.is_finite() && (0.0..=1.0).contains(value))
        {
            return;
        }
        let url = self.path.with_extension("waveform");
        if !self.sample.is_current() || std::fs::create_dir_all(&self.cache.dir).is_err() {
            return;
        }
        let Ok(bytes) = bincode::serialize(waveform) else {
            return;
        };
        let _ = crate::staged::write(&url, &bytes);
    }
}

/// Cheap change stamp used before/after a packet walk. Cache keys additionally
/// sample file contents. Unix ctime detects rewrites with a restored mtime.
pub fn media_revision(path: &Path) -> std::io::Result<String> {
    #[cfg(windows)]
    {
        let file = std::fs::File::open(path)?;
        opened_media_revision(&file)
    }
    #[cfg(not(windows))]
    {
        metadata_revision(&std::fs::metadata(path)?)
    }
}

/// Revision of the opened object, including when its path has been replaced.
pub fn opened_media_revision(file: &std::fs::File) -> std::io::Result<String> {
    file_revision(file, &file.metadata()?)
}

fn file_revision(_file: &std::fs::File, metadata: &std::fs::Metadata) -> std::io::Result<String> {
    let stamp = metadata_revision(metadata)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
        };
        let mut info = std::mem::MaybeUninit::<FILE_BASIC_INFO>::uninit();
        // The handle stays open and the OS fills one FILE_BASIC_INFO on success.
        let success = unsafe {
            GetFileInformationByHandleEx(
                _file.as_raw_handle(),
                FileBasicInfo,
                info.as_mut_ptr().cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
        if success == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // ChangeTime includes writes followed by restoration of LastWriteTime.
        let change = unsafe { info.assume_init() }.ChangeTime;
        if change == 0 {
            return Err(std::io::Error::other("missing file change time"));
        }
        Ok(format!("{stamp}:{change}"))
    }
    #[cfg(not(windows))]
    {
        Ok(stamp)
    }
}

fn metadata_revision(metadata: &std::fs::Metadata) -> std::io::Result<String> {
    let stamp = format!(
        "{}:{:?}:{:?}",
        metadata.len(),
        metadata.modified()?,
        metadata.created().ok()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(format!(
            "{stamp}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec()
        ))
    }
    #[cfg(not(unix))]
    {
        Ok(stamp)
    }
}

fn default_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Align")
        .join("Fingerprints")
}

fn settings_file() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Align")
        .join("cache.json")
}

fn normalized_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_payload_has_identical_wire_bytes() {
        let owned = Payload {
            version: CACHE_VERSION,
            backend_tag: "portable1".into(),
            media_path: PathBuf::from("media/clip.wav"),
            fingerprints: vec![
                Fingerprint { hash: 1, frame: 2 },
                Fingerprint {
                    hash: u64::MAX,
                    frame: 42,
                },
            ],
        };
        let borrowed = PayloadRef {
            version: owned.version,
            backend_tag: &owned.backend_tag,
            media_path: &owned.media_path,
            fingerprints: &owned.fingerprints,
        };
        let bytes = bincode::serialize(&borrowed).unwrap();
        assert_eq!(bytes, bincode::serialize(&owned).unwrap());
        let decoded: Payload = bincode::deserialize(&bytes).unwrap();
        assert_eq!(decoded.version, owned.version);
        assert_eq!(decoded.backend_tag, owned.backend_tag);
        assert_eq!(decoded.media_path, owned.media_path);
        assert_eq!(decoded.fingerprints, owned.fingerprints);
    }

    fn load(cache: &FingerprintCache, media: &Path, variant: &str) -> Option<Vec<Fingerprint>> {
        cache.entry(&MediaSample::read(media).ok()?, variant).load()
    }

    fn save(cache: &FingerprintCache, fingerprints: &[Fingerprint], media: &Path, variant: &str) {
        cache
            .entry(&MediaSample::read(media).unwrap(), variant)
            .save(fingerprints);
    }

    #[test]
    fn video_timing_invalidates_and_obeys_cache_management() {
        let root =
            std::env::temp_dir().join(format!("align-timing-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let media = root.join("media.mov");
        std::fs::write(&media, b"first payload").unwrap();
        let cache = FingerprintCache::with_backend(Some(root.join("cache")), "portable-timing1");
        let timing = crate::VideoTimingInspection {
            frame_duration: Some(crate::MediaTime::new(1, 25)),
            mode: crate::VideoFrameRateMode::Constant,
        };
        cache.save_video_timing(&media, "decoder1", timing);
        assert_eq!(cache.load_video_timing(&media, "decoder1"), Some(timing));
        assert_eq!(cache.load_video_timing(&media, "decoder2"), None);
        let old_time = std::fs::metadata(&media).unwrap().modified().unwrap();
        std::fs::write(&media, b"other payload").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&media)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        assert_eq!(
            cache.load_video_timing(&media, "decoder1"),
            None,
            "sampled bytes invalidate even with unchanged size/mtime"
        );
        cache.save_video_timing(&media, "decoder1", timing);
        let path = cache.video_timing_entry(&media, "decoder1").unwrap().path;
        std::fs::write(&path, b"broken cache").unwrap();
        assert_eq!(cache.load_video_timing(&media, "decoder1"), None);
        cache.save_video_timing(&media, "decoder1", timing);
        assert_eq!(cache.statistics().file_count, 2);
        assert_eq!(
            cache.clear_media(std::slice::from_ref(&media)).file_count,
            2
        );
        cache.save_video_timing(&media, "decoder1", timing);
        assert_eq!(
            cache.prune_older_than(std::time::Duration::ZERO).file_count,
            1
        );
        assert_eq!(cache.load_video_timing(&media, "decoder1"), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn roundtrip_and_invalidation() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let cache = FingerprintCache::new(Some(dir.clone()));
        let media = dir.join("clip.wav");
        std::fs::write(&media, vec![1u8; 4096]).unwrap();
        let fps = vec![
            Fingerprint { hash: 1, frame: 2 },
            Fingerprint { hash: 3, frame: 4 },
        ];
        assert!(load(&cache, &media, "automatic").is_none());
        save(&cache, &fps, &media, "automatic");
        let waveform = vec![0.0, 0.25, 1.0, 0.5];
        let sample = MediaSample::read(&media).unwrap();
        cache.entry(&sample, "automatic").save_waveform(&waveform);
        assert_eq!(load(&cache, &media, "automatic"), Some(fps.clone()));
        assert_eq!(
            cache.entry(&sample, "automatic").load_waveform(),
            Some(waveform)
        );
        // Different variant must not collide.
        assert!(load(&cache, &media, "stream-0-automatic").is_none());
        // Different engine must not collide either.
        let apple = FingerprintCache::with_backend(Some(dir.clone()), "apple1");
        assert!(load(&apple, &media, "automatic").is_none());
        let st = cache.statistics();
        assert_eq!(st.file_count, 1);
        let removed = cache.prune_older_than(std::time::Duration::ZERO);
        assert_eq!(removed.file_count, 1);
        assert_eq!(cache.statistics().file_count, 0);
        assert!(cache.entry(&sample, "automatic").load_waveform().is_none());
        save(&cache, &fps, &media, "automatic");
        // Content change invalidates.
        std::fs::write(&media, vec![2u8; 4096]).unwrap();
        // mtime granularity may be coarse on some FS; size change path:
        std::fs::write(&media, vec![2u8; 8192]).unwrap();
        assert!(load(&cache, &media, "automatic").is_none());
    }

    #[test]
    fn retention_counts_from_the_last_use() {
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("clip.wav");
        std::fs::write(&media, vec![1u8; 4096]).unwrap();
        let cache = FingerprintCache::new(Some(temp.path().join("cache")));
        let fingerprints = [Fingerprint { hash: 1, frame: 2 }];
        save(&cache, &fingerprints, &media, "automatic");
        let week = std::time::Duration::from_secs(7 * 24 * 60 * 60);
        let written = std::time::SystemTime::now() - week - week;
        let sample = MediaSample::read(&media).unwrap();
        let entry = cache.entry(&sample, "automatic");
        std::fs::File::options()
            .write(true)
            .open(&entry.path)
            .unwrap()
            .set_modified(written)
            .unwrap();

        assert!(entry.load().is_some());
        assert_eq!(cache.prune_older_than(week).file_count, 0);
        assert!(entry.load().is_some());
    }

    #[test]
    fn clear_media_only_removes_matching_payloads() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let first = dir.join("first.wav");
        let second = dir.join("second.wav");
        let same_content = dir.join("first-copy.wav");
        std::fs::write(&first, vec![1u8; 128]).unwrap();
        std::fs::write(&second, vec![2u8; 128]).unwrap();
        std::fs::hard_link(&first, &same_content).unwrap();
        let cache = FingerprintCache::new(Some(dir.join("cache")));
        save(
            &cache,
            &[Fingerprint { hash: 1, frame: 1 }],
            &first,
            "automatic",
        );
        save(
            &cache,
            &[Fingerprint { hash: 1, frame: 1 }],
            &same_content,
            "automatic",
        );
        save(
            &cache,
            &[Fingerprint { hash: 2, frame: 2 }],
            &second,
            "automatic",
        );

        let removed = cache.clear_media(std::slice::from_ref(&first));
        assert_eq!(removed.file_count, 1);
        assert!(load(&cache, &first, "automatic").is_none());
        assert!(load(&cache, &same_content, "automatic").is_some());
        assert!(load(&cache, &second, "automatic").is_some());
    }

    #[test]
    fn cache_settings_roundtrip_and_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");
        assert_eq!(
            CacheSettings::load_from(&path),
            CacheSettings {
                enabled: true,
                retention_days: Some(7),
            }
        );
        for (legacy, retention_days) in [
            (r#"{"retention_days": 7}"#, Some(7)),
            (r#"{"retention_days": 30}"#, Some(30)),
            (r#"{"retention_days": 90}"#, Some(90)),
            (r#"{"retention_days": null}"#, None),
        ] {
            std::fs::write(&path, legacy).unwrap();
            let mut settings = CacheSettings::load_from(&path);
            assert!(settings.enabled);
            assert_eq!(settings.retention_days, retention_days);

            for enabled in [false, true] {
                settings.enabled = enabled;
                settings.save_to(&path).unwrap();
                settings = CacheSettings::load_from(&path);
                assert_eq!(settings.enabled, enabled);
                assert_eq!(settings.retention_days, retention_days);
            }
        }
    }

    #[test]
    fn loads_and_promotes_v5_payload() {
        let dir = std::env::temp_dir().join(format!("align-cache-v5-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("clip.wav");
        let payload: Vec<u8> = (0..1_400_013).map(|i| (i % 251) as u8).collect();
        std::fs::write(&media, &payload).unwrap();
        let cache = FingerprintCache::new(Some(dir.join("cache")));
        let fingerprints = vec![Fingerprint { hash: 1, frame: 2 }];
        let legacy = LegacyPayload {
            version: LEGACY_CACHE_VERSION,
            backend_tag: "portable1".to_string(),
            fingerprints: fingerprints.clone(),
        };
        // Independent v5 key, including overlapping first and last MiB.
        let modified = std::fs::metadata(&media)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let mut hash = blake3::Hasher::new();
        hash.update(
            format!(
                "fingerprints-5\0portable1\0automatic\0{}\0{modified}",
                payload.len()
            )
            .as_bytes(),
        );
        hash.update(&payload[..1_048_576]);
        hash.update(&payload[payload.len() - 1_048_576..]);
        let legacy_path = dir.join("cache").join(format!("{}.bin", hash.finalize()));
        std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        std::fs::write(&legacy_path, bincode::serialize(&legacy).unwrap()).unwrap();

        assert_eq!(load(&cache, &media, "automatic"), Some(fingerprints));
        assert!(
            cache
                .entry(&MediaSample::read(&media).unwrap(), "automatic")
                .path
                .exists()
        );
        assert!(!legacy_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
