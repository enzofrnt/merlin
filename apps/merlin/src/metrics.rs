//! Lightweight JSONL metrics collector (`<BENCHMARK_METRICS_DIR>/merlin.jsonl`).
//!
//! Emits monotonic `render.pipelines_compiled`, `render.pending_pipelines`, and
//! `render.dropped_draws` samples with overflow-safe 128-bit QPC nanosecond
//! timestamps, flushed immediately so external runners read complete samples even
//! if the process terminates abruptly.

use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// Converts QPC ticks to monotonic nanoseconds using 128-bit arithmetic to avoid
/// 64-bit overflow after ~30.7 minutes on 10 MHz timers.
pub fn ticks_to_ns(ticks: u64, freq: u64) -> u64 {
    if freq == 0 {
        return 0;
    }
    let ns = (u128::from(ticks) * 1_000_000_000u128) / u128::from(freq);
    ns.min(u128::from(u64::MAX)) as u64
}

#[cfg(windows)]
fn qpc_now_ns() -> u64 {
    use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut ticks, mut freq) = (0i64, 0i64);
    // SAFETY: valid stack pointers for QPC output.
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
        let _ = QueryPerformanceCounter(&mut ticks);
    }
    ticks_to_ns(ticks.max(0) as u64, freq.max(0) as u64)
}

#[cfg(not(windows))]
fn qpc_now_ns() -> u64 {
    0
}

fn format_sample(metric: &str, value: u64, qpc_ns: u64) -> String {
    format!("{{\"metric\":\"{metric}\",\"value\":{value},\"qpc_ns\":{qpc_ns}}}\n")
}

fn write_samples(writer: &mut BufWriter<std::fs::File>) {
    let ts = qpc_now_ns();
    let compiled = merlin_hle::gpu_pipeline::compiled_count();
    let pending = merlin_hle::gpu_pipeline::pending_count();
    let dropped = merlin_hle::gpu_pipeline::dropped_draws_count();
    let _ = writer.write_all(format_sample("render.pipelines_compiled", compiled, ts).as_bytes());
    let _ = writer.write_all(format_sample("render.pending_pipelines", pending, ts).as_bytes());
    let _ = writer.write_all(format_sample("render.dropped_draws", dropped, ts).as_bytes());
    let _ = writer.flush();
}

pub struct MetricsGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for MetricsGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Starts the 1 Hz metrics stream when `BENCHMARK_METRICS_DIR` is set and non-empty.
pub fn start_if_requested() -> Option<MetricsGuard> {
    let dir = std::env::var("BENCHMARK_METRICS_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)?;
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(dir = %dir.display(), error = %e, "metrics: failed to create directory");
        return None;
    }
    let path = dir.join("merlin.jsonl");
    let file = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "metrics: failed to open merlin.jsonl");
            return None;
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let handle = std::thread::Builder::new()
        .name("merlin-metrics".into())
        .spawn(move || {
            let mut writer = BufWriter::new(file);
            write_samples(&mut writer);
            while !stop_bg.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(250));
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                static TICK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
                if TICK.fetch_add(1, Ordering::Relaxed).wrapping_add(1).is_multiple_of(4) {
                    write_samples(&mut writer);
                }
            }
            write_samples(&mut writer);
        })
        .ok()?;
    tracing::info!(path = %path.display(), "metrics: streaming merlin.jsonl");
    Some(MetricsGuard {
        stop,
        handle: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qpc_conversion_never_overflows_large_ticks() {
        // 10 hours at 10 MHz (exceeds 64-bit product with 1e9 after 30.7 minutes).
        let freq = 10_000_000u64;
        let ticks = 10 * 3600 * freq;
        assert_eq!(ticks_to_ns(ticks, freq), 36_000_000_000_000);
        // Arbitrary large tick count > 2^50.
        let huge = (1u64 << 52) + 12345;
        let ns = ticks_to_ns(huge, freq);
        assert!(ns > 0);
        assert_eq!(ticks_to_ns(100, 0), 0);
    }

    #[test]
    fn jsonl_sample_format() {
        let line = format_sample("render.pipelines_compiled", 42, 123_456);
        assert_eq!(
            line,
            "{\"metric\":\"render.pipelines_compiled\",\"value\":42,\"qpc_ns\":123456}\n"
        );
    }
}
