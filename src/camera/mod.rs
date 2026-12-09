pub mod controls;

use crate::camera::controls::{
    compute_mean_luma, lock_current_params, read_current_params_and_ranges, reapply_locked_params,
    set_manual_param, unlock_params_to_auto, CameraControlRanges, DeviceMatchKey,
    LockedCameraParams, ManualParamUpdate,
};
use crate::saver::CapturedFrame;
use crate::scheduler::FrameProvider;
use crossbeam_channel::{unbounded, Receiver, Sender};
use image::imageops::{resize, FilterType};
use image::{ImageBuffer, Rgb};
use nokhwa::pixel_format::RgbFormat;
use nokhwa::utils::{ApiBackend, CameraIndex, RequestedFormat, RequestedFormatType, Resolution};
use nokhwa::Camera;
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const RECONNECT_INTERVAL: Duration = Duration::from_millis(1500);
const PREVIEW_MAX_WIDTH: u32 = 540;
const PREVIEW_MIN_INTERVAL: Duration = Duration::from_millis(45);
const CONSECUTIVE_ERROR_THRESHOLD: u32 = 3;
const EXPOSURE_SETTLE_DURATION: Duration = Duration::from_millis(240);
const GAIN_SETTLE_DURATION: Duration = Duration::from_millis(190);
const LUMA_MATCH_TOLERANCE: f32 = 8.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDeviceInfo {
    pub index: u32,
    pub friendly_name: String,
    pub symbolic_link: String,
}

impl CameraDeviceInfo {
    pub fn display_label(&self) -> String {
        format!("{} (Index: {})", self.friendly_name, self.index)
    }

    pub fn identity_key(&self) -> String {
        if !self.symbolic_link.is_empty() {
            self.symbolic_link.clone()
        } else {
            format!("{}::{}", self.friendly_name, self.index)
        }
    }

    pub fn match_key(&self) -> DeviceMatchKey {
        DeviceMatchKey {
            index: self.index,
            friendly_name: self.friendly_name.clone(),
            symbolic_link: self.symbolic_link.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum CameraConnectionState {
    Idle,
    Connecting,
    Streaming {
        width: u32,
        height: u32,
        fps: f32,
    },
    Reconnecting {
        attempt: u32,
        message: String,
    },
}

impl CameraConnectionState {
    pub fn is_reconnecting(&self) -> bool {
        matches!(self, Self::Reconnecting { .. })
    }
}

#[derive(Debug, Clone, Default)]
pub struct LockUiSnapshot {
    pub locked: bool,
    pub calibrating: bool,
    pub note: Option<String>,
    pub params: LockedCameraParams,
    pub ranges: CameraControlRanges,
}

#[derive(Clone)]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub seq: u64,
}

enum CameraCommand {
    SelectDevice(Option<CameraDeviceInfo>),
    SetPropertyLock(bool),
    SetManualParam(ManualParamUpdate),
    Shutdown,
}

struct CameraShared {
    latest_full: RwLock<Option<CapturedFrame>>,
    latest_preview: Mutex<Option<PreviewFrame>>,
    state: Mutex<CameraConnectionState>,
    lock_snapshot: Mutex<LockUiSnapshot>,
}

impl CameraShared {
    fn new() -> Self {
        Self {
            latest_full: RwLock::new(None),
            latest_preview: Mutex::new(None),
            state: Mutex::new(CameraConnectionState::Idle),
            lock_snapshot: Mutex::new(LockUiSnapshot::default()),
        }
    }

    fn set_state(&self, new_state: CameraConnectionState) {
        if let Ok(mut st) = self.state.lock() {
            *st = new_state;
        }
    }

    fn update_lock_snapshot<F: FnOnce(&mut LockUiSnapshot)>(&self, f: F) {
        if let Ok(mut snap) = self.lock_snapshot.lock() {
            f(&mut snap);
        }
    }

    fn clear_frames(&self) {
        if let Ok(mut f) = self.latest_full.write() {
            *f = None;
        }
    }

    fn current_luma(&self) -> Option<f32> {
        let guard = self.latest_full.read().ok()?;
        let frame = guard.as_ref()?;
        Some(compute_mean_luma(&frame.rgb))
    }
}

pub struct CameraWorker {
    tx: Sender<CameraCommand>,
    shared: Arc<CameraShared>,
    join_handle: Option<JoinHandle<()>>,
}

impl CameraWorker {
    pub fn new() -> Self {
        let (tx, rx) = unbounded::<CameraCommand>();
        let shared = Arc::new(CameraShared::new());
        let worker_shared = Arc::clone(&shared);

        let join_handle = thread::Builder::new()
            .name("camera-capture".to_string())
            .spawn(move || {
                camera_thread_loop(rx, worker_shared);
            })
            .expect("failed to spawn camera capture thread");

        Self {
            tx,
            shared,
            join_handle: Some(join_handle),
        }
    }

    pub fn select_device(&self, device: Option<CameraDeviceInfo>) {
        let _ = self.tx.send(CameraCommand::SelectDevice(device));
    }

    pub fn set_property_lock(&self, locked: bool) {
        let _ = self.tx.send(CameraCommand::SetPropertyLock(locked));
    }

    pub fn set_manual_param(&self, update: ManualParamUpdate) {
        let _ = self.tx.send(CameraCommand::SetManualParam(update));
    }

    pub fn state(&self) -> CameraConnectionState {
        self.shared
            .state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(CameraConnectionState::Idle)
    }

    pub fn lock_snapshot(&self) -> LockUiSnapshot {
        self.shared
            .lock_snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn take_preview_if_newer(&self, last_seq: u64) -> Option<PreviewFrame> {
        let guard = self.shared.latest_preview.lock().ok()?;
        let frame = guard.as_ref()?;
        if frame.seq > last_seq {
            Some(frame.clone())
        } else {
            None
        }
    }

    pub fn clear_preview(&self) {
        if let Ok(mut p) = self.shared.latest_preview.lock() {
            *p = None;
        }
    }

    pub fn frame_provider(&self) -> FrameProvider {
        let shared = Arc::clone(&self.shared);
        Arc::new(move || shared.latest_full.read().ok().and_then(|g| g.clone()))
    }
}

impl Drop for CameraWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(CameraCommand::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Enumerate connected Windows video capture devices via Media Foundation.
pub fn enumerate_cameras() -> Result<Vec<CameraDeviceInfo>, String> {
    let list = nokhwa::query(ApiBackend::MediaFoundation)
        .map_err(|e| format!("カメラ一覧の取得に失敗しました: {e}"))?;

    let mut devices = Vec::with_capacity(list.len());
    for (fallback_idx, info) in list.into_iter().enumerate() {
        let idx = match info.index() {
            CameraIndex::Index(i) => *i,
            CameraIndex::String(_) => fallback_idx as u32,
        };
        devices.push(CameraDeviceInfo {
            index: idx,
            friendly_name: info.human_name(),
            symbolic_link: info.misc(),
        });
    }
    devices.sort_by_key(|d| d.index);
    Ok(devices)
}

fn resolve_live_camera_index(target: &CameraDeviceInfo) -> Option<CameraDeviceInfo> {
    let devices = enumerate_cameras().ok()?;

    if !target.symbolic_link.is_empty() {
        if let Some(found) = devices
            .iter()
            .find(|d| d.symbolic_link.eq_ignore_ascii_case(&target.symbolic_link))
        {
            return Some(found.clone());
        }
    }

    if let Some(found) = devices
        .iter()
        .find(|d| d.friendly_name == target.friendly_name && d.index == target.index)
    {
        return Some(found.clone());
    }

    if let Some(found) = devices
        .iter()
        .find(|d| d.friendly_name == target.friendly_name)
    {
        return Some(found.clone());
    }

    None
}

fn open_nokhwa_camera(device: &CameraDeviceInfo) -> Result<Camera, String> {
    let index = CameraIndex::Index(device.index);

    let format_attempts = [
        RequestedFormat::new::<RgbFormat>(RequestedFormatType::HighestResolution(
            Resolution::new(1920, 1080),
        )),
        RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate),
        RequestedFormat::new::<RgbFormat>(RequestedFormatType::None),
    ];

    let mut last_err = String::new();
    for requested in format_attempts {
        match Camera::new(index.clone(), requested) {
            Ok(mut cam) => match cam.open_stream() {
                Ok(()) => return Ok(cam),
                Err(e) => {
                    last_err = format!("ストリーム開始失敗: {e}");
                }
            },
            Err(e) => {
                last_err = format!("カメラオープン失敗: {e}");
            }
        }
    }

    Err(last_err)
}

fn make_preview_frame(width: u32, height: u32, rgb: &[u8], seq: u64) -> PreviewFrame {
    if width <= PREVIEW_MAX_WIDTH {
        return PreviewFrame {
            width,
            height,
            rgb: rgb.to_vec(),
            seq,
        };
    }

    let new_w = PREVIEW_MAX_WIDTH;
    let new_h = ((height as f64 * new_w as f64) / width as f64)
        .round()
        .max(1.0) as u32;

    if let Some(img) = ImageBuffer::<Rgb<u8>, &[u8]>::from_raw(width, height, rgb) {
        let small = resize(&img, new_w, new_h, FilterType::Triangle);
        return PreviewFrame {
            width: small.width(),
            height: small.height(),
            rgb: small.into_raw(),
            seq,
        };
    }

    PreviewFrame {
        width,
        height,
        rgb: rgb.to_vec(),
        seq,
    }
}

/// Drain buffered frames from the active stream for `duration` so sensor changes take effect,
/// updating the live preview along the way, and return the settled frame's mean luminance.
fn flush_frames_and_measure_luma(
    cam: &mut Camera,
    duration: Duration,
    shared: &CameraShared,
    preview_seq: &mut u64,
    last_preview_time: &mut Instant,
) -> Option<f32> {
    let start = Instant::now();
    let mut frames_read = 0u32;
    let mut last_luma = None;

    while start.elapsed() < duration || frames_read < 3 {
        if start.elapsed() > duration + Duration::from_millis(350) {
            break;
        }
        match cam.frame().and_then(|buf| buf.decode_image::<RgbFormat>()) {
            Ok(decoded) => {
                frames_read += 1;
                let width = decoded.width();
                let height = decoded.height();
                let raw_rgb = decoded.into_raw();
                last_luma = Some(compute_mean_luma(&raw_rgb));

                let now = Instant::now();
                if now.duration_since(*last_preview_time) >= PREVIEW_MIN_INTERVAL {
                    *preview_seq = preview_seq.wrapping_add(1);
                    let preview = make_preview_frame(width, height, &raw_rgb, *preview_seq);
                    if let Ok(mut p) = shared.latest_preview.lock() {
                        *p = Some(preview);
                    }
                    *last_preview_time = now;
                }

                let captured = CapturedFrame::new(width, height, raw_rgb);
                if let Ok(mut latest) = shared.latest_full.write() {
                    *latest = Some(captured);
                }
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(15));
            }
        }
    }

    last_luma
}

/// Calibrate manual exposure (and gain if supported) right after switching Auto -> Manual so
/// the locked brightness matches the pre-lock Auto brightness even on UVC drivers whose
/// `Get(Exposure)` returns a stale/dark default while in Auto mode.
#[allow(clippy::too_many_arguments)]
fn calibrate_locked_brightness(
    key: &DeviceMatchKey,
    target_luma: f32,
    params: &mut LockedCameraParams,
    ranges: &CameraControlRanges,
    cam: &mut Camera,
    shared: &CameraShared,
    preview_seq: &mut u64,
    last_preview_time: &mut Instant,
) {
    if target_luma < 3.0 {
        return;
    }

    let Some(mut cur_luma) = flush_frames_and_measure_luma(
        cam,
        EXPOSURE_SETTLE_DURATION,
        shared,
        preview_seq,
        last_preview_time,
    ) else {
        return;
    };

    log::info!(
        "Property lock calibration: target_luma={target_luma:.1}, initial_manual_luma={cur_luma:.1}"
    );

    if (cur_luma - target_luma).abs() <= LUMA_MATCH_TOLERANCE {
        return;
    }

    // 1. Calibrate Exposure steps (each +1 step roughly doubles brightness in log2 seconds).
    if let (Some(mut cur_exp), Some(exp_range)) = (params.exposure, ranges.exposure) {
        if exp_range.max > exp_range.min {
            let mut best_exp = cur_exp;
            let mut best_luma = cur_luma;
            let mut best_err = (cur_luma - target_luma).abs();
            let mut visited = vec![cur_exp];

            for _ in 0..5 {
                let ratio = target_luma.max(3.0) / cur_luma.max(3.0);
                let mut stop_delta = ratio.log2().round() as i32;
                if stop_delta == 0 {
                    stop_delta = if cur_luma < target_luma { 1 } else { -1 };
                }

                let mut candidate =
                    exp_range.clamp_step(cur_exp.saturating_add(stop_delta * exp_range.step));

                // If jump already visited, walk one step toward target brightness.
                if visited.contains(&candidate) {
                    let dir = if cur_luma < target_luma {
                        exp_range.step
                    } else {
                        -exp_range.step
                    };
                    candidate = exp_range.clamp_step(cur_exp.saturating_add(dir));
                    if visited.contains(&candidate) {
                        break;
                    }
                }

                visited.push(candidate);
                if !set_manual_param(key, ManualParamUpdate::Exposure(candidate)) {
                    break;
                }

                let Some(cand_luma) = flush_frames_and_measure_luma(
                    cam,
                    EXPOSURE_SETTLE_DURATION,
                    shared,
                    preview_seq,
                    last_preview_time,
                ) else {
                    break;
                };

                log::info!(
                    "Exposure calibration try exp={candidate} -> luma={cand_luma:.1} (target={target_luma:.1})"
                );

                let err = (cand_luma - target_luma).abs();
                cur_exp = candidate;
                cur_luma = cand_luma;

                if err < best_err {
                    best_exp = candidate;
                    best_luma = cand_luma;
                    best_err = err;
                }

                if best_err <= LUMA_MATCH_TOLERANCE {
                    break;
                }
            }

            if cur_exp != best_exp {
                let _ = set_manual_param(key, ManualParamUpdate::Exposure(best_exp));
                if let Some(settled) = flush_frames_and_measure_luma(
                    cam,
                    EXPOSURE_SETTLE_DURATION,
                    shared,
                    preview_seq,
                    last_preview_time,
                ) {
                    cur_luma = settled;
                } else {
                    cur_luma = best_luma;
                }
            } else {
                cur_luma = best_luma;
            }
            params.exposure = Some(best_exp);
        }
    }

    // 2. Fine-tune Gain if brightness still deviates significantly (bridges coarse 1-stop Exposure steps).
    if (cur_luma - target_luma).abs() > LUMA_MATCH_TOLERANCE {
        if let (Some(cur_gain), Some(gain_range)) = (params.gain, ranges.gain) {
            if gain_range.max > gain_range.min {
                let mut best_gain = cur_gain;
                let mut best_err = (cur_luma - target_luma).abs();
                let (mut lo, mut hi) = if cur_luma < target_luma {
                    (cur_gain, gain_range.max)
                } else {
                    (gain_range.min, cur_gain)
                };
                let mut applied_gain = cur_gain;

                for _ in 0..4 {
                    if hi - lo < gain_range.step {
                        break;
                    }
                    let mid = gain_range.clamp_step(lo + (hi - lo) / 2);
                    if mid == applied_gain {
                        break;
                    }
                    if !set_manual_param(key, ManualParamUpdate::Gain(mid)) {
                        break;
                    }
                    applied_gain = mid;

                    let Some(mid_luma) = flush_frames_and_measure_luma(
                        cam,
                        GAIN_SETTLE_DURATION,
                        shared,
                        preview_seq,
                        last_preview_time,
                    ) else {
                        break;
                    };

                    log::info!(
                        "Gain calibration try gain={mid} -> luma={mid_luma:.1} (target={target_luma:.1})"
                    );

                    let err = (mid_luma - target_luma).abs();
                    if err < best_err {
                        best_gain = mid;
                        best_err = err;
                    }
                    if err <= LUMA_MATCH_TOLERANCE {
                        break;
                    }

                    if mid_luma < target_luma {
                        lo = mid.saturating_add(gain_range.step).min(hi);
                    } else {
                        hi = mid.saturating_sub(gain_range.step).max(lo);
                    }
                }

                if applied_gain != best_gain {
                    let _ = set_manual_param(key, ManualParamUpdate::Gain(best_gain));
                    let _ = flush_frames_and_measure_luma(
                        cam,
                        GAIN_SETTLE_DURATION,
                        shared,
                        preview_seq,
                        last_preview_time,
                    );
                }
                params.gain = Some(best_gain);
            }
        }
    }
}

fn camera_thread_loop(rx: Receiver<CameraCommand>, shared: Arc<CameraShared>) {
    let mut selected_device: Option<CameraDeviceInfo> = None;
    let mut active_device: Option<CameraDeviceInfo> = None;
    let mut camera: Option<Camera> = None;
    let mut lock_enabled = false;
    let mut locked_params: Option<LockedCameraParams> = None;
    let mut control_ranges = CameraControlRanges::default();
    let mut reconnect_attempt = 0u32;
    let mut consecutive_errors = 0u32;
    let mut next_reconnect_at: Option<Instant> = None;
    let mut preview_seq = 0u64;
    let mut last_preview_time = Instant::now() - PREVIEW_MIN_INTERVAL;
    let mut fps_window_start = Instant::now();
    let mut fps_frame_count = 0u32;
    let mut current_fps = 0.0f32;

    loop {
        let mut shutdown = false;

        let handle_cmd = |cmd: CameraCommand,
                          selected_device: &mut Option<CameraDeviceInfo>,
                          active_device: &mut Option<CameraDeviceInfo>,
                          camera: &mut Option<Camera>,
                          lock_enabled: &mut bool,
                          locked_params: &mut Option<LockedCameraParams>,
                          control_ranges: &mut CameraControlRanges,
                          reconnect_attempt: &mut u32,
                          consecutive_errors: &mut u32,
                          next_reconnect_at: &mut Option<Instant>,
                          preview_seq: &mut u64,
                          last_preview_time: &mut Instant,
                          shutdown: &mut bool| {
            match cmd {
                CameraCommand::SelectDevice(new_dev) => {
                    *camera = None;
                    *active_device = None;
                    *locked_params = None;
                    *control_ranges = CameraControlRanges::default();
                    *reconnect_attempt = 0;
                    *consecutive_errors = 0;
                    *next_reconnect_at = None;
                    shared.clear_frames();
                    if let Ok(mut p) = shared.latest_preview.lock() {
                        *p = None;
                    }

                    *selected_device = new_dev;
                    if selected_device.is_none() {
                        shared.set_state(CameraConnectionState::Idle);
                        shared.update_lock_snapshot(|s| {
                            s.calibrating = false;
                            s.note = None;
                            s.params = LockedCameraParams::default();
                            s.ranges = CameraControlRanges::default();
                        });
                    } else {
                        shared.set_state(CameraConnectionState::Connecting);
                    }
                }
                CameraCommand::SetPropertyLock(enabled) => {
                    *lock_enabled = enabled;
                    if let Some(dev) = active_device.as_ref().or(selected_device.as_ref()) {
                        let key = dev.match_key();
                        if enabled {
                            let pre_lock_luma = shared.current_luma();
                            shared.update_lock_snapshot(|s| {
                                s.locked = true;
                                s.calibrating = true;
                                s.note = Some("現在の明るさに合わせてロック調整中...".to_string());
                            });

                            let mut outcome = lock_current_params(&key);
                            if let (Some(target_luma), Some(cam)) =
                                (pre_lock_luma, camera.as_mut())
                            {
                                calibrate_locked_brightness(
                                    &key,
                                    target_luma,
                                    &mut outcome.params,
                                    &outcome.ranges,
                                    cam,
                                    &shared,
                                    preview_seq,
                                    last_preview_time,
                                );
                                outcome.summary = outcome.params.to_string();
                            }

                            *control_ranges = outcome.ranges.clone();
                            *locked_params = Some(outcome.params.clone());
                            shared.update_lock_snapshot(|s| {
                                s.locked = true;
                                s.calibrating = false;
                                s.note = Some(outcome.summary);
                                s.params = outcome.params;
                                s.ranges = outcome.ranges;
                            });
                        } else {
                            let note = unlock_params_to_auto(&key);
                            let (cur_params, cur_ranges) = read_current_params_and_ranges(&key);
                            *control_ranges = cur_ranges.clone();
                            *locked_params = None;
                            shared.update_lock_snapshot(|s| {
                                s.locked = false;
                                s.calibrating = false;
                                s.note = Some(note);
                                s.params = cur_params;
                                s.ranges = cur_ranges;
                            });
                        }
                    } else if !enabled {
                        *locked_params = None;
                        shared.update_lock_snapshot(|s| {
                            s.locked = false;
                            s.calibrating = false;
                            s.note = None;
                            s.params = LockedCameraParams::default();
                        });
                    }
                }
                CameraCommand::SetManualParam(update) => {
                    if *lock_enabled {
                        if let Some(dev) = active_device.as_ref().or(selected_device.as_ref()) {
                            let key = dev.match_key();
                            if set_manual_param(&key, update) {
                                let params =
                                    locked_params.get_or_insert_with(LockedCameraParams::default);
                                match update {
                                    ManualParamUpdate::Exposure(v) => params.exposure = Some(v),
                                    ManualParamUpdate::Gain(v) => params.gain = Some(v),
                                    ManualParamUpdate::Focus(v) => params.focus = Some(v),
                                    ManualParamUpdate::WhiteBalance(v) => {
                                        params.white_balance = Some(v)
                                    }
                                }
                                let cloned = params.clone();
                                let summary = cloned.to_string();
                                shared.update_lock_snapshot(|s| {
                                    s.params = cloned;
                                    s.note = Some(summary);
                                });
                            }
                        }
                    }
                }
                CameraCommand::Shutdown => {
                    *shutdown = true;
                }
            }
        };

        if selected_device.is_none() {
            match rx.recv() {
                Ok(cmd) => handle_cmd(
                    cmd,
                    &mut selected_device,
                    &mut active_device,
                    &mut camera,
                    &mut lock_enabled,
                    &mut locked_params,
                    &mut control_ranges,
                    &mut reconnect_attempt,
                    &mut consecutive_errors,
                    &mut next_reconnect_at,
                    &mut preview_seq,
                    &mut last_preview_time,
                    &mut shutdown,
                ),
                Err(_) => break,
            }
        } else {
            while let Ok(cmd) = rx.try_recv() {
                handle_cmd(
                    cmd,
                    &mut selected_device,
                    &mut active_device,
                    &mut camera,
                    &mut lock_enabled,
                    &mut locked_params,
                    &mut control_ranges,
                    &mut reconnect_attempt,
                    &mut consecutive_errors,
                    &mut next_reconnect_at,
                    &mut preview_seq,
                    &mut last_preview_time,
                    &mut shutdown,
                );
                if shutdown {
                    break;
                }
            }
        }

        if shutdown {
            break;
        }

        let Some(target_dev) = selected_device.clone() else {
            continue;
        };

        // Open / reconnect camera if not currently streaming.
        if camera.is_none() {
            if let Some(when) = next_reconnect_at {
                if Instant::now() < when {
                    thread::sleep(Duration::from_millis(40));
                    continue;
                }
            }

            let resolved = resolve_live_camera_index(&target_dev);
            let open_result = match resolved {
                Some(live_dev) => match open_nokhwa_camera(&live_dev) {
                    Ok(cam) => Ok((live_dev, cam)),
                    Err(e) => Err(e),
                },
                None => Err("デバイスが検出されません（USB切断中）".to_string()),
            };

            match open_result {
                Ok((live_dev, mut cam)) => {
                    log::info!(
                        "Camera connected: {} (index {})",
                        live_dev.friendly_name,
                        live_dev.index
                    );
                    let res = cam.resolution();
                    let was_reconnect = reconnect_attempt > 0;
                    reconnect_attempt = 0;
                    consecutive_errors = 0;
                    next_reconnect_at = None;
                    fps_window_start = Instant::now();
                    fps_frame_count = 0;
                    current_fps = 0.0;

                    if lock_enabled {
                        let key = live_dev.match_key();
                        let outcome = if was_reconnect {
                            if let Some(saved) = locked_params.as_ref() {
                                reapply_locked_params(&key, saved)
                            } else {
                                lock_current_params(&key)
                            }
                        } else {
                            // Let auto-exposure warm up briefly, then calibrate lock to live brightness.
                            let warm_luma = flush_frames_and_measure_luma(
                                &mut cam,
                                Duration::from_millis(300),
                                &shared,
                                &mut preview_seq,
                                &mut last_preview_time,
                            );
                            let mut outcome = lock_current_params(&key);
                            if let Some(target_luma) = warm_luma {
                                calibrate_locked_brightness(
                                    &key,
                                    target_luma,
                                    &mut outcome.params,
                                    &outcome.ranges,
                                    &mut cam,
                                    &shared,
                                    &mut preview_seq,
                                    &mut last_preview_time,
                                );
                                outcome.summary = outcome.params.to_string();
                            }
                            outcome
                        };
                        control_ranges = outcome.ranges.clone();
                        locked_params = Some(outcome.params.clone());
                        shared.update_lock_snapshot(|s| {
                            s.locked = true;
                            s.calibrating = false;
                            s.note = Some(outcome.summary);
                            s.params = outcome.params;
                            s.ranges = outcome.ranges;
                        });
                    } else {
                        let key = live_dev.match_key();
                        let (cur_params, cur_ranges) = read_current_params_and_ranges(&key);
                        control_ranges = cur_ranges.clone();
                        shared.update_lock_snapshot(|s| {
                            s.locked = false;
                            s.calibrating = false;
                            s.note = Some("自動モード".to_string());
                            s.params = cur_params;
                            s.ranges = cur_ranges;
                        });
                    }

                    active_device = Some(live_dev);
                    camera = Some(cam);
                    shared.set_state(CameraConnectionState::Streaming {
                        width: res.width(),
                        height: res.height(),
                        fps: 0.0,
                    });
                }
                Err(err_msg) => {
                    reconnect_attempt = reconnect_attempt.saturating_add(1);
                    shared.clear_frames();
                    shared.set_state(CameraConnectionState::Reconnecting {
                        attempt: reconnect_attempt,
                        message: err_msg,
                    });
                    next_reconnect_at = Some(Instant::now() + RECONNECT_INTERVAL);
                }
            }
            continue;
        }

        let frame_res = if let Some(cam) = camera.as_mut() {
            cam.frame().and_then(|buf| buf.decode_image::<RgbFormat>())
        } else {
            continue;
        };

        match frame_res {
            Ok(decoded) => {
                consecutive_errors = 0;
                let width = decoded.width();
                let height = decoded.height();
                let raw_rgb = decoded.into_raw();

                let now = Instant::now();
                if now.duration_since(last_preview_time) >= PREVIEW_MIN_INTERVAL {
                    preview_seq = preview_seq.wrapping_add(1);
                    let preview = make_preview_frame(width, height, &raw_rgb, preview_seq);
                    if let Ok(mut p) = shared.latest_preview.lock() {
                        *p = Some(preview);
                    }
                    last_preview_time = now;
                }

                let captured = CapturedFrame::new(width, height, raw_rgb);
                if let Ok(mut latest) = shared.latest_full.write() {
                    *latest = Some(captured);
                }

                fps_frame_count += 1;
                let elapsed = now.duration_since(fps_window_start);
                if elapsed >= Duration::from_secs(1) {
                    current_fps = fps_frame_count as f32 / elapsed.as_secs_f32();
                    fps_window_start = now;
                    fps_frame_count = 0;
                }
                shared.set_state(CameraConnectionState::Streaming {
                    width,
                    height,
                    fps: current_fps,
                });
            }
            Err(e) => {
                consecutive_errors += 1;
                log::warn!(
                    "Frame capture error ({}/{}): {e}",
                    consecutive_errors,
                    CONSECUTIVE_ERROR_THRESHOLD
                );
                if consecutive_errors >= CONSECUTIVE_ERROR_THRESHOLD {
                    camera = None;
                    active_device = None;
                    shared.clear_frames();
                    reconnect_attempt = reconnect_attempt.saturating_add(1);
                    shared.set_state(CameraConnectionState::Reconnecting {
                        attempt: reconnect_attempt,
                        message: format!("映像取得エラー: {e}"),
                    });
                    next_reconnect_at = Some(Instant::now() + RECONNECT_INTERVAL);
                } else {
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    drop(camera);
    shared.clear_frames();
}
