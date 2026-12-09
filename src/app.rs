use crate::camera::controls::{ControlRange, ManualParamUpdate};
use crate::camera::{
    enumerate_cameras, CameraConnectionState, CameraDeviceInfo, CameraWorker, LockUiSnapshot,
};
use crate::config::{format_countdown, format_remaining_jp, CaptureSettings, IntervalUnit};
use crate::saver::SaveWorker;
use crate::scheduler::{IntervalScheduler, SchedulerRequest};
use chrono::{Duration as ChronoDuration, Local};
use eframe::egui::{self, Align, Color32, ColorImage, Layout, RichText, Sense, TextureHandle, Vec2};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

// Exact fixed symmetric outer layout (Window inner size: 560 x 740, non-resizable, zero scroll)
// Outer margin = 12px on ALL 4 sides (top, bottom, left, right), card gap = 8px everywhere.
const OUTER_MARGIN: i8 = 12;
const CARD_GAP: i8 = 8;
const CARD_OUTER_W: f32 = 536.0; // 560 - 12 * 2
const CARD_PAD_X: f32 = 10.0;
const CARD_PAD_Y: f32 = 8.0;
const CARD_INNER_W: f32 = CARD_OUTER_W - CARD_PAD_X * 2.0; // 516.0

const DEFAULT_ASPECT: f32 = 16.0 / 9.0;
const MAX_INTERVAL_VALUE: u64 = 86400;
const MAX_TARGET_COUNT: u32 = 99999;

pub struct IntervalCameraApp {
    devices: Vec<CameraDeviceInfo>,
    device_scan_error: Option<String>,
    worker: CameraWorker,
    selected_identity: Option<String>,
    lock_params: bool,
    texture: Option<TextureHandle>,
    last_preview_seq: u64,
    last_aspect: f32,
    settings: CaptureSettings,
    interval_text: String,
    target_count_text: String,
    save_dir_text: String,
    scheduler: IntervalScheduler,
    save_worker: Arc<SaveWorker>,
    ui_error: Option<String>,
}

impl IntervalCameraApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let settings = CaptureSettings::default();
        let interval_text = settings.interval_value.to_string();
        let target_count_text = settings.target_count.to_string();
        let save_dir_text = settings.save_dir.to_string_lossy().to_string();

        let mut app = Self {
            devices: Vec::new(),
            device_scan_error: None,
            worker: CameraWorker::new(),
            selected_identity: None,
            lock_params: false,
            texture: None,
            last_preview_seq: 0,
            last_aspect: DEFAULT_ASPECT,
            settings,
            interval_text,
            target_count_text,
            save_dir_text,
            scheduler: IntervalScheduler::new(),
            save_worker: Arc::new(SaveWorker::new()),
            ui_error: None,
        };

        app.rescan_devices(true);
        app
    }

    fn apply_selection(&mut self, device: Option<CameraDeviceInfo>) {
        self.selected_identity = device.as_ref().map(|d| d.identity_key());
        self.texture = None;
        self.last_preview_seq = 0;
        self.worker.clear_preview();
        self.worker.select_device(device);
        if self.selected_identity.is_some() && self.lock_params {
            self.worker.set_property_lock(true);
        }
    }

    fn update_texture(&mut self, ctx: &egui::Context) {
        if let Some(frame) = self.worker.take_preview_if_newer(self.last_preview_seq) {
            self.last_preview_seq = frame.seq;
            if frame.height > 0 {
                self.last_aspect = frame.width as f32 / frame.height as f32;
            }
            let image = ColorImage::from_rgb(
                [frame.width as usize, frame.height as usize],
                &frame.rgb,
            );
            match &mut self.texture {
                Some(tex) => {
                    tex.set(image, egui::TextureOptions::LINEAR);
                }
                None => {
                    let tex = ctx.load_texture(
                        "camera_preview",
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.texture = Some(tex);
                }
            }
        }
    }

    fn rescan_devices(&mut self, auto_select_first: bool) {
        match enumerate_cameras() {
            Ok(list) => {
                self.devices = list;
                self.device_scan_error = None;

                if auto_select_first && self.selected_identity.is_none() {
                    if let Some(first) = self.devices.first().cloned() {
                        self.apply_selection(Some(first));
                    }
                } else if let Some(id) = self.selected_identity.clone() {
                    if let Some(found) = self.devices.iter().find(|d| d.identity_key() == id) {
                        self.selected_identity = Some(found.identity_key());
                    }
                }
            }
            Err(e) => {
                self.device_scan_error = Some(e);
            }
        }
    }

    fn streaming_resolution(&self) -> Option<(u32, u32)> {
        match self.worker.state() {
            CameraConnectionState::Streaming { width, height, .. } => Some((width, height)),
            _ => None,
        }
    }

    fn is_under_1280(&self) -> bool {
        self.streaming_resolution()
            .map(|(w, h)| w.max(h) < 1280)
            .unwrap_or(false)
    }

    fn is_reconnecting(&self) -> bool {
        self.selected_identity.is_some() && self.worker.state().is_reconnecting()
    }

    fn parsed_interval_value(&self) -> Option<u64> {
        let v = self.interval_text.parse::<u64>().ok()?;
        (1..=MAX_INTERVAL_VALUE).contains(&v).then_some(v)
    }

    fn parsed_target_count(&self) -> Option<u32> {
        let v = self.target_count_text.parse::<u32>().ok()?;
        (1..=MAX_TARGET_COUNT).contains(&v).then_some(v)
    }

    fn can_start(&self, is_running: bool) -> bool {
        !is_running
            && self.selected_identity.is_some()
            && self.parsed_interval_value().is_some()
            && self.parsed_target_count().is_some()
            && !self.save_dir_text.trim().is_empty()
    }

    fn start_shooting(&mut self) {
        self.ui_error = None;
        self.settings.save_dir = PathBuf::from(self.save_dir_text.trim());

        let Some(interval_val) = self.parsed_interval_value() else {
            self.ui_error = Some("撮影間隔は1以上を入力してください。".to_string());
            return;
        };
        self.settings.interval_value = interval_val;

        let Some(target_count) = self.parsed_target_count() else {
            self.ui_error = Some("撮影枚数は1以上を入力してください。".to_string());
            return;
        };
        self.settings.target_count = target_count;

        let Some(interval) = self.settings.interval_duration() else {
            self.ui_error = Some("撮影間隔は1以上を入力してください。".to_string());
            return;
        };

        if self.selected_identity.is_none() {
            self.ui_error = Some("カメラを選択してください。".to_string());
            return;
        }

        self.save_worker.stats().reset();

        let effective_resize = self.settings.resize_max_1280 && !self.is_under_1280();
        let req = SchedulerRequest {
            interval,
            target_count: self.settings.target_count,
            resize_max_1280: effective_resize,
            save_dir: self.settings.save_dir.clone(),
            provider: self.worker.frame_provider(),
        };

        if let Err(e) = self.scheduler.start(req, Arc::clone(&self.save_worker)) {
            self.ui_error = Some(e);
        }
    }

    fn stop_shooting(&mut self) {
        self.scheduler.stop();
    }

    /// Render a card spanning the exact uniform width (`CARD_OUTER_W`).
    fn uniform_card<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
        egui::Frame::group(ui.style())
            .inner_margin(egui::Margin::symmetric(CARD_PAD_X as i8, CARD_PAD_Y as i8))
            .show(ui, |ui| {
                ui.set_width(CARD_INNER_W);
                ui.spacing_mut().item_spacing.y = 0.0;
                add_contents(ui)
            })
            .inner
    }

    /// Render a single horizontal row with an exact fixed height (`CARD_INNER_W x row_h`).
    fn fixed_row<R>(ui: &mut egui::Ui, row_h: f32, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
        ui.allocate_ui_with_layout(
            Vec2::new(CARD_INNER_W, row_h),
            Layout::left_to_right(Align::Center),
            add_contents,
        )
        .inner
    }

    fn render_camera_settings(&mut self, ui: &mut egui::Ui, is_running: bool) {
        let lock_snap = self.worker.lock_snapshot();

        Self::uniform_card(ui, |ui| {
            // Row 1: Header (24px)
            Self::fixed_row(ui, 24.0, |ui| {
                ui.label(RichText::new("カメラ設定").strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(!is_running, egui::Button::new("デバイス再読込"))
                        .clicked()
                    {
                        self.rescan_devices(false);
                    }
                });
            });

            ui.add_space(6.0);

            // Row 2: Camera selector + property lock checkbox (24px)
            let selected_text = self
                .selected_identity
                .as_deref()
                .and_then(|id| self.devices.iter().find(|d| d.identity_key() == id))
                .map(|d| d.display_label())
                .unwrap_or_else(|| {
                    if self.selected_identity.is_some() {
                        "接続済みカメラ (再検出待ち)".to_string()
                    } else {
                        "なし (未選択)".to_string()
                    }
                });

            let mut new_selection: Option<Option<CameraDeviceInfo>> = None;
            let devices_snapshot = self.devices.clone();

            let label_w = 50.0;
            let lock_w = 104.0;
            let spacing = ui.spacing().item_spacing.x * 2.0;
            let combo_w = (CARD_INNER_W - label_w - lock_w - spacing).max(160.0);

            Self::fixed_row(ui, 24.0, |ui| {
                ui.add_sized([label_w, 22.0], egui::Label::new("カメラ:"));

                ui.add_enabled_ui(!is_running, |ui| {
                    egui::ComboBox::from_id_salt("camera_combo")
                        .width(combo_w)
                        .selected_text(selected_text)
                        .show_ui(ui, |ui| {
                            let is_none = self.selected_identity.is_none();
                            if ui.selectable_label(is_none, "なし (未選択)").clicked() && !is_none
                            {
                                new_selection = Some(None);
                            }
                            for dev in &devices_snapshot {
                                let id = dev.identity_key();
                                let is_selected = self.selected_identity.as_deref() == Some(&id);
                                if ui
                                    .add(egui::SelectableLabel::new(
                                        is_selected,
                                        dev.display_label(),
                                    ))
                                    .clicked()
                                    && !is_selected
                                {
                                    new_selection = Some(Some(dev.clone()));
                                }
                            }
                        });
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let lock_resp = ui
                        .add_enabled(
                            self.selected_identity.is_some(),
                            egui::Checkbox::new(&mut self.lock_params, "現在値ロック"),
                        )
                        .on_hover_text(
                            "ONにした瞬間の明るさ・フォーカス・ホワイトバランスに合わせてManual固定します。\nOFFでAuto復帰します（非対応項目は安全にスキップ）。",
                        );

                    if lock_resp.changed() {
                        self.worker.set_property_lock(self.lock_params);
                    }
                });
            });

            if let Some(choice) = new_selection {
                self.apply_selection(choice);
            }

            ui.add_space(4.0);

            // Row 3: Status / scan error (16px fixed)
            Self::fixed_row(ui, 16.0, |ui| {
                if let Some(err) = &self.device_scan_error {
                    ui.colored_label(Color32::from_rgb(230, 90, 90), RichText::new(err).small());
                } else {
                    let status_text = if self.selected_identity.is_none() {
                        "画質パラメータ: カメラ未選択"
                    } else if let Some(note) = &lock_snap.note {
                        note.as_str()
                    } else if self.lock_params {
                        "ロック中"
                    } else {
                        "自動モード（現在値ロックONで手動調整が有効になります）"
                    };
                    let status_rich = RichText::new(status_text).small();
                    if lock_snap.calibrating {
                        ui.label(status_rich.color(Color32::from_rgb(245, 195, 85)));
                    } else {
                        ui.label(status_rich.weak());
                    }
                }
            });

            ui.add_space(4.0);

            // Rows 4 & 5: Always-visible 2x2 sliders (20px + 4px + 20px = 44px)
            let sliders_active =
                self.selected_identity.is_some() && self.lock_params && !lock_snap.calibrating;
            self.render_always_visible_sliders(ui, sliders_active, &lock_snap);
        });
    }

    fn render_always_visible_sliders(
        &self,
        ui: &mut egui::Ui,
        sliders_active: bool,
        snap: &LockUiSnapshot,
    ) {
        let col_gap = 14.0_f32;
        let col_w = (CARD_INNER_W - col_gap) * 0.5;

        let render_cell = |ui: &mut egui::Ui,
                           label: &str,
                           current: Option<i32>,
                           range: Option<ControlRange>,
                           make_cmd: fn(i32) -> ManualParamUpdate| {
            let label_w = 56.0_f32;
            let val_w = 42.0_f32;
            let item_sp = ui.spacing().item_spacing.x;
            let slider_w = (col_w - label_w - val_w - item_sp * 2.0).max(50.0);

            ui.allocate_ui_with_layout(
                Vec2::new(col_w, 20.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    let supported = range.is_some_and(|r| r.max > r.min) && current.is_some();
                    let cell_enabled = sliders_active && supported;

                    ui.add_enabled_ui(cell_enabled, |ui| {
                        ui.add_sized([label_w, 18.0], egui::Label::new(RichText::new(label).small()));

                        ui.spacing_mut().slider_width = slider_w;
                        if let (Some(mut val), Some(r)) = (current, range.filter(|r| r.max > r.min))
                        {
                            let resp = ui.add(
                                egui::Slider::new(&mut val, r.min..=r.max)
                                    .step_by(r.step.max(1) as f64)
                                    .show_value(false),
                            );
                            if resp.changed() {
                                self.worker.set_manual_param(make_cmd(r.clamp_step(val)));
                            }
                            ui.add_sized(
                                [val_w, 18.0],
                                egui::Label::new(
                                    RichText::new(format!("{val}")).small().monospace(),
                                ),
                            );
                        } else {
                            let mut dummy = 0i32;
                            ui.add(egui::Slider::new(&mut dummy, 0..=1).show_value(false));
                            let placeholder = if self.selected_identity.is_some() {
                                "非対応"
                            } else {
                                "-"
                            };
                            ui.add_sized(
                                [val_w, 18.0],
                                egui::Label::new(RichText::new(placeholder).small()),
                            );
                        }
                    });
                },
            );
        };

        Self::fixed_row(ui, 20.0, |ui| {
            render_cell(
                ui,
                "露出",
                snap.params.exposure,
                snap.ranges.exposure,
                ManualParamUpdate::Exposure,
            );
            ui.add_space(col_gap - ui.spacing().item_spacing.x);
            render_cell(
                ui,
                "ゲイン",
                snap.params.gain,
                snap.ranges.gain,
                ManualParamUpdate::Gain,
            );
        });

        ui.add_space(4.0);

        Self::fixed_row(ui, 20.0, |ui| {
            render_cell(
                ui,
                "フォーカス",
                snap.params.focus,
                snap.ranges.focus,
                ManualParamUpdate::Focus,
            );
            ui.add_space(col_gap - ui.spacing().item_spacing.x);
            render_cell(
                ui,
                "WB",
                snap.params.white_balance,
                snap.ranges.white_balance,
                ManualParamUpdate::WhiteBalance,
            );
        });
    }

    fn render_live_view(&self, ui: &mut egui::Ui) {
        let state = self.worker.state();
        let aspect = self.last_aspect.clamp(0.6, 2.4);

        // Fill the exact remaining height between top card and bottom cards
        let avail_h = ui.available_height();
        let inner_h = (avail_h - CARD_PAD_Y * 2.0).max(160.0);

        egui::Frame::group(ui.style())
            .inner_margin(egui::Margin::symmetric(CARD_PAD_X as i8, CARD_PAD_Y as i8))
            .show(ui, |ui| {
                ui.set_min_size(Vec2::new(CARD_INNER_W, inner_h));
                ui.set_max_size(Vec2::new(CARD_INNER_W, inner_h));
                ui.spacing_mut().item_spacing.y = 0.0;

                // Row 1: Header (20px)
                Self::fixed_row(ui, 20.0, |ui| {
                    ui.label(RichText::new("ライブビュー").strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        match &state {
                            CameraConnectionState::Streaming { width, height, fps } => {
                                let meta = if *fps > 0.1 {
                                    format!("{width}x{height} ({fps:.1} fps)")
                                } else {
                                    format!("{width}x{height}")
                                };
                                ui.label(RichText::new(meta).small().weak());
                            }
                            CameraConnectionState::Connecting => {
                                ui.colored_label(Color32::from_rgb(230, 190, 90), "接続中...");
                            }
                            CameraConnectionState::Reconnecting { attempt, .. } => {
                                ui.colored_label(
                                    Color32::from_rgb(245, 165, 65),
                                    format!("再接続中 (#{attempt})"),
                                );
                            }
                            CameraConnectionState::Idle => {
                                ui.label(RichText::new("未接続").small().weak());
                            }
                        }
                    });
                });

                ui.add_space(6.0);

                // Preview area fills remaining height, centered horizontally and vertically
                let preview_area_h = (inner_h - 26.0).max(120.0);
                let max_w = (CARD_INNER_W - 8.0).min(440.0);
                let (box_width, box_height) = if max_w / aspect <= preview_area_h {
                    (max_w, max_w / aspect)
                } else {
                    (preview_area_h * aspect, preview_area_h)
                };

                let left_pad = ((CARD_INNER_W - box_width) * 0.5).max(0.0);
                Self::fixed_row(ui, preview_area_h, |ui| {
                    if left_pad > 0.0 {
                        ui.add_space(left_pad);
                    }

                    let (rect, _resp) =
                        ui.allocate_exact_size(Vec2::new(box_width, box_height), Sense::hover());
                    let painter = ui.painter_at(rect);

                    painter.rect_filled(rect, 4.0, Color32::from_rgb(24, 26, 30));

                    if let Some(tex) = &self.texture {
                        let tex_size = tex.size_vec2();
                        let img_aspect = if tex_size.y > 0.0 {
                            tex_size.x / tex_size.y
                        } else {
                            DEFAULT_ASPECT
                        };
                        let (draw_w, draw_h) = if rect.width() / rect.height() > img_aspect {
                            (rect.height() * img_aspect, rect.height())
                        } else {
                            (rect.width(), rect.width() / img_aspect)
                        };
                        let img_rect =
                            egui::Rect::from_center_size(rect.center(), Vec2::new(draw_w, draw_h));
                        painter.image(
                            tex.id(),
                            img_rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }

                    match &state {
                        CameraConnectionState::Reconnecting { attempt, message } => {
                            painter.rect_filled(
                                rect,
                                4.0,
                                Color32::from_rgba_unmultiplied(15, 15, 20, 185),
                            );
                            painter.text(
                                rect.center() - Vec2::new(0.0, 10.0),
                                egui::Align2::CENTER_CENTER,
                                format!("カメラ再接続中... (試行 #{attempt})"),
                                egui::FontId::proportional(15.0),
                                Color32::from_rgb(255, 195, 80),
                            );
                            painter.text(
                                rect.center() + Vec2::new(0.0, 14.0),
                                egui::Align2::CENTER_CENTER,
                                message,
                                egui::FontId::proportional(11.5),
                                Color32::from_rgb(220, 220, 220),
                            );
                        }
                        CameraConnectionState::Connecting => {
                            painter.rect_filled(
                                rect,
                                4.0,
                                Color32::from_rgba_unmultiplied(15, 15, 20, 150),
                            );
                            painter.text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "カメラ接続中...",
                                egui::FontId::proportional(14.0),
                                Color32::from_rgb(230, 230, 230),
                            );
                        }
                        CameraConnectionState::Idle => {
                            painter.text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "カメラ未選択",
                                egui::FontId::proportional(13.0),
                                Color32::from_rgb(150, 155, 165),
                            );
                        }
                        CameraConnectionState::Streaming { .. } if self.texture.is_none() => {
                            painter.text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "フレーム待機中...",
                                egui::FontId::proportional(13.0),
                                Color32::from_rgb(180, 185, 195),
                            );
                        }
                        CameraConnectionState::Streaming { .. } => {}
                    }

                    painter.rect_stroke(
                        rect,
                        4.0,
                        egui::Stroke::new(1.0_f32, Color32::from_rgb(70, 75, 85)),
                        egui::StrokeKind::Inside,
                    );
                });
            });
    }

    fn render_fixed_numeric_input(
        ui: &mut egui::Ui,
        text: &mut String,
        min_val: u64,
        max_val: u64,
        width: f32,
    ) -> Option<u64> {
        let resp = ui.add_sized(
            [width, 22.0],
            egui::TextEdit::singleline(text)
                .horizontal_align(Align::RIGHT)
                .clip_text(true),
        );

        if resp.changed() {
            text.retain(|c| c.is_ascii_digit());
            if let Ok(v) = text.parse::<u64>() {
                if v > max_val {
                    *text = max_val.to_string();
                }
            }
        }

        if resp.lost_focus() {
            let clamped = text
                .parse::<u64>()
                .ok()
                .map(|v| v.clamp(min_val, max_val))
                .unwrap_or(min_val);
            *text = clamped.to_string();
            return Some(clamped);
        }

        text.parse::<u64>()
            .ok()
            .filter(|v| (*v >= min_val) && (*v <= max_val))
    }

    fn render_capture_settings(&mut self, ui: &mut egui::Ui, is_running: bool) {
        let streaming_res = self.streaming_resolution();
        let under_1280 = self.is_under_1280();

        Self::uniform_card(ui, |ui| {
            // Row 1: Header (20px)
            Self::fixed_row(ui, 20.0, |ui| {
                ui.label(RichText::new("撮影設定").strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new("システム時計同期").small().weak());
                });
            });

            ui.add_space(4.0);

            let label_w = 66.0;
            let num_box_w = 68.0;

            ui.add_enabled_ui(!is_running, |ui| {
                // Row 2: Interval & Target shot count (24px)
                Self::fixed_row(ui, 24.0, |ui| {
                    ui.add_sized([label_w, 22.0], egui::Label::new("撮影間隔:"));
                    if let Some(val) = Self::render_fixed_numeric_input(
                        ui,
                        &mut self.interval_text,
                        1,
                        MAX_INTERVAL_VALUE,
                        num_box_w,
                    ) {
                        self.settings.interval_value = val;
                    }
                    egui::ComboBox::from_id_salt("interval_unit_combo")
                        .width(54.0)
                        .selected_text(self.settings.interval_unit.label())
                        .show_ui(ui, |ui| {
                            for unit in IntervalUnit::ALL {
                                ui.selectable_value(
                                    &mut self.settings.interval_unit,
                                    unit,
                                    unit.label(),
                                );
                            }
                        });

                    ui.add_space(16.0);

                    ui.add_sized([label_w, 22.0], egui::Label::new("撮影枚数:"));
                    if let Some(val) = Self::render_fixed_numeric_input(
                        ui,
                        &mut self.target_count_text,
                        1,
                        MAX_TARGET_COUNT as u64,
                        num_box_w,
                    ) {
                        self.settings.target_count = val as u32;
                    }
                    ui.label("枚");
                });

                ui.add_space(4.0);

                // Row 3: Resize checkbox (22px)
                Self::fixed_row(ui, 22.0, |ui| {
                    if under_1280 {
                        let mut dummy_checked = false;
                        ui.add_enabled(
                            false,
                            egui::Checkbox::new(&mut dummy_checked, "長辺を1280pxに縮小"),
                        );
                        if let Some((w, h)) = streaming_res {
                            ui.label(
                                RichText::new(format!(
                                    "（現在 {w}×{h}：1280px未満のため選択不可）"
                                ))
                                .small()
                                .weak(),
                            );
                        }
                    } else {
                        ui.checkbox(&mut self.settings.resize_max_1280, "長辺を1280pxに縮小");
                    }
                });

                ui.add_space(4.0);

                // Row 4: Save directory (24px)
                let browse_btn_w = 54.0;
                let spacing = ui.spacing().item_spacing.x * 2.0;
                let edit_w = (CARD_INNER_W - label_w - browse_btn_w - spacing).max(160.0);

                Self::fixed_row(ui, 24.0, |ui| {
                    ui.add_sized([label_w, 22.0], egui::Label::new("保存先:"));
                    ui.add_sized(
                        [edit_w, 22.0],
                        egui::TextEdit::singleline(&mut self.save_dir_text),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_sized([browse_btn_w, 22.0], egui::Button::new("参照"))
                            .clicked()
                        {
                            let mut dialog = rfd::FileDialog::new();
                            let current = PathBuf::from(self.save_dir_text.trim());
                            if current.exists() {
                                dialog = dialog.set_directory(&current);
                            }
                            if let Some(folder) = dialog.pick_folder() {
                                self.save_dir_text = folder.to_string_lossy().to_string();
                                self.settings.save_dir = folder;
                            }
                        }
                    });
                });
            });

            ui.add_space(2.0);

            // Row 5: Format hint (14px)
            Self::fixed_row(ui, 14.0, |ui| {
                ui.add_space(label_w + ui.spacing().item_spacing.x);
                ui.label(
                    RichText::new("保存形式: yyyymmddhhmm-00001.jpg（開始日時-5桁連番）")
                        .small()
                        .weak(),
                );
            });
        });
    }

    fn render_controls_and_status(&mut self, ui: &mut egui::Ui) {
        let sched = self.scheduler.status_snapshot();
        let is_running = sched.is_running;
        let is_reconnecting = self.is_reconnecting();
        let saver_stats = self.save_worker.stats();
        let saved_files = saver_stats.saved_count.load(Ordering::Relaxed);
        let failed_files = saver_stats.failed_count.load(Ordering::Relaxed);
        let pending_saves = saver_stats.pending_count.load(Ordering::Relaxed);

        Self::uniform_card(ui, |ui| {
            // Row 1: Header (20px)
            Self::fixed_row(ui, 20.0, |ui| {
                ui.label(RichText::new("コントロール").strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pending_saves > 0 {
                        ui.label(
                            RichText::new(format!("保存処理中: {pending_saves}件"))
                                .small()
                                .weak(),
                        );
                    } else if saved_files > 0 {
                        ui.label(
                            RichText::new(format!("保存済: {saved_files}件"))
                                .small()
                                .weak(),
                        );
                    }
                });
            });

            ui.add_space(4.0);

            // Row 2: State + Progress (22px fixed, uniform font size)
            let (state_text, state_color) = if is_running && is_reconnecting {
                ("撮影中（カメラ再接続中）", Color32::from_rgb(245, 170, 60))
            } else if is_running {
                ("撮影中", Color32::from_rgb(75, 200, 120))
            } else if is_reconnecting {
                ("カメラ再接続中", Color32::from_rgb(245, 170, 60))
            } else {
                ("待機中", Color32::from_rgb(175, 185, 200))
            };

            let target_display = if is_running || (sched.finished_normally && sched.target_count > 0)
            {
                sched.target_count
            } else {
                self.parsed_target_count()
                    .unwrap_or(self.settings.target_count)
            };

            let completed_display = if is_running || sched.finished_normally {
                sched.completed_shots
            } else {
                0
            };

            Self::fixed_row(ui, 22.0, |ui| {
                ui.label(RichText::new("状態:").size(13.0));
                ui.label(RichText::new(state_text).size(13.0).strong().color(state_color));
                if is_running {
                    if let Some(st) = sched.start_time {
                        ui.label(
                            RichText::new(format!("（開始 {}）", st.format("%H:%M:%S")))
                                .size(11.5)
                                .weak(),
                        );
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("進捗: {completed_display} / {target_display} 枚"))
                            .size(13.0),
                    );
                });
            });

            ui.add_space(4.0);

            // Row 3: Progress bar (18px fixed)
            let fraction = if target_display > 0 && completed_display > 0 {
                (completed_display as f32 / target_display as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            Self::fixed_row(ui, 18.0, |ui| {
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .desired_width(CARD_INNER_W)
                        .desired_height(16.0)
                        .show_percentage(),
                );
            });

            ui.add_space(4.0);

            // Row 4: Countdown & Remaining (22px fixed, identical font size in idle & running!)
            let (next_label, rem_label, muted) = if is_running {
                let now = Local::now();
                let next_str = match sched.next_shot_time {
                    Some(t) => {
                        let rem = t.signed_duration_since(now).max(ChronoDuration::zero());
                        let std_dur = rem.to_std().unwrap_or(Duration::ZERO);
                        format_countdown(std_dur)
                    }
                    None => "--:--.-".to_string(),
                };

                let total_rem_str = match sched.estimated_end_time {
                    Some(end_t) => {
                        let rem = end_t.signed_duration_since(now).max(ChronoDuration::zero());
                        let std_dur = rem.to_std().unwrap_or(Duration::ZERO);
                        format!(
                            "{} (完了予定 {})",
                            format_remaining_jp(std_dur),
                            end_t.format("%H:%M:%S")
                        )
                    }
                    None => "-".to_string(),
                };

                (
                    format!("次回まで: {next_str}"),
                    format!("全体残り: {total_rem_str}"),
                    false,
                )
            } else {
                (
                    "次回まで: --:--.-".to_string(),
                    "全体残り: -".to_string(),
                    true,
                )
            };

            Self::fixed_row(ui, 22.0, |ui| {
                let next_rich = RichText::new(next_label).size(12.5).monospace();
                let rem_rich = RichText::new(rem_label).size(12.5);
                if muted {
                    ui.add(egui::Label::new(next_rich.weak()).truncate());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(egui::Label::new(rem_rich.weak()).truncate());
                    });
                } else {
                    ui.add(egui::Label::new(next_rich).truncate());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(egui::Label::new(rem_rich).truncate());
                    });
                }
            });

            ui.add_space(2.0);

            // Row 5: Reserved 1-line notice / completion / error row (20px fixed, truncated)
            Self::fixed_row(ui, 20.0, |ui| {
                if let Some(err) = &self.ui_error {
                    ui.add(
                        egui::Label::new(
                            RichText::new(err)
                                .size(11.5)
                                .color(Color32::from_rgb(240, 100, 90)),
                        )
                        .truncate(),
                    );
                } else if failed_files > 0 {
                    if let Some(save_err) = saver_stats.last_error_message() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "保存エラー ({failed_files}件): {save_err}"
                                ))
                                .size(11.5)
                                .color(Color32::from_rgb(240, 100, 90)),
                            )
                            .truncate(),
                        );
                    }
                } else if let Some(warn) = &sched.last_warning {
                    ui.add(
                        egui::Label::new(
                            RichText::new(warn)
                                .size(11.5)
                                .color(Color32::from_rgb(245, 180, 75)),
                        )
                        .truncate(),
                    );
                } else if !is_running && sched.finished_normally && sched.completed_shots > 0 {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "撮影完了: {} / {} 枚（セッション {}）",
                                sched.completed_shots, sched.target_count, sched.session_prefix
                            ))
                            .size(11.5)
                            .color(Color32::from_rgb(95, 200, 130)),
                        )
                        .truncate(),
                    );
                } else if !is_running && sched.stopped_by_user {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "撮影を中断しました（{}枚撮影済み）",
                                sched.last_stopped_shots
                            ))
                            .size(11.5)
                            .weak(),
                        )
                        .truncate(),
                    );
                } else {
                    ui.add(egui::Label::new(RichText::new(" ").size(11.5)).truncate());
                }
            });

            ui.add_space(4.0);

            // Row 6: Centered Start / Stop buttons (34px)
            let can_start = self.can_start(is_running);
            let gap = 16.0_f32;
            let btn_w = 200.0_f32;
            let total_btns_w = btn_w * 2.0 + gap;
            let left_pad = ((CARD_INNER_W - total_btns_w) * 0.5).max(0.0);

            Self::fixed_row(ui, 34.0, |ui| {
                if left_pad > 0.0 {
                    ui.add_space(left_pad);
                }

                let start_btn = egui::Button::new(
                    RichText::new("スタート (START)")
                        .strong()
                        .size(14.5)
                        .color(if can_start {
                            Color32::WHITE
                        } else {
                            Color32::from_rgb(160, 165, 175)
                        }),
                )
                .fill(if can_start {
                    Color32::from_rgb(38, 138, 78)
                } else {
                    Color32::from_rgb(55, 65, 60)
                })
                .min_size(Vec2::new(btn_w, 34.0));

                if ui.add_enabled(can_start, start_btn).clicked() {
                    self.start_shooting();
                }

                ui.add_space(gap - ui.spacing().item_spacing.x);

                let stop_btn = egui::Button::new(
                    RichText::new("ストップ (STOP)")
                        .strong()
                        .size(14.5)
                        .color(if is_running {
                            Color32::WHITE
                        } else {
                            Color32::from_rgb(160, 165, 175)
                        }),
                )
                .fill(if is_running {
                    Color32::from_rgb(185, 55, 55)
                } else {
                    Color32::from_rgb(70, 55, 55)
                })
                .min_size(Vec2::new(btn_w, 34.0));

                if ui.add_enabled(is_running, stop_btn).clicked() {
                    self.stop_shooting();
                }
            });
        });
    }
}

impl eframe::App for IntervalCameraApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(50));

        self.update_texture(ctx);

        let is_running = self.scheduler.is_running();

        let bg = ctx.style().visuals.panel_fill;

        // Top card anchored to exact 12px top/left/right margins
        egui::TopBottomPanel::top("top_camera_panel")
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(bg).inner_margin(egui::Margin {
                left: OUTER_MARGIN,
                right: OUTER_MARGIN,
                top: OUTER_MARGIN,
                bottom: 0,
            }))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                self.render_camera_settings(ui, is_running);
            });

        // Bottom two cards anchored to exact 12px bottom/left/right margins
        egui::TopBottomPanel::bottom("bottom_settings_controls_panel")
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(bg).inner_margin(egui::Margin {
                left: OUTER_MARGIN,
                right: OUTER_MARGIN,
                top: 0,
                bottom: OUTER_MARGIN,
            }))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                self.render_capture_settings(ui, is_running);
                ui.add_space(CARD_GAP as f32);
                self.render_controls_and_status(ui);
            });

        // Middle live view card fills the exact space between top and bottom with 8px gaps
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(bg).inner_margin(egui::Margin {
                left: OUTER_MARGIN,
                right: OUTER_MARGIN,
                top: CARD_GAP,
                bottom: CARD_GAP,
            }))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                self.render_live_view(ui);
            });
    }
}
