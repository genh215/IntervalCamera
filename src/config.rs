use chrono::{DateTime, Local};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntervalUnit {
    Seconds,
    Minutes,
    Hours,
}

impl IntervalUnit {
    pub const ALL: [Self; 3] = [Self::Seconds, Self::Minutes, Self::Hours];

    pub fn label(self) -> &'static str {
        match self {
            Self::Seconds => "秒",
            Self::Minutes => "分",
            Self::Hours => "時",
        }
    }

    pub fn to_duration(self, value: u64) -> Option<Duration> {
        if value == 0 {
            return None;
        }
        let secs = match self {
            Self::Seconds => value,
            Self::Minutes => value.checked_mul(60)?,
            Self::Hours => value.checked_mul(3600)?,
        };
        Some(Duration::from_secs(secs))
    }
}

#[derive(Debug, Clone)]
pub struct CaptureSettings {
    pub interval_value: u64,
    pub interval_unit: IntervalUnit,
    pub target_count: u32,
    pub resize_max_1280: bool,
    pub save_dir: PathBuf,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            interval_value: 10,
            interval_unit: IntervalUnit::Seconds,
            target_count: 100,
            resize_max_1280: true,
            save_dir: default_save_dir(),
        }
    }
}

impl CaptureSettings {
    pub fn interval_duration(&self) -> Option<Duration> {
        self.interval_unit.to_duration(self.interval_value)
    }
}

pub fn default_save_dir() -> PathBuf {
    if let Some(user_dirs) = directories::UserDirs::new() {
        if let Some(pic_dir) = user_dirs.picture_dir() {
            return pic_dir.join("IntervalCamera");
        }
    }
    PathBuf::from("Capture")
}

/// Format session start timestamp as `yyyymmddhhmm` (local time).
pub fn format_session_prefix(start_time: DateTime<Local>) -> String {
    start_time.format("%Y%m%d%H%M").to_string()
}

/// Build destination file path: `<base_dir>/<yyyymmddhhmm>-<00001>.jpg`.
pub fn build_capture_path(
    base_dir: &Path,
    session_prefix: &str,
    sequence_1based: u32,
) -> PathBuf {
    base_dir.join(format!("{session_prefix}-{sequence_1based:05}.jpg"))
}

/// Format countdown until next capture as `MM:SS.d` (or `HH:MM:SS.d` when >= 1 hour).
pub fn format_countdown(duration: Duration) -> String {
    let total_tenths = (duration.as_millis() / 100) as u64;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let secs = total_secs % 60;
    let total_mins = total_secs / 60;
    let mins = total_mins % 60;
    let hours = total_mins / 60;

    if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}.{tenths}")
    } else {
        format!("{mins:02}:{secs:02}.{tenths}")
    }
}

/// Format overall remaining duration in Japanese (e.g., `14分10秒`, `1時間05分10秒`, `45秒`).
pub fn format_remaining_jp(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;

    if hours > 0 {
        format!("{hours}時間{mins:02}分{secs:02}秒")
    } else if mins > 0 {
        format!("{mins}分{secs:02}秒")
    } else {
        format!("{secs}秒")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn interval_unit_duration_conversion() {
        assert_eq!(IntervalUnit::Seconds.to_duration(0), None);
        assert_eq!(
            IntervalUnit::Seconds.to_duration(10),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            IntervalUnit::Minutes.to_duration(2),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            IntervalUnit::Hours.to_duration(1),
            Some(Duration::from_secs(3600))
        );
    }

    #[test]
    fn session_prefix_and_capture_path() {
        let dt = Local.with_ymd_and_hms(2026, 12, 9, 22, 18, 45).unwrap();
        let prefix = format_session_prefix(dt);
        assert_eq!(prefix, "202612092218");

        let base = Path::new("C:/Pictures/Capture");
        let p1 = build_capture_path(base, &prefix, 1);
        let p2 = build_capture_path(base, &prefix, 123);

        assert_eq!(p1, base.join("202612092218-00001.jpg"));
        assert_eq!(p2, base.join("202612092218-00123.jpg"));
    }

    #[test]
    fn countdown_and_remaining_formatting() {
        assert_eq!(format_countdown(Duration::from_millis(9450)), "00:09.4");
        assert_eq!(format_countdown(Duration::from_millis(3661200)), "01:01:01.2");
        assert_eq!(format_remaining_jp(Duration::from_secs(45)), "45秒");
        assert_eq!(format_remaining_jp(Duration::from_secs(850)), "14分10秒");
        assert_eq!(
            format_remaining_jp(Duration::from_secs(3910)),
            "1時間05分10秒"
        );
    }
}
