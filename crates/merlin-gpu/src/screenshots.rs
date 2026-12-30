//! Full-resolution (`1:1`) zero-stutter PNG screenshots (`F12` hotkey, `F9` Run Menu,
//! and automatic regular-interval benchmark captures via `MERLIN_SCREENSHOT_INTERVAL_S`).
//!
//! Unlike [`crate::capture`] (half-resolution diagnostic dumps taken before the HUD overlay
//! with synchronous command-list execution), screenshots here:
//! - capture the swap-chain back buffer **after** [`crate::overlay::record`] so MERLIN's
//!   `F8` performance HUD is baked into the picture at exact output resolution;
//! - keep async pipelined `late()` presentation untouched (no synchronous GPU fence wait);
//! - map the completed `D3D12_HEAP_TYPE_READBACK` buffer inside [`PendingScreenshot::drop`]
//!   only after [`crate::host::retire`] / `dlssfg` confirms the GPU copy fence has completed;
//! - compress and atomically write lossless 8-bit RGB PNGs on a bounded background thread.

use std::path::PathBuf;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// Minimum draws in a frame to consider the 3D world active for interval screenshots
/// (skips boot logos, front-end menus, and black loading transitions).
const WORLD_DRAW_THRESHOLD: u64 = 500;

/// Initial settle delay after entering the 3D world before the first interval shot,
/// allowing the `F8` performance HUD's rolling FPS / 1% low window to populate.
const WORLD_SETTLE_SECS: u64 = 3;

/// `u64::MAX` = no manual screenshot pending; `0` = capture on the next frame;
/// `N` = capture once `frame >= N` (used when closing the `F9` Run Menu first).
static MANUAL_TARGET_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
static MANUAL_SEQ: AtomicU64 = AtomicU64::new(0);
static AUTO_SEQ: AtomicU64 = AtomicU64::new(0);
static SAVED_COUNT: AtomicU64 = AtomicU64::new(0);
static HELD_F12: AtomicBool = AtomicBool::new(false);
static LAST_DRAWN_TOTAL: AtomicU64 = AtomicU64::new(0);

struct IntervalTracker {
    world_seen: bool,
    next_due: Option<Instant>,
}

static INTERVAL_STATE: Mutex<IntervalTracker> = Mutex::new(IntervalTracker {
    world_seen: false,
    next_due: None,
});

/// Configured output directory for screenshots:
/// 1. `MERLIN_SCREENSHOT_DIR` (set by `launch.exe --benchmark` to `<run_dir>\screenshots`),
/// 2. `<runner>\screenshots` (sibling of `data_dir` from `merlin_core::config::Config`),
/// 3. `screenshots` in the current working directory.
pub fn output_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        if let Some(dir) = merlin_core::config::env_path("MERLIN_SCREENSHOT_DIR") {
            return dir;
        }
        if let Ok(cfg) = merlin_core::config::Config::load() {
            if let Some(parent) = cfg.data_dir.parent() {
                return parent.join("screenshots");
            }
            return cfg.data_dir.join("screenshots");
        }
        PathBuf::from("screenshots")
    })
}

/// Optional automatic interval between 3D-world screenshots (`MERLIN_SCREENSHOT_INTERVAL_S`).
fn auto_interval() -> Option<Duration> {
    static INTERVAL: OnceLock<Option<Duration>> = OnceLock::new();
    *INTERVAL.get_or_init(|| {
        let raw = std::env::var("MERLIN_SCREENSHOT_INTERVAL_S").ok()?;
        parse_interval_secs(&raw)
    })
}

fn parse_interval_secs(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return None;
    }
    let secs: f64 = trimmed.parse().ok()?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(secs.max(1.0)))
}

/// Edge-triggered `F12` (`VK_F12 = 0x7B`) handler polled at 10 Hz while the game window is focused.
pub fn key(held: bool) {
    if HELD_F12.swap(held, Ordering::AcqRel) != held && held {
        request_now();
    }
}

/// Schedules a 1-click screenshot on the very next presented frame.
pub fn request_now() {
    MANUAL_TARGET_FRAME.store(0, Ordering::Release);
}

/// Schedules a 1-click screenshot `frames_ahead` presents from now (e.g. `2` frames after
/// closing the `F9` Run Menu so the menu box is no longer on screen).
pub fn request_after(frames_ahead: u64) {
    let target = crate::queue::presented().saturating_add(frames_ahead.max(1));
    MANUAL_TARGET_FRAME.store(target, Ordering::Release);
}

/// Total screenshots written to disk in this session.
pub fn saved_count() -> u64 {
    SAVED_COUNT.load(Ordering::Relaxed)
}

fn utc_compact_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hh = rem / 3_600;
    let mm = (rem % 3_600) / 60;
    let ss = rem % 60;
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}{m:02}{d:02}_{hh:02}{mm:02}{ss:02}Z")
}

fn decide_interval_trigger(
    tracker: &mut IntervalTracker,
    draws_this_frame: u64,
    interval: Duration,
    now: Instant,
) -> bool {
    if draws_this_frame < WORLD_DRAW_THRESHOLD {
        return false;
    }
    if !tracker.world_seen {
        tracker.world_seen = true;
        let settle = Duration::from_secs(WORLD_SETTLE_SECS).min(interval);
        tracker.next_due = Some(now + settle);
        return false;
    }
    if let Some(due) = tracker.next_due
        && now >= due
    {
        tracker.next_due = Some(now + interval);
        return true;
    }
    false
}

/// Checks whether `frame` should capture a screenshot and returns the target PNG path if so.
fn take_target_path(frame: u64, drawn_total: u64) -> Option<PathBuf> {
    let prev = LAST_DRAWN_TOTAL.swap(drawn_total, Ordering::Relaxed);
    let draws_this_frame = drawn_total.saturating_sub(prev);

    let manual_target = MANUAL_TARGET_FRAME.load(Ordering::Acquire);
    if manual_target != u64::MAX
        && (manual_target == 0 || frame >= manual_target)
        && MANUAL_TARGET_FRAME
            .compare_exchange(manual_target, u64::MAX, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        let seq = MANUAL_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let stamp = utc_compact_stamp();
        return Some(output_dir().join(format!("screenshot_{stamp}_{seq:03}.png")));
    }

    let interval = auto_interval()?;
    let mut tracker = INTERVAL_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if decide_interval_trigger(&mut tracker, draws_this_frame, interval, Instant::now()) {
        let seq = AUTO_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        return Some(output_dir().join(format!("shot_{seq:02}.png")));
    }
    None
}

/// Records an asynchronous back-buffer copy onto `list` when a screenshot is scheduled
/// for `frame`. Drop the returned [`PendingScreenshot`] via `retire` once the command
/// list's GPU fence has completed.
pub(crate) fn record_if_wanted(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    state: &mut D3D12_RESOURCE_STATES,
    frame: u64,
) -> Option<PendingScreenshot> {
    let path = take_target_path(frame, crate::draw::drawn())?;
    if *state != D3D12_RESOURCE_STATE_COPY_SOURCE {
        let barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(back) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: *state,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                }),
            },
        };
        // SAFETY: `list` is open and `back` is in `*state`.
        unsafe { list.ResourceBarrier(&[barrier]) };
        *state = D3D12_RESOURCE_STATE_COPY_SOURCE;
    }
    let (buffer, footprint) = crate::capture::read_back(device, list, back)?;
    Some(PendingScreenshot {
        buffer,
        footprint,
        path,
    })
}

pub(crate) struct PendingScreenshot {
    buffer: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    path: PathBuf,
}

impl Drop for PendingScreenshot {
    fn drop(&mut self) {
        let f = self.footprint.Footprint;
        let width = f.Width;
        let height = f.Height;
        let pitch = f.RowPitch as usize;
        if width == 0 || height == 0 || pitch == 0 {
            return;
        }
        let mut data = std::ptr::null_mut();
        // SAFETY: `PendingScreenshot` is dropped through `host::retire` / `dlssfg::retire`
        // after the copy submission's GPU fence has completed.
        let raw = unsafe {
            if self.buffer.Map(0, None, Some(&mut data)).is_err() || data.is_null() {
                return;
            }
            let len = pitch.saturating_mul(height as usize);
            let rows = std::slice::from_raw_parts(data.cast::<u8>(), len);
            let converted = extract_full_res_rgb_scanlines(width, height, pitch, f.Format, rows);
            self.buffer.Unmap(0, None);
            converted
        };
        let Some(raw) = raw else {
            tracing::warn!(format = f.Format.0, "screenshot skipped: unsupported swap-chain format");
            return;
        };
        enqueue_write(WriteJob {
            path: self.path.clone(),
            width,
            height,
            raw,
        });
    }
}

fn extract_full_res_rgb_scanlines(
    width: u32,
    height: u32,
    pitch: usize,
    format: DXGI_FORMAT,
    rows: &[u8],
) -> Option<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    if rows.len() < h.checked_mul(pitch)? || pitch < w.checked_mul(4)? {
        return None;
    }
    let mode = match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => PixelMode::Rgba8,
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => PixelMode::Bgra8,
        DXGI_FORMAT_R10G10B10A2_UNORM => PixelMode::Rgb10a2,
        _ => return None,
    };
    let mut out = Vec::with_capacity((w * 3 + 1) * h);
    for y in 0..h {
        out.push(0); // PNG filter type 0 (None)
        let row = &rows[y * pitch..y * pitch + w * 4];
        match mode {
            PixelMode::Rgba8 => {
                for px in row.chunks_exact(4) {
                    out.extend_from_slice(&[px[0], px[1], px[2]]);
                }
            }
            PixelMode::Bgra8 => {
                for px in row.chunks_exact(4) {
                    out.extend_from_slice(&[px[2], px[1], px[0]]);
                }
            }
            PixelMode::Rgb10a2 => {
                for px in row.chunks_exact(4) {
                    let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                    let r = (((v & 0x3ff) * 255 + 511) / 1023) as u8;
                    let g = ((((v >> 10) & 0x3ff) * 255 + 511) / 1023) as u8;
                    let b = ((((v >> 20) & 0x3ff) * 255 + 511) / 1023) as u8;
                    out.extend_from_slice(&[r, g, b]);
                }
            }
        }
    }
    Some(out)
}

#[derive(Clone, Copy)]
enum PixelMode {
    Rgba8,
    Bgra8,
    Rgb10a2,
}

struct WriteJob {
    path: PathBuf,
    width: u32,
    height: u32,
    raw: Vec<u8>,
}

enum WorkerMsg {
    Write(WriteJob),
    Flush(SyncSender<()>),
}

static WORKER: OnceLock<Option<SyncSender<WorkerMsg>>> = OnceLock::new();

fn worker_tx() -> Option<&'static SyncSender<WorkerMsg>> {
    WORKER
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<WorkerMsg>(8);
            std::thread::Builder::new()
                .name("merlin-screenshots".into())
                .spawn(move || {
                    while let Ok(msg) = rx.recv() {
                        match msg {
                            WorkerMsg::Write(job) => write_png_job(job),
                            WorkerMsg::Flush(ack) => {
                                let _ = ack.send(());
                            }
                        }
                    }
                })
                .ok()?;
            Some(tx)
        })
        .as_ref()
}

fn enqueue_write(job: WriteJob) {
    let Some(tx) = worker_tx() else {
        return;
    };
    if let Err(e) = tx.try_send(WorkerMsg::Write(job)) {
        tracing::warn!("screenshot queue full or closed; dropping frame capture ({e})");
    }
}

/// Flushes any queued background PNG writes (up to 5 s) before process exit.
pub fn flush() {
    let Some(Some(tx)) = WORKER.get() else {
        return;
    };
    let (ack_tx, ack_rx) = mpsc::sync_channel(1);
    if tx.send(WorkerMsg::Flush(ack_tx)).is_ok() {
        let _ = ack_rx.recv_timeout(Duration::from_secs(5));
    }
}

fn write_png_job(job: WriteJob) {
    if let Some(parent) = job.path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(error = %e, dir = %parent.display(), "screenshot: failed to create folder");
        return;
    }
    let png = encode_rgb_png(job.width, job.height, &job.raw);
    let tmp = job.path.with_extension("png.tmp");
    if let Err(e) = std::fs::write(&tmp, &png) {
        tracing::warn!(error = %e, path = %tmp.display(), "screenshot: failed to write temp file");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &job.path) {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!(error = %e, path = %job.path.display(), "screenshot: failed to finalize PNG");
        return;
    }
    SAVED_COUNT.fetch_add(1, Ordering::Relaxed);
    tracing::info!(
        path = %job.path.display(),
        width = job.width,
        height = job.height,
        bytes = png.len(),
        "screenshot saved"
    );
}

fn encode_rgb_png(width: u32, height: u32, raw_scanlines: &[u8]) -> Vec<u8> {
    let mut png = Vec::with_capacity(raw_scanlines.len() / 2 + 128);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit truecolor RGB
    write_chunk(&mut png, b"IHDR", &header);

    let mut compressed = vec![0u8; zlib_rs::compress_bound(raw_scanlines.len())];
    let (idat, rc) = zlib_rs::compress_slice(
        &mut compressed,
        raw_scanlines,
        zlib_rs::DeflateConfig::new(3),
    );
    debug_assert_eq!(rc, zlib_rs::ReturnCode::Ok);
    write_chunk(&mut png, b"IDAT", idat);
    write_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let crc = crc32(&png[start..]);
    png.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_parser_handles_off_and_clamps_minimum() {
        assert_eq!(parse_interval_secs(""), None);
        assert_eq!(parse_interval_secs("off"), None);
        assert_eq!(parse_interval_secs("0"), None);
        assert_eq!(parse_interval_secs("-5"), None);
        assert_eq!(parse_interval_secs("0.2"), Some(Duration::from_secs(1)));
        assert_eq!(parse_interval_secs("10"), Some(Duration::from_secs(10)));
    }

    #[test]
    fn interval_state_machine_waits_for_world_settle_and_skips_menus() {
        let mut t = IntervalTracker {
            world_seen: false,
            next_due: None,
        };
        let t0 = Instant::now();
        let interval = Duration::from_secs(10);

        // Menu frames (<500 draws) never arm or fire.
        assert!(!decide_interval_trigger(&mut t, 120, interval, t0));
        assert!(!t.world_seen);

        // First 3D world frame arms the 3 s settle timer without firing yet.
        assert!(!decide_interval_trigger(&mut t, 4_200, interval, t0));
        assert!(t.world_seen);
        assert!(!decide_interval_trigger(
            &mut t,
            4_200,
            interval,
            t0 + Duration::from_secs(2)
        ));

        // Fires once 3 s settle completes, then every 10 s on >=500-draw frames.
        let t_first = t0 + Duration::from_secs(3);
        assert!(decide_interval_trigger(&mut t, 4_500, interval, t_first));
        assert!(!decide_interval_trigger(
            &mut t,
            4_500,
            interval,
            t_first + Duration::from_secs(9)
        ));
        // If a loading screen drops draws below 500 at t+10 s, wait for the next >=500-draw frame.
        assert!(!decide_interval_trigger(
            &mut t,
            40,
            interval,
            t_first + Duration::from_secs(10)
        ));
        assert!(decide_interval_trigger(
            &mut t,
            5_100,
            interval,
            t_first + Duration::from_secs(11)
        ));
    }

    #[test]
    fn full_res_rgb_scanlines_and_png_roundtrip_all_formats() {
        // 2x1 row with 256-byte D3D12 pitch alignment:
        // BGRA pixel 0 = (B=10, G=20, R=30, A=255), pixel 1 = (B=40, G=50, R=60, A=128)
        let mut row = vec![0u8; 256];
        row[0..8].copy_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
        let scan =
            extract_full_res_rgb_scanlines(2, 1, 256, DXGI_FORMAT_B8G8R8A8_UNORM, &row).unwrap();
        assert_eq!(scan, vec![0, 30, 20, 10, 60, 50, 40]);

        let png = encode_rgb_png(2, 1, &scan);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR width=2, height=1
        assert_eq!(&png[16..20], &2u32.to_be_bytes());
        assert_eq!(&png[20..24], &1u32.to_be_bytes());

        // R10G10B10A2 full white (1023, 511, 0)
        let packed: u32 = 1023 | (511 << 10);
        row[0..4].copy_from_slice(&packed.to_le_bytes());
        let scan10 =
            extract_full_res_rgb_scanlines(1, 1, 256, DXGI_FORMAT_R10G10B10A2_UNORM, &row).unwrap();
        assert_eq!(scan10, vec![0, 255, 127, 0]);
    }
}
