use crate::config::build_capture_path;
use crossbeam_channel::{unbounded, Sender};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{resize, FilterType};
use image::{ImageBuffer, Rgb};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const MAX_LONG_EDGE_PX: u32 = 1280;
pub const JPEG_QUALITY: u8 = 92;

#[derive(Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Arc<Vec<u8>>,
}

impl CapturedFrame {
    pub fn new(width: u32, height: u32, rgb: Vec<u8>) -> Self {
        Self {
            width,
            height,
            rgb: Arc::new(rgb),
        }
    }
}

pub struct SaveJob {
    pub frame: CapturedFrame,
    pub save_dir: PathBuf,
    pub session_prefix: String,
    pub sequence_1based: u32,
    pub resize_max_1280: bool,
}

#[derive(Debug, Default)]
pub struct SaverStats {
    pub saved_count: AtomicU64,
    pub failed_count: AtomicU64,
    pub pending_count: AtomicUsize,
    pub last_error: Mutex<Option<String>>,
    pub last_saved_path: Mutex<Option<PathBuf>>,
}

impl SaverStats {
    pub fn reset(&self) {
        self.saved_count.store(0, Ordering::Relaxed);
        self.failed_count.store(0, Ordering::Relaxed);
        if let Ok(mut err) = self.last_error.lock() {
            *err = None;
        }
        if let Ok(mut path) = self.last_saved_path.lock() {
            *path = None;
        }
    }

    pub fn last_error_message(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }
}

pub struct SaveWorker {
    tx: Option<Sender<SaveJob>>,
    stats: Arc<SaverStats>,
    join_handle: Option<JoinHandle<()>>,
}

impl SaveWorker {
    pub fn new() -> Self {
        let (tx, rx) = unbounded::<SaveJob>();
        let stats = Arc::new(SaverStats::default());
        let worker_stats = Arc::clone(&stats);

        let join_handle = thread::Builder::new()
            .name("image-save-worker".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match save_frame_to_disk(&job) {
                        Ok(path) => {
                            worker_stats.saved_count.fetch_add(1, Ordering::Relaxed);
                            if let Ok(mut last) = worker_stats.last_saved_path.lock() {
                                *last = Some(path);
                            }
                        }
                        Err(e) => {
                            log::error!("Failed to save frame #{}: {e}", job.sequence_1based);
                            worker_stats.failed_count.fetch_add(1, Ordering::Relaxed);
                            if let Ok(mut err) = worker_stats.last_error.lock() {
                                *err = Some(e);
                            }
                        }
                    }
                    worker_stats.pending_count.fetch_sub(1, Ordering::Relaxed);
                }
            })
            .expect("failed to spawn save worker thread");

        Self {
            tx: Some(tx),
            stats,
            join_handle: Some(join_handle),
        }
    }

    pub fn stats(&self) -> Arc<SaverStats> {
        Arc::clone(&self.stats)
    }

    pub fn submit(&self, job: SaveJob) -> Result<(), String> {
        let Some(tx) = &self.tx else {
            return Err("Save worker is shut down".to_string());
        };
        self.stats.pending_count.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = tx.send(job) {
            self.stats.pending_count.fetch_sub(1, Ordering::Relaxed);
            return Err(format!("Failed to queue save job: {e}"));
        }
        Ok(())
    }
}

impl Drop for SaveWorker {
    fn drop(&mut self) {
        // Close sender so worker finishes draining queued jobs and exits cleanly.
        self.tx.take();
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Compute target dimensions if the longer side exceeds `max_long_edge`.
/// Returns `None` if neither side exceeds `max_long_edge` (no upscaling).
pub fn compute_resized_dimensions(
    width: u32,
    height: u32,
    max_long_edge: u32,
) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || max_long_edge == 0 {
        return None;
    }
    if width <= max_long_edge && height <= max_long_edge {
        return None;
    }

    if width >= height {
        let new_w = max_long_edge;
        let new_h = ((height as f64 * max_long_edge as f64) / width as f64)
            .round()
            .max(1.0) as u32;
        Some((new_w, new_h))
    } else {
        let new_h = max_long_edge;
        let new_w = ((width as f64 * max_long_edge as f64) / height as f64)
            .round()
            .max(1.0) as u32;
        Some((new_w, new_h))
    }
}

pub fn save_frame_to_disk(job: &SaveJob) -> Result<PathBuf, String> {
    let dest = build_capture_path(&job.save_dir, &job.session_prefix, job.sequence_1based);

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!("保存先フォルダの作成に失敗しました ({}): {e}", parent.display())
        })?;
    }

    let expected_len = (job.frame.width as usize)
        .checked_mul(job.frame.height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| "画像サイズオーバーフロー".to_string())?;

    if job.frame.rgb.len() != expected_len {
        return Err(format!(
            "フレームバッファサイズ不一致: got {}, expected {}",
            job.frame.rgb.len(),
            expected_len
        ));
    }

    let src_img: ImageBuffer<Rgb<u8>, &[u8]> =
        ImageBuffer::from_raw(job.frame.width, job.frame.height, job.frame.rgb.as_slice())
            .ok_or_else(|| "RGB画像の構築に失敗しました".to_string())?;

    let file = File::create(&dest)
        .map_err(|e| format!("ファイル作成に失敗しました ({}): {e}", dest.display()))?;
    let mut writer = BufWriter::new(file);
    let mut encoder = JpegEncoder::new_with_quality(&mut writer, JPEG_QUALITY);

    if job.resize_max_1280 {
        if let Some((new_w, new_h)) =
            compute_resized_dimensions(job.frame.width, job.frame.height, MAX_LONG_EDGE_PX)
        {
            let resized = resize(&src_img, new_w, new_h, FilterType::Lanczos3);
            encoder
                .encode(
                    resized.as_raw(),
                    resized.width(),
                    resized.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|e| format!("JPEGエンコード失敗: {e}"))?;
            return Ok(dest);
        }
    }

    encoder
        .encode(
            src_img.as_raw(),
            src_img.width(),
            src_img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("JPEGエンコード失敗: {e}"))?;

    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_dimensions_landscape_portrait_and_small() {
        // Landscape > 1280
        assert_eq!(compute_resized_dimensions(1920, 1080, 1280), Some((1280, 720)));
        assert_eq!(compute_resized_dimensions(2560, 1440, 1280), Some((1280, 720)));

        // Portrait > 1280
        assert_eq!(compute_resized_dimensions(1080, 1920, 1280), Some((720, 1280)));

        // Already <= 1280 (must not upscale)
        assert_eq!(compute_resized_dimensions(1280, 720, 1280), None);
        assert_eq!(compute_resized_dimensions(640, 480, 1280), None);
    }

    #[test]
    fn save_frame_creates_dir_and_resizes_jpeg() {
        let temp_dir = std::env::temp_dir().join(format!(
            "interval_camera_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);

        let w = 1600u32;
        let h = 900u32;
        let rgb = vec![120u8; (w * h * 3) as usize];
        let job = SaveJob {
            frame: CapturedFrame::new(w, h, rgb),
            save_dir: temp_dir.clone(),
            session_prefix: "202612092218".to_string(),
            sequence_1based: 1,
            resize_max_1280: true,
        };

        let out_path = save_frame_to_disk(&job).expect("save should succeed");
        assert!(out_path.exists());
        assert_eq!(out_path, temp_dir.join("202612092218-00001.jpg"));

        let decoded = image::open(&out_path).expect("saved jpeg should decode");
        assert_eq!(decoded.width(), 1280);
        assert_eq!(decoded.height(), 720);

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
