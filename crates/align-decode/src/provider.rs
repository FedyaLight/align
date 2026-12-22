//! Adapter from [`crate::MediaBackend`] to [`WindowProvider`].
//!
//! The refine stage addresses clips by [`ClipId`]; this maps ids to media
//! paths and uses the requested audio source, preserving
//! the 16 kHz contract the fine matcher relies on.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use align_core::{AudioAnalysisSource, AudioWindow, ClipId, FINE_SAMPLE_RATE, WindowProvider};

use crate::DecodeError;
use crate::backend::WindowDecoder;
use rustc_hash::FxHashMap;

const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;
type WindowKey = (PathBuf, AudioAnalysisSource, u64, u64);
type CachedWindow = (f64, Arc<[f32]>);
type Flight = Arc<(Mutex<Option<Option<CachedWindow>>>, Condvar)>;

#[derive(Default)]
struct WindowCache {
    entries: FxHashMap<WindowKey, CachedWindow>,
    order: VecDeque<WindowKey>,
    bytes: usize,
    in_flight: FxHashMap<WindowKey, Flight>,
}

struct Leader<'a> {
    cache: &'a Mutex<WindowCache>,
    key: WindowKey,
    flight: Flight,
    result: Option<CachedWindow>,
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = &self.result {
            let size = value.1.len() * std::mem::size_of::<f32>();
            if size <= MAX_CACHE_BYTES {
                cache.bytes += size;
                cache.entries.insert(self.key.clone(), value.clone());
                cache.order.push_back(self.key.clone());
                while cache.bytes > MAX_CACHE_BYTES {
                    if let Some(old) = cache.order.pop_front() {
                        if let Some((_, samples)) = cache.entries.remove(&old) {
                            cache.bytes -= samples.len() * std::mem::size_of::<f32>();
                        }
                    } else {
                        break;
                    }
                }
            }
        }
        cache.in_flight.remove(&self.key);
        let (lock, ready) = &*self.flight;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(self.result.clone());
        ready.notify_all();
    }
}

fn cached_decode(
    cache: &Mutex<WindowCache>,
    decode: &WindowDecoder<'_>,
    path: &Path,
    start: f64,
    duration: f64,
    source: AudioAnalysisSource,
) -> Result<(f64, Vec<f32>), DecodeError> {
    let key = (
        path.to_path_buf(),
        source,
        start.max(0.0).to_bits(),
        duration.to_bits(),
    );
    let mut state = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(value) = state.entries.get(&key).cloned() {
        state.order.retain(|old| old != &key);
        state.order.push_back(key);
        drop(state);
        return Ok((value.0, value.1.as_ref().to_vec()));
    }
    if let Some(flight) = state.in_flight.get(&key).cloned() {
        drop(state);
        let (lock, ready) = &*flight;
        let mut result = lock.lock().unwrap_or_else(|e| e.into_inner());
        while result.is_none() {
            result = ready.wait(result).unwrap_or_else(|e| e.into_inner());
        }
        return result
            .as_ref()
            .unwrap()
            .as_ref()
            .map(|(start, samples)| (*start, samples.as_ref().to_vec()))
            .ok_or_else(|| DecodeError::Incomplete("concurrent window decode failed".into()));
    }
    let flight = Arc::new((Mutex::new(None), Condvar::new()));
    state.in_flight.insert(key.clone(), flight.clone());
    drop(state);
    let mut leader = Leader {
        cache,
        key,
        flight,
        result: None,
    };
    let (actual_start, samples) = decode(path, start, duration, source)?;
    leader.result = Some((actual_start, Arc::from(samples.as_slice())));
    Ok((actual_start, samples))
}

pub struct BackendWindowProvider<'a> {
    pub worker_cap: usize,
    pub decode: WindowDecoder<'a>,
    pub clips: HashMap<ClipId, PathBuf>,
}

impl<'a> BackendWindowProvider<'a> {
    pub fn new(
        worker_cap: usize,
        decode: WindowDecoder<'a>,
        clips: HashMap<ClipId, PathBuf>,
    ) -> Self {
        let cache = Mutex::new(WindowCache::default());
        let decode = Box::new(move |path: &Path, start, duration, source| {
            cached_decode(&cache, &decode, path, start, duration, source)
        });
        Self {
            worker_cap,
            decode,
            clips,
        }
    }
}

impl<'a> WindowProvider for BackendWindowProvider<'a> {
    fn worker_cap(&self) -> usize {
        self.worker_cap
    }

    fn window(
        &self,
        clip: &ClipId,
        start: f64,
        duration: f64,
        source: AudioAnalysisSource,
    ) -> Option<AudioWindow> {
        let path = self.clips.get(clip)?;
        let (actual_start, samples) = (self.decode)(path, start, duration, source).ok()?;
        Some(AudioWindow {
            start: actual_start,
            sample_rate: FINE_SAMPLE_RATE,
            samples,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn concurrent_windows_share_one_decode() {
        let calls = AtomicUsize::new(0);
        let decode: WindowDecoder<'_> = Box::new(|_, _, _, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            Ok((0.0, vec![1.0, 2.0]))
        });
        let provider = BackendWindowProvider::new(2, decode, HashMap::new());
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            let run = || {
                barrier.wait();
                (provider.decode)(Path::new("same"), 0.0, 1.0, AudioAnalysisSource::Automatic)
                    .unwrap()
            };
            let a = scope.spawn(run);
            let b = scope.spawn(run);
            barrier.wait();
            assert_eq!(a.join().unwrap(), b.join().unwrap());
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cache_evicts_least_recently_used_window() {
        let calls = AtomicUsize::new(0);
        let decode: WindowDecoder<'_> = Box::new(|_, start, _, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok((start, vec![start as f32; MAX_CACHE_BYTES / 8]))
        });
        let provider = BackendWindowProvider::new(1, decode, HashMap::new());
        let request = |start| {
            (provider.decode)(
                Path::new("same"),
                start,
                1.0,
                AudioAnalysisSource::Automatic,
            )
            .unwrap();
        };
        request(0.0);
        request(1.0);
        request(0.0);
        request(2.0);
        request(0.0);
        request(1.0);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }
}
