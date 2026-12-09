use crate::config::format_session_prefix;
use crate::saver::{CapturedFrame, SaveJob, SaveWorker};
use chrono::{DateTime, Duration as ChronoDuration, Local};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub type FrameProvider = Arc<dyn Fn() -> Option<CapturedFrame> + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct SchedulerStatus {
    pub is_running: bool,
    pub session_prefix: String,
    pub start_time: Option<DateTime<Local>>,
    pub next_shot_time: Option<DateTime<Local>>,
    pub estimated_end_time: Option<DateTime<Local>>,
    pub completed_shots: u32,
    pub target_count: u32,
    pub missed_frames: u32,
    pub finished_normally: bool,
    pub stopped_by_user: bool,
    pub last_stopped_shots: u32,
    pub last_warning: Option<String>,
}

pub struct SchedulerRequest {
    pub interval: Duration,
    pub target_count: u32,
    pub resize_max_1280: bool,
    pub save_dir: PathBuf,
    pub provider: FrameProvider,
}

pub struct IntervalScheduler {
    stop_flag: Arc<AtomicBool>,
    status: Arc<Mutex<SchedulerStatus>>,
    join_handle: Option<JoinHandle<()>>,
}

impl IntervalScheduler {
    pub fn new() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            status: Arc::new(Mutex::new(SchedulerStatus::default())),
            join_handle: None,
        }
    }

    pub fn status_snapshot(&self) -> SchedulerStatus {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn is_running(&self) -> bool {
        self.status
            .lock()
            .map(|g| g.is_running)
            .unwrap_or(false)
    }

    pub fn start(
        &mut self,
        req: SchedulerRequest,
        save_worker: Arc<SaveWorker>,
    ) -> Result<(), String> {
        self.stop();

        if req.target_count == 0 {
            return Err("撮影枚数は1以上を指定してください。".to_string());
        }
        if req.interval.is_zero() {
            return Err("撮影間隔は1以上を指定してください。".to_string());
        }

        let start_time = Local::now();
        let session_prefix = format_session_prefix(start_time);
        let interval_chrono = ChronoDuration::from_std(req.interval)
            .map_err(|_| "撮影間隔が大きすぎます。".to_string())?;
        let estimated_end_time =
            compute_target_time(start_time, interval_chrono, req.target_count - 1);

        let stop_flag = Arc::new(AtomicBool::new(false));
        self.stop_flag = Arc::clone(&stop_flag);

        {
            let mut st = self.status.lock().unwrap();
            *st = SchedulerStatus {
                is_running: true,
                session_prefix: session_prefix.clone(),
                start_time: Some(start_time),
                next_shot_time: Some(start_time),
                estimated_end_time: Some(estimated_end_time),
                completed_shots: 0,
                target_count: req.target_count,
                missed_frames: 0,
                finished_normally: false,
                stopped_by_user: false,
                last_stopped_shots: 0,
                last_warning: None,
            };
        }

        let status = Arc::clone(&self.status);

        let handle = thread::Builder::new()
            .name("interval-scheduler".to_string())
            .spawn(move || {
                run_schedule_loop(
                    start_time,
                    session_prefix,
                    interval_chrono,
                    req,
                    save_worker,
                    stop_flag,
                    status,
                );
            })
            .map_err(|e| format!("スケジューラスレッドの起動に失敗しました: {e}"))?;

        self.join_handle = Some(handle);
        Ok(())
    }

    pub fn stop(&mut self) {
        let was_running = self.is_running();
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
        if let Ok(mut st) = self.status.lock() {
            if was_running && !st.finished_normally {
                st.last_stopped_shots = st.completed_shots;
                st.stopped_by_user = true;
                st.completed_shots = 0;
                st.target_count = 0;
            }
            st.is_running = false;
            st.next_shot_time = None;
            st.start_time = None;
            st.estimated_end_time = None;
        }
    }
}

impl Drop for IntervalScheduler {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Strictly compute $T_n = T_0 + n \times \text{Interval}$ relative to start wall clock $T_0$.
pub fn compute_target_time(
    start_time: DateTime<Local>,
    interval: ChronoDuration,
    shot_index_0based: u32,
) -> DateTime<Local> {
    start_time + interval * (shot_index_0based as i32)
}

fn wait_until_wall_time(target: DateTime<Local>, stop_flag: &AtomicBool) -> bool {
    loop {
        if stop_flag.load(Ordering::Relaxed) {
            return false;
        }

        let now = Local::now();
        let remaining = target.signed_duration_since(now);
        if remaining <= ChronoDuration::zero() {
            return true;
        }

        if remaining > ChronoDuration::milliseconds(40) {
            let sleep_ms = (remaining.num_milliseconds() - 20).clamp(1, 30) as u64;
            thread::sleep(Duration::from_millis(sleep_ms));
        } else if remaining > ChronoDuration::milliseconds(2) {
            thread::sleep(Duration::from_millis(1));
        } else {
            // Sub-2ms precision sync with system wall clock.
            std::hint::spin_loop();
        }
    }
}

fn run_schedule_loop(
    start_time: DateTime<Local>,
    session_prefix: String,
    interval: ChronoDuration,
    req: SchedulerRequest,
    save_worker: Arc<SaveWorker>,
    stop_flag: Arc<AtomicBool>,
    status: Arc<Mutex<SchedulerStatus>>,
) {
    let mut completed_all = true;

    for n in 0..req.target_count {
        let target_time = compute_target_time(start_time, interval, n);
        if let Ok(mut st) = status.lock() {
            st.next_shot_time = Some(target_time);
        }

        if !wait_until_wall_time(target_time, &stop_flag) {
            completed_all = false;
            break;
        }

        if stop_flag.load(Ordering::Relaxed) {
            completed_all = false;
            break;
        }

        let sequence_1based = n + 1;
        let mut warning: Option<String> = None;
        let mut missed_this_tick = 0u32;

        if let Some(frame) = (req.provider)() {
            let job = SaveJob {
                frame,
                save_dir: req.save_dir.clone(),
                session_prefix: session_prefix.clone(),
                sequence_1based,
                resize_max_1280: req.resize_max_1280,
            };
            if let Err(e) = save_worker.submit(job) {
                warning = Some(e);
            }
        } else {
            missed_this_tick = 1;
            warning = Some(format!(
                "カメラのフレーム取得待機中（再接続中または未準備）のため #{sequence_1based} をスキップしました"
            ));
        }

        if let Ok(mut st) = status.lock() {
            st.completed_shots = sequence_1based;
            st.missed_frames += missed_this_tick;
            if warning.is_some() {
                st.last_warning = warning;
            }
            if sequence_1based < req.target_count {
                st.next_shot_time = Some(compute_target_time(start_time, interval, n + 1));
            } else {
                st.next_shot_time = None;
            }
        }
    }

    if let Ok(mut st) = status.lock() {
        st.is_running = false;
        st.next_shot_time = None;
        st.finished_normally = completed_all;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;

    #[test]
    fn target_times_do_not_drift() {
        let t0 = Local.with_ymd_and_hms(2026, 12, 9, 22, 0, 0).unwrap();
        let interval = ChronoDuration::seconds(10);

        assert_eq!(compute_target_time(t0, interval, 0), t0);
        assert_eq!(
            compute_target_time(t0, interval, 1),
            Local.with_ymd_and_hms(2026, 12, 9, 22, 0, 10).unwrap()
        );
        assert_eq!(
            compute_target_time(t0, interval, 60),
            Local.with_ymd_and_hms(2026, 12, 9, 22, 10, 0).unwrap()
        );
    }

    #[test]
    fn scheduler_captures_exact_count_and_stops() {
        let temp_dir = std::env::temp_dir().join(format!(
            "interval_scheduler_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);

        let save_worker = Arc::new(SaveWorker::new());
        let mut scheduler = IntervalScheduler::new();

        let dummy_frame = CapturedFrame::new(32, 24, vec![200u8; 32 * 24 * 3]);
        let provider: FrameProvider = Arc::new(move || Some(dummy_frame.clone()));

        let req = SchedulerRequest {
            interval: Duration::from_millis(120),
            target_count: 3,
            resize_max_1280: false,
            save_dir: temp_dir.clone(),
            provider,
        };

        scheduler
            .start(req, Arc::clone(&save_worker))
            .expect("scheduler start should succeed");

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while scheduler.is_running() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }

        let snap = scheduler.status_snapshot();
        assert!(!snap.is_running);
        assert!(snap.finished_normally);
        assert_eq!(snap.completed_shots, 3);

        // Wait for saver to drain
        let drain_deadline = std::time::Instant::now() + Duration::from_secs(3);
        while save_worker.stats().pending_count.load(Ordering::Relaxed) > 0
            && std::time::Instant::now() < drain_deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(save_worker.stats().saved_count.load(Ordering::Relaxed), 3);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn stop_resets_progress_counters_to_zero() {
        let temp_dir = std::env::temp_dir().join(format!(
            "interval_scheduler_stop_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);

        let save_worker = Arc::new(SaveWorker::new());
        let mut scheduler = IntervalScheduler::new();

        let dummy_frame = CapturedFrame::new(32, 24, vec![180u8; 32 * 24 * 3]);
        let provider: FrameProvider = Arc::new(move || Some(dummy_frame.clone()));

        let req = SchedulerRequest {
            interval: Duration::from_secs(60),
            target_count: 100,
            resize_max_1280: false,
            save_dir: temp_dir.clone(),
            provider,
        };

        scheduler
            .start(req, Arc::clone(&save_worker))
            .expect("scheduler start should succeed");

        // Wait until first immediate shot completes.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while scheduler.status_snapshot().completed_shots < 1
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(scheduler.status_snapshot().completed_shots, 1);

        // Stopping must reset live progress back to 0 so idle progress bar shows 0%.
        scheduler.stop();
        let snap = scheduler.status_snapshot();
        assert!(!snap.is_running);
        assert!(!snap.finished_normally);
        assert!(snap.stopped_by_user);
        assert_eq!(snap.last_stopped_shots, 1);
        assert_eq!(snap.completed_shots, 0);
        assert_eq!(snap.target_count, 0);

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
