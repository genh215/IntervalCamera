use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlRange {
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
}

impl ControlRange {
    pub fn clamp_step(self, value: i32) -> i32 {
        let clamped = value.clamp(self.min, self.max);
        let step = self.step.max(1);
        let offset = clamped - self.min;
        let snapped = self.min + (offset / step) * step;
        snapped.clamp(self.min, self.max)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CameraControlRanges {
    pub exposure: Option<ControlRange>,
    pub gain: Option<ControlRange>,
    pub focus: Option<ControlRange>,
    pub white_balance: Option<ControlRange>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockedCameraParams {
    pub exposure: Option<i32>,
    pub gain: Option<i32>,
    pub focus: Option<i32>,
    pub white_balance: Option<i32>,
}

impl LockedCameraParams {
    pub fn is_empty(&self) -> bool {
        self.exposure.is_none()
            && self.gain.is_none()
            && self.focus.is_none()
            && self.white_balance.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualParamUpdate {
    Exposure(i32),
    Gain(i32),
    Focus(i32),
    WhiteBalance(i32),
}

#[derive(Debug, Clone)]
pub struct DeviceMatchKey {
    pub index: u32,
    pub friendly_name: String,
    pub symbolic_link: String,
}

#[derive(Debug, Clone)]
pub struct LockOutcome {
    pub params: LockedCameraParams,
    pub ranges: CameraControlRanges,
    pub summary: String,
}

impl fmt::Display for LockedCameraParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if let Some(v) = self.exposure {
            parts.push(format!("露出:{v}"));
        }
        if let Some(v) = self.gain {
            parts.push(format!("ゲイン:{v}"));
        }
        if let Some(v) = self.focus {
            parts.push(format!("フォーカス:{v}"));
        }
        if let Some(v) = self.white_balance {
            parts.push(format!("WB:{v}"));
        }
        if parts.is_empty() {
            write!(f, "ロック対応項目なし")
        } else {
            write!(f, "ロック中 ({})", parts.join(", "))
        }
    }
}

/// Compute average perceptual luminance (0.0..=255.0) of an RGB24 frame using fast striding.
pub fn compute_mean_luma(rgb: &[u8]) -> f32 {
    let pixel_count = rgb.len() / 3;
    if pixel_count == 0 {
        return 0.0;
    }
    // Sample up to ~16k pixels evenly across the image for microsecond performance.
    let stride_pixels = (pixel_count / 16_384).max(1);
    let step_bytes = stride_pixels * 3;
    let mut sum = 0.0f64;
    let mut samples = 0u64;

    let mut idx = 0usize;
    while idx + 2 < rgb.len() {
        let r = rgb[idx] as f64;
        let g = rgb[idx + 1] as f64;
        let b = rgb[idx + 2] as f64;
        sum += 0.299 * r + 0.587 * g + 0.114 * b;
        samples += 1;
        idx += step_bytes;
    }

    if samples == 0 {
        0.0
    } else {
        (sum / samples as f64) as f32
    }
}

#[cfg(windows)]
mod win_impl {
    use super::{
        CameraControlRanges, ControlRange, DeviceMatchKey, LockOutcome, LockedCameraParams,
        ManualParamUpdate,
    };
    use windows::core::{Interface, PWSTR};
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::Media::DirectShow::{
        CameraControl_Exposure, CameraControl_Flags_Auto, CameraControl_Flags_Manual,
        CameraControl_Focus, IAMCameraControl, IAMVideoProcAmp, VideoProcAmp_Flags_Auto,
        VideoProcAmp_Flags_Manual, VideoProcAmp_Gain, VideoProcAmp_WhiteBalance,
    };
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFAttributes, IMFMediaSource, MFCreateAttributes, MFEnumDeviceSources,
        MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_VERSION,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
    };

    struct ComMfGuard {
        com_initialized: bool,
        mf_initialized: bool,
    }

    impl ComMfGuard {
        fn new() -> Result<Self, String> {
            unsafe {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                let com_initialized = if hr.is_ok() {
                    true
                } else if hr == RPC_E_CHANGED_MODE {
                    false
                } else {
                    return Err(format!("COM初期化失敗: {hr:?}"));
                };

                if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                    if com_initialized {
                        CoUninitialize();
                    }
                    return Err(format!("MFStartup失敗: {e}"));
                }

                Ok(Self {
                    com_initialized,
                    mf_initialized: true,
                })
            }
        }
    }

    impl Drop for ComMfGuard {
        fn drop(&mut self) {
            unsafe {
                if self.mf_initialized {
                    let _ = MFShutdown();
                }
                if self.com_initialized {
                    CoUninitialize();
                }
            }
        }
    }

    unsafe fn get_allocated_string(
        activate: &IMFActivate,
        key: &windows::core::GUID,
    ) -> Option<String> {
        let mut ptr = PWSTR::null();
        let mut len = 0u32;
        if activate.GetAllocatedString(key, &mut ptr, &mut len).is_ok() && !ptr.is_null() {
            let slice = std::slice::from_raw_parts(ptr.0, len as usize);
            let s = String::from_utf16_lossy(slice);
            CoTaskMemFree(Some(ptr.0 as *const _));
            Some(s)
        } else {
            None
        }
    }

    fn open_media_source(target: &DeviceMatchKey) -> Result<(ComMfGuard, IMFMediaSource), String> {
        let guard = ComMfGuard::new()?;

        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1)
                .map_err(|e| format!("MFCreateAttributes失敗: {e}"))?;
            let attrs = attrs.ok_or_else(|| "IMFAttributesがnullです".to_string())?;

            attrs
                .SetGUID(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                )
                .map_err(|e| format!("SetGUID失敗: {e}"))?;

            let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFEnumDeviceSources(&attrs, &mut raw_ptr, &mut count)
                .map_err(|e| format!("MFEnumDeviceSources失敗: {e}"))?;

            if count == 0 || raw_ptr.is_null() {
                if !raw_ptr.is_null() {
                    CoTaskMemFree(Some(raw_ptr as *const _));
                }
                return Err("ビデオデバイスが見つかりません".to_string());
            }

            let slice = std::slice::from_raw_parts_mut(raw_ptr, count as usize);
            let mut matched_exact: Option<IMFActivate> = None;
            let mut matched_name_idx: Option<IMFActivate> = None;
            let mut matched_name_any: Option<IMFActivate> = None;
            let mut matched_idx: Option<IMFActivate> = None;

            for (i, item) in slice.iter().enumerate() {
                let Some(activate) = item else {
                    continue;
                };
                let sym = get_allocated_string(
                    activate,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                )
                .unwrap_or_default();
                let name = get_allocated_string(activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                    .unwrap_or_default();

                if !target.symbolic_link.is_empty()
                    && sym.eq_ignore_ascii_case(&target.symbolic_link)
                {
                    matched_exact = Some(activate.clone());
                    break;
                }
                if !target.friendly_name.is_empty() && name == target.friendly_name {
                    if i as u32 == target.index {
                        matched_name_idx = Some(activate.clone());
                    } else if matched_name_any.is_none() {
                        matched_name_any = Some(activate.clone());
                    }
                }
                if i as u32 == target.index {
                    matched_idx = Some(activate.clone());
                }
            }

            for item in slice.iter_mut() {
                *item = None;
            }
            CoTaskMemFree(Some(raw_ptr as *const _));

            let chosen = matched_exact
                .or(matched_name_idx)
                .or(matched_name_any)
                .or(matched_idx)
                .ok_or_else(|| "対象カメラのMedia Foundationデバイスが見つかりません".to_string())?;

            let source: IMFMediaSource = chosen
                .ActivateObject()
                .map_err(|e| format!("IMFMediaSource取得失敗: {e}"))?;

            Ok((guard, source))
        }
    }

    unsafe fn get_cam_ctrl_range(cam_ctrl: &IAMCameraControl, prop: i32) -> Option<ControlRange> {
        let mut min = 0i32;
        let mut max = 0i32;
        let mut step = 1i32;
        let mut default = 0i32;
        let mut caps = 0i32;
        if cam_ctrl
            .GetRange(prop, &mut min, &mut max, &mut step, &mut default, &mut caps)
            .is_ok()
            && max >= min
        {
            Some(ControlRange {
                min,
                max,
                step: step.max(1),
                default,
            })
        } else {
            None
        }
    }

    unsafe fn get_proc_amp_range(proc_amp: &IAMVideoProcAmp, prop: i32) -> Option<ControlRange> {
        let mut min = 0i32;
        let mut max = 0i32;
        let mut step = 1i32;
        let mut default = 0i32;
        let mut caps = 0i32;
        if proc_amp
            .GetRange(prop, &mut min, &mut max, &mut step, &mut default, &mut caps)
            .is_ok()
            && max >= min
        {
            Some(ControlRange {
                min,
                max,
                step: step.max(1),
                default,
            })
        } else {
            None
        }
    }

    pub fn read_current(target: &DeviceMatchKey) -> (LockedCameraParams, CameraControlRanges) {
        let Ok((_guard, source)) = open_media_source(target) else {
            return (LockedCameraParams::default(), CameraControlRanges::default());
        };

        let mut params = LockedCameraParams::default();
        let mut ranges = CameraControlRanges::default();

        unsafe {
            if let Ok(cam_ctrl) = source.cast::<IAMCameraControl>() {
                ranges.exposure = get_cam_ctrl_range(&cam_ctrl, CameraControl_Exposure.0);
                let mut val = 0i32;
                let mut flags = 0i32;
                if cam_ctrl
                    .Get(CameraControl_Exposure.0, &mut val, &mut flags)
                    .is_ok()
                {
                    params.exposure = Some(val);
                }

                ranges.focus = get_cam_ctrl_range(&cam_ctrl, CameraControl_Focus.0);
                let mut val = 0i32;
                let mut flags = 0i32;
                if cam_ctrl
                    .Get(CameraControl_Focus.0, &mut val, &mut flags)
                    .is_ok()
                {
                    params.focus = Some(val);
                }
            }

            if let Ok(proc_amp) = source.cast::<IAMVideoProcAmp>() {
                ranges.gain = get_proc_amp_range(&proc_amp, VideoProcAmp_Gain.0);
                let mut val = 0i32;
                let mut flags = 0i32;
                if proc_amp
                    .Get(VideoProcAmp_Gain.0, &mut val, &mut flags)
                    .is_ok()
                {
                    params.gain = Some(val);
                }

                ranges.white_balance = get_proc_amp_range(&proc_amp, VideoProcAmp_WhiteBalance.0);
                let mut val = 0i32;
                let mut flags = 0i32;
                if proc_amp
                    .Get(VideoProcAmp_WhiteBalance.0, &mut val, &mut flags)
                    .is_ok()
                {
                    params.white_balance = Some(val);
                }
            }
        }

        (params, ranges)
    }

    pub fn lock_current(target: &DeviceMatchKey) -> LockOutcome {
        let Ok((_guard, source)) = open_media_source(target) else {
            return LockOutcome {
                params: LockedCameraParams::default(),
                ranges: CameraControlRanges::default(),
                summary: "ロック非対応（デバイス制御不可）".to_string(),
            };
        };

        let mut params = LockedCameraParams::default();
        let mut ranges = CameraControlRanges::default();

        unsafe {
            if let Ok(cam_ctrl) = source.cast::<IAMCameraControl>() {
                // Exposure
                ranges.exposure = get_cam_ctrl_range(&cam_ctrl, CameraControl_Exposure.0);
                let mut val = 0i32;
                let mut flags = 0i32;
                if cam_ctrl
                    .Get(CameraControl_Exposure.0, &mut val, &mut flags)
                    .is_ok()
                    && cam_ctrl
                        .Set(CameraControl_Exposure.0, val, CameraControl_Flags_Manual.0)
                        .is_ok()
                {
                    params.exposure = Some(val);
                }

                // Focus
                ranges.focus = get_cam_ctrl_range(&cam_ctrl, CameraControl_Focus.0);
                let mut val = 0i32;
                let mut flags = 0i32;
                if cam_ctrl
                    .Get(CameraControl_Focus.0, &mut val, &mut flags)
                    .is_ok()
                    && cam_ctrl
                        .Set(CameraControl_Focus.0, val, CameraControl_Flags_Manual.0)
                        .is_ok()
                {
                    params.focus = Some(val);
                }
            }

            if let Ok(proc_amp) = source.cast::<IAMVideoProcAmp>() {
                // Gain
                ranges.gain = get_proc_amp_range(&proc_amp, VideoProcAmp_Gain.0);
                let mut val = 0i32;
                let mut flags = 0i32;
                if proc_amp
                    .Get(VideoProcAmp_Gain.0, &mut val, &mut flags)
                    .is_ok()
                    && proc_amp
                        .Set(VideoProcAmp_Gain.0, val, VideoProcAmp_Flags_Manual.0)
                        .is_ok()
                {
                    params.gain = Some(val);
                }

                // White Balance
                ranges.white_balance = get_proc_amp_range(&proc_amp, VideoProcAmp_WhiteBalance.0);
                let mut val = 0i32;
                let mut flags = 0i32;
                if proc_amp
                    .Get(VideoProcAmp_WhiteBalance.0, &mut val, &mut flags)
                    .is_ok()
                    && proc_amp
                        .Set(
                            VideoProcAmp_WhiteBalance.0,
                            val,
                            VideoProcAmp_Flags_Manual.0,
                        )
                        .is_ok()
                {
                    params.white_balance = Some(val);
                }
            }
        }

        let summary = params.to_string();
        LockOutcome {
            params,
            ranges,
            summary,
        }
    }

    pub fn set_manual_param(target: &DeviceMatchKey, update: ManualParamUpdate) -> bool {
        let Ok((_guard, source)) = open_media_source(target) else {
            return false;
        };

        unsafe {
            match update {
                ManualParamUpdate::Exposure(val) => source
                    .cast::<IAMCameraControl>()
                    .ok()
                    .and_then(|c| {
                        c.Set(CameraControl_Exposure.0, val, CameraControl_Flags_Manual.0)
                            .ok()
                    })
                    .is_some(),
                ManualParamUpdate::Focus(val) => source
                    .cast::<IAMCameraControl>()
                    .ok()
                    .and_then(|c| {
                        c.Set(CameraControl_Focus.0, val, CameraControl_Flags_Manual.0)
                            .ok()
                    })
                    .is_some(),
                ManualParamUpdate::Gain(val) => source
                    .cast::<IAMVideoProcAmp>()
                    .ok()
                    .and_then(|p| {
                        p.Set(VideoProcAmp_Gain.0, val, VideoProcAmp_Flags_Manual.0)
                            .ok()
                    })
                    .is_some(),
                ManualParamUpdate::WhiteBalance(val) => source
                    .cast::<IAMVideoProcAmp>()
                    .ok()
                    .and_then(|p| {
                        p.Set(
                            VideoProcAmp_WhiteBalance.0,
                            val,
                            VideoProcAmp_Flags_Manual.0,
                        )
                        .ok()
                    })
                    .is_some(),
            }
        }
    }

    pub fn reapply_locked(target: &DeviceMatchKey, saved: &LockedCameraParams) -> LockOutcome {
        if saved.is_empty() {
            return lock_current(target);
        }

        let Ok((_guard, source)) = open_media_source(target) else {
            return LockOutcome {
                params: saved.clone(),
                ranges: CameraControlRanges::default(),
                summary: "ロック再適用スキップ（デバイス制御不可）".to_string(),
            };
        };

        let mut applied = LockedCameraParams::default();
        let mut ranges = CameraControlRanges::default();

        unsafe {
            if let Ok(cam_ctrl) = source.cast::<IAMCameraControl>() {
                ranges.exposure = get_cam_ctrl_range(&cam_ctrl, CameraControl_Exposure.0);
                ranges.focus = get_cam_ctrl_range(&cam_ctrl, CameraControl_Focus.0);

                if let Some(val) = saved.exposure {
                    if cam_ctrl
                        .Set(CameraControl_Exposure.0, val, CameraControl_Flags_Manual.0)
                        .is_ok()
                    {
                        applied.exposure = Some(val);
                    }
                }
                if let Some(val) = saved.focus {
                    if cam_ctrl
                        .Set(CameraControl_Focus.0, val, CameraControl_Flags_Manual.0)
                        .is_ok()
                    {
                        applied.focus = Some(val);
                    }
                }
            }

            if let Ok(proc_amp) = source.cast::<IAMVideoProcAmp>() {
                ranges.gain = get_proc_amp_range(&proc_amp, VideoProcAmp_Gain.0);
                ranges.white_balance = get_proc_amp_range(&proc_amp, VideoProcAmp_WhiteBalance.0);

                if let Some(val) = saved.gain {
                    if proc_amp
                        .Set(VideoProcAmp_Gain.0, val, VideoProcAmp_Flags_Manual.0)
                        .is_ok()
                    {
                        applied.gain = Some(val);
                    }
                }
                if let Some(val) = saved.white_balance {
                    if proc_amp
                        .Set(
                            VideoProcAmp_WhiteBalance.0,
                            val,
                            VideoProcAmp_Flags_Manual.0,
                        )
                        .is_ok()
                    {
                        applied.white_balance = Some(val);
                    }
                }
            }
        }

        let summary = applied.to_string();
        LockOutcome {
            params: applied,
            ranges,
            summary,
        }
    }

    pub fn unlock_to_auto(target: &DeviceMatchKey) -> String {
        let Ok((_guard, source)) = open_media_source(target) else {
            return "自動モード".to_string();
        };

        let mut restored = Vec::new();

        unsafe {
            if let Ok(cam_ctrl) = source.cast::<IAMCameraControl>() {
                // Exposure -> Auto
                let mut val = 0i32;
                let mut flags = 0i32;
                let _ = cam_ctrl.Get(CameraControl_Exposure.0, &mut val, &mut flags);
                if cam_ctrl
                    .Set(CameraControl_Exposure.0, val, CameraControl_Flags_Auto.0)
                    .is_ok()
                {
                    restored.push("露出");
                }

                // Focus -> Auto
                let mut val = 0i32;
                let mut flags = 0i32;
                let _ = cam_ctrl.Get(CameraControl_Focus.0, &mut val, &mut flags);
                if cam_ctrl
                    .Set(CameraControl_Focus.0, val, CameraControl_Flags_Auto.0)
                    .is_ok()
                {
                    restored.push("フォーカス");
                }
            }

            if let Ok(proc_amp) = source.cast::<IAMVideoProcAmp>() {
                // Gain -> Auto
                let mut val = 0i32;
                let mut flags = 0i32;
                let _ = proc_amp.Get(VideoProcAmp_Gain.0, &mut val, &mut flags);
                if proc_amp
                    .Set(VideoProcAmp_Gain.0, val, VideoProcAmp_Flags_Auto.0)
                    .is_ok()
                {
                    restored.push("ゲイン");
                }

                // WhiteBalance -> Auto
                let mut val = 0i32;
                let mut flags = 0i32;
                let _ = proc_amp.Get(VideoProcAmp_WhiteBalance.0, &mut val, &mut flags);
                if proc_amp
                    .Set(
                        VideoProcAmp_WhiteBalance.0,
                        val,
                        VideoProcAmp_Flags_Auto.0,
                    )
                    .is_ok()
                {
                    restored.push("WB");
                }
            }
        }

        if restored.is_empty() {
            "自動モード".to_string()
        } else {
            format!("自動復帰 ({})", restored.join(", "))
        }
    }
}

#[cfg(not(windows))]
mod win_impl {
    use super::{
        CameraControlRanges, DeviceMatchKey, LockOutcome, LockedCameraParams, ManualParamUpdate,
    };

    pub fn read_current(_target: &DeviceMatchKey) -> (LockedCameraParams, CameraControlRanges) {
        (LockedCameraParams::default(), CameraControlRanges::default())
    }

    pub fn lock_current(_target: &DeviceMatchKey) -> LockOutcome {
        LockOutcome {
            params: LockedCameraParams::default(),
            ranges: CameraControlRanges::default(),
            summary: "非Windows環境のためスキップ".to_string(),
        }
    }

    pub fn set_manual_param(_target: &DeviceMatchKey, _update: ManualParamUpdate) -> bool {
        false
    }

    pub fn reapply_locked(_target: &DeviceMatchKey, saved: &LockedCameraParams) -> LockOutcome {
        LockOutcome {
            params: saved.clone(),
            ranges: CameraControlRanges::default(),
            summary: "非Windows環境のためスキップ".to_string(),
        }
    }

    pub fn unlock_to_auto(_target: &DeviceMatchKey) -> String {
        "自動モード".to_string()
    }
}

pub fn read_current_params_and_ranges(
    target: &DeviceMatchKey,
) -> (LockedCameraParams, CameraControlRanges) {
    win_impl::read_current(target)
}

pub fn lock_current_params(target: &DeviceMatchKey) -> LockOutcome {
    win_impl::lock_current(target)
}

pub fn set_manual_param(target: &DeviceMatchKey, update: ManualParamUpdate) -> bool {
    win_impl::set_manual_param(target, update)
}

pub fn reapply_locked_params(target: &DeviceMatchKey, saved: &LockedCameraParams) -> LockOutcome {
    win_impl::reapply_locked(target, saved)
}

pub fn unlock_params_to_auto(target: &DeviceMatchKey) -> String {
    win_impl::unlock_to_auto(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_params_display_and_empty() {
        let empty = LockedCameraParams::default();
        assert!(empty.is_empty());
        assert_eq!(empty.to_string(), "ロック対応項目なし");

        let partial = LockedCameraParams {
            exposure: Some(-4),
            gain: Some(32),
            focus: None,
            white_balance: Some(4600),
        };
        assert!(!partial.is_empty());
        assert_eq!(partial.to_string(), "ロック中 (露出:-4, ゲイン:32, WB:4600)");
    }

    #[test]
    fn control_range_clamp_and_step() {
        let range = ControlRange {
            min: -11,
            max: -1,
            step: 1,
            default: -6,
        };
        assert_eq!(range.clamp_step(-20), -11);
        assert_eq!(range.clamp_step(5), -1);
        assert_eq!(range.clamp_step(-5), -5);

        let wb_range = ControlRange {
            min: 2800,
            max: 6500,
            step: 100,
            default: 4600,
        };
        assert_eq!(wb_range.clamp_step(4650), 4600);
    }

    #[test]
    fn compute_mean_luma_handles_black_and_white() {
        let black = vec![0u8; 300];
        let white = vec![255u8; 300];
        assert!((compute_mean_luma(&black) - 0.0).abs() < 0.01);
        assert!((compute_mean_luma(&white) - 255.0).abs() < 0.1);
    }
}
