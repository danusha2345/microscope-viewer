mod camera;
mod settings;

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use camera::{
    apply_pixel_filters, capture_single_snapshot, compute_auto_brightness_step,
    estimate_mean_luma, find_best_format_index, list_cameras, probe_camera, start_camera,
    transform_rgba_into, CameraControlInfo, CameraDeviceInfo, CameraHandle, VideoFormatInfo,
};
use eframe::egui;
use settings::{
    calibrate_px_per_mm, compute_nice_scale_bar, default_snapshot_dir, load_settings_auto,
    pick_folder_dialog, save_settings_auto, AppSettings, Rotation, SavedControl,
};

fn run_probe() -> Result<(), String> {
    let cameras = list_cameras()?;
    println!("Found {} video capture device(s):", cameras.len());
    for cam in &cameras {
        println!("\n[{}] {}", cam.index, cam.name);
        println!("    symbolic_link: {}", cam.symbolic_link);
        match probe_camera(cam.index) {
            Ok((formats, controls)) => {
                println!("    formats ({}):", formats.len());
                for (i, f) in formats.iter().enumerate() {
                    println!(
                        "      {:2}. idx={:2} {}x{} @ {:.2} fps ({})",
                        i,
                        f.media_type_index,
                        f.width,
                        f.height,
                        f.fps(),
                        f.subtype_name
                    );
                }
                println!("    controls ({}):", controls.len());
                for c in &controls {
                    println!("      - {c}");
                }
            }
            Err(e) => {
                println!("    probe error: {e}");
            }
        }
    }
    Ok(())
}

fn find_preferred_camera(cameras: &[CameraDeviceInfo], saved_name: &str) -> usize {
    if !saved_name.is_empty() {
        if let Some(i) = cameras
            .iter()
            .position(|c| c.name.trim().eq_ignore_ascii_case(saved_name.trim()))
        {
            return i;
        }
    }
    cameras
        .iter()
        .position(|c| {
            let n = c.name.to_lowercase();
            n.contains("yw3609") || n.contains("micro") || n.contains("scope")
        })
        .unwrap_or(0)
}

fn localized_control_name(name: &str) -> &str {
    match name {
        "Brightness" => "Яркость",
        "Contrast" => "Контраст",
        "Hue" => "Оттенок",
        "Saturation" => "Насыщенность",
        "Sharpness" => "Резкость",
        "Gamma" => "Гамма",
        "ColorEnable" => "Цветность",
        "WhiteBalance" => "Баланс белого",
        "Backlight" => "Засветка",
        "Gain" => "Усиление",
        "Exposure" => "Выдержка",
        "Focus" => "Фокус",
        "Zoom" => "Зум",
        "Iris" => "Диафрагма",
        "Pan" => "Панорама",
        "Tilt" => "Наклон",
        "Roll" => "Крен",
        other => other,
    }
}

/// Computes new `(zoom, pan)` when zooming around `cursor_pos` inside `viewport_rect`
/// so the image point under the cursor stays stationary.
fn zoom_around_cursor(
    current_zoom: f32,
    current_pan: egui::Vec2,
    factor: f32,
    cursor_pos: egui::Pos2,
    viewport_center: egui::Pos2,
) -> (f32, egui::Vec2) {
    let new_zoom = (current_zoom * factor).clamp(1.0, 16.0);
    if new_zoom <= 1.001 {
        return (1.0, egui::Vec2::ZERO);
    }
    let ratio = new_zoom / current_zoom.max(1.0);
    let cursor_rel = cursor_pos - viewport_center;
    // Image center shifts so cursor_rel maps to the same normalized image coordinate.
    let new_pan = cursor_rel - (cursor_rel - current_pan) * ratio;
    (new_zoom, new_pan)
}

fn draw_pill_label(
    painter: &egui::Painter,
    anchor_center: egui::Pos2,
    text: &str,
    font_size: f32,
    fg: egui::Color32,
) {
    let galley = painter.layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(font_size),
        fg,
    );
    let pad = egui::vec2(7.0, 3.0);
    let rect = egui::Rect::from_center_size(anchor_center, galley.size() + pad * 2.0);
    painter.rect_filled(
        rect,
        4.0,
        egui::Color32::from_rgba_unmultiplied(12, 14, 18, 210),
    );
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 45)),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + pad, galley, fg);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewportTool {
    Zoom,
    Ruler,
    Calibrate,
    EditGrid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GridDragKind {
    Move,
    Resize,
}

struct MicroscopeApp {
    config_path: PathBuf,
    settings: AppSettings,
    last_saved_settings: AppSettings,
    settings_dirty_since: Option<Instant>,

    cameras: Vec<CameraDeviceInfo>,
    selected_camera: usize,
    formats: Vec<VideoFormatInfo>,
    selected_format: usize,
    handle: Option<CameraHandle>,

    // Frame & texture state
    texture: Option<egui::TextureHandle>,
    last_frame_id: u64,
    last_rgba: Vec<u8>,
    work_rgba: Vec<u8>,
    frame_w: u32,
    frame_h: u32,
    display_w: u32,
    display_h: u32,
    measured_fps: f32,
    format_label: String,
    error_msg: Option<String>,
    needs_texture_rebuild: bool,
    last_viewport_size: egui::Vec2,

    // Single unified viewport tool mode
    tool: ViewportTool,
    paused: bool,
    zoom: f32,
    pan: egui::Vec2,
    ui_controls: Vec<CameraControlInfo>,
    last_controls_version: u64,
    control_error: Option<String>,

    // Measurement ruler & calibration
    measure_p1: Option<egui::Pos2>,
    measure_p2: Option<egui::Pos2>,
    ruler_drag_end: Option<u8>,

    // Interactive grid editing
    grid_drag_kind: Option<GridDragKind>,

    // Auto-brightness state
    measured_luma: f32,
    last_auto_brightness_at: Instant,

    // Box-zoom selection (when zoom <= 1.0 in Zoom tool)
    zoom_box_start: Option<egui::Pos2>,
    zoom_box_current: Option<egui::Pos2>,

    // Status feedback
    status_note: String,
}

impl MicroscopeApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // Apply clean dark visual styling with comfortable spacing.
        let mut visuals = egui::Visuals::dark();
        visuals.window_corner_radius = egui::CornerRadius::same(6);
        visuals.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(24, 26, 31);
        visuals.panel_fill = egui::Color32::from_rgb(24, 26, 31);
        cc.egui_ctx.set_visuals(visuals);

        let (config_path, settings) = load_settings_auto();
        let last_saved_settings = settings.clone();
        let cameras = list_cameras().unwrap_or_default();
        let selected_camera = find_preferred_camera(&cameras, &settings.preferred_camera_name);

        let mut app = Self {
            config_path,
            settings,
            last_saved_settings,
            settings_dirty_since: None,
            cameras,
            selected_camera,
            formats: Vec::new(),
            selected_format: 0,
            handle: None,
            texture: None,
            last_frame_id: 0,
            last_rgba: Vec::new(),
            work_rgba: Vec::new(),
            frame_w: 0,
            frame_h: 0,
            display_w: 0,
            display_h: 0,
            measured_fps: 0.0,
            format_label: String::new(),
            error_msg: None,
            needs_texture_rebuild: false,
            last_viewport_size: egui::vec2(960.0, 720.0),
            tool: ViewportTool::Zoom,
            paused: false,
            zoom: 1.0,
            pan: egui::Vec2::ZERO,
            ui_controls: Vec::new(),
            last_controls_version: 0,
            control_error: None,
            measure_p1: None,
            measure_p2: None,
            ruler_drag_end: None,
            grid_drag_kind: None,
            measured_luma: 0.0,
            last_auto_brightness_at: Instant::now(),
            zoom_box_start: None,
            zoom_box_current: None,
            status_note: String::new(),
        };

        if !app.cameras.is_empty() {
            app.reload_camera_and_start(&cc.egui_ctx, true);
        } else {
            app.error_msg = Some("Видеокамеры не найдены.".to_string());
        }

        app
    }

    fn set_tool(&mut self, next: ViewportTool) {
        self.tool = next;
        self.zoom_box_start = None;
        self.zoom_box_current = None;
        self.grid_drag_kind = None;
        self.ruler_drag_end = None;
        if next == ViewportTool::EditGrid {
            self.settings.show_grid = true;
        }
    }

    fn clear_ruler_points(&mut self) {
        self.measure_p1 = None;
        self.measure_p2 = None;
        self.ruler_drag_end = None;
    }

    fn apply_calibration(&mut self) {
        let Some((p1, p2)) = self.measure_p1.zip(self.measure_p2) else {
            self.status_note = "Сначала отметьте 2 точки на кадре.".to_string();
            return;
        };
        let dist_px = (p2 - p1).length();
        match calibrate_px_per_mm(dist_px, self.settings.calibration_mm) {
            Ok(v) => {
                self.settings.px_per_mm = v;
                self.settings.is_calibrated = true;
                self.tool = ViewportTool::Ruler;
                self.save_settings_silent();
                self.status_note = format!("Масштаб задан: {v:.2} px/мм");
            }
            Err(e) => {
                self.status_note = format!("Ошибка калибровки: {e}");
            }
        }
    }

    fn save_settings_silent(&mut self) {
        if let Some(cam) = self.cameras.get(self.selected_camera) {
            self.settings.preferred_camera_name = cam.name.trim().to_string();
        }
        if let Some(f) = self.formats.get(self.selected_format) {
            self.settings.preferred_width = f.width;
            self.settings.preferred_height = f.height;
            self.settings.preferred_fps = f.fps().round() as u32;
            self.settings.preferred_subtype = f.subtype_name.clone();
        }
        match save_settings_auto(&mut self.config_path, &self.settings) {
            Ok(()) => {
                self.last_saved_settings = self.settings.clone();
                self.settings_dirty_since = None;
            }
            Err(e) => {
                self.status_note = format!("Ошибка сохранения настроек: {e}");
            }
        }
    }

    fn maybe_autosave_settings(&mut self) {
        if self.settings != self.last_saved_settings {
            let now = Instant::now();
            match self.settings_dirty_since {
                None => self.settings_dirty_since = Some(now),
                Some(since) if now.duration_since(since) >= Duration::from_millis(450) => {
                    self.save_settings_silent();
                }
                _ => {}
            }
        } else {
            self.settings_dirty_since = None;
        }
    }

    fn reload_camera_and_start(&mut self, ctx: &egui::Context, apply_saved_controls: bool) {
        if let Some(mut h) = self.handle.take() {
            h.stop();
        }
        self.error_msg = None;
        self.last_frame_id = 0;
        self.last_controls_version = 0;
        self.control_error = None;

        match probe_camera(self.selected_camera) {
            Ok((formats, controls)) => {
                self.selected_format = find_best_format_index(
                    &formats,
                    self.settings.preferred_width,
                    self.settings.preferred_height,
                    self.settings.preferred_fps,
                    &self.settings.preferred_subtype,
                );
                self.formats = formats;
                self.ui_controls = controls;
            }
            Err(e) => {
                self.formats.clear();
                self.ui_controls.clear();
                self.error_msg = Some(e);
                return;
            }
        }

        self.start_stream(ctx);

        if apply_saved_controls && !self.settings.saved_controls.is_empty() {
            if let Some(h) = &self.handle {
                let mut any_queued = false;
                for ctrl in &mut self.ui_controls {
                    if let Some(saved) = self.settings.saved_controls.get(ctrl.name) {
                        let clamped = saved.value.clamp(ctrl.min, ctrl.max);
                        let auto = saved.auto && ctrl.supports_auto;
                        ctrl.value = clamped;
                        ctrl.auto = auto;
                        h.queue_set(ctrl.kind, clamped, auto);
                        any_queued = true;
                    }
                }
                if any_queued {
                    // Refresh after applying saved values so the initial driver snapshot doesn't overwrite UI.
                    h.queue_refresh();
                }
            }
        }

        // Ensure pre_auto_brightness has a sensible baseline if started with auto_brightness = true.
        if self.settings.auto_brightness && self.settings.pre_auto_brightness.is_none() {
            self.settings.pre_auto_brightness = self
                .ui_controls
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case("Brightness"))
                .map(|c| c.default);
        }
    }

    fn start_stream(&mut self, ctx: &egui::Context) {
        if let Some(mut h) = self.handle.take() {
            h.stop();
        }
        self.last_frame_id = 0;
        self.error_msg = None;

        let desired = self.formats.get(self.selected_format).cloned();
        let ctx_clone = ctx.clone();
        self.handle = Some(start_camera(self.selected_camera, desired, move || {
            ctx_clone.request_repaint();
        }));
    }

    fn save_snapshot(&mut self) {
        if self.frame_w == 0 || self.frame_h == 0 || self.last_rgba.is_empty() {
            self.status_note = "Нет кадра для сохранения.".to_string();
            return;
        }
        let dir = PathBuf::from(&self.settings.snapshot_dir);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.status_note = format!("Ошибка создания папки: {e}");
            return;
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let path = dir.join(format!("microscope_{ts}.png"));

        let mut buf = Vec::new();
        let (tw, th) = transform_rgba_into(
            &self.last_rgba,
            self.frame_w,
            self.frame_h,
            self.settings.rotation.quarter_turns(),
            self.settings.flip_h,
            self.settings.flip_v,
            &mut buf,
        );
        apply_pixel_filters(&mut buf, self.settings.grayscale, self.settings.invert);

        match image::RgbaImage::from_raw(tw, th, buf) {
            Some(img) => match img.save(&path) {
                Ok(()) => {
                    self.status_note = format!("Снимок сохранён: {}", path.display());
                }
                Err(e) => {
                    self.status_note = format!("Ошибка сохранения PNG: {e}");
                }
            },
            None => {
                self.status_note = "Неверный буфер изображения.".to_string();
            }
        }
    }

    fn open_snapshot_folder(&mut self) {
        let dir = PathBuf::from(&self.settings.snapshot_dir);
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
    }

    fn fit_view(&mut self) {
        self.zoom = 1.0;
        self.pan = egui::Vec2::ZERO;
    }

    fn set_pixel_1to1(&mut self) {
        if self.display_w > 0 && self.display_h > 0 {
            let fit_scale = (self.last_viewport_size.x / self.display_w as f32)
                .min(self.last_viewport_size.y / self.display_h as f32)
                .max(0.01);
            self.zoom = (1.0 / fit_scale).clamp(1.0, 16.0);
            self.pan = egui::Vec2::ZERO;
        }
    }

    fn upload_texture(&mut self, ctx: &egui::Context) {
        if self.frame_w == 0 || self.frame_h == 0 || self.last_rgba.is_empty() {
            return;
        }
        let no_transform = self.settings.rotation == Rotation::Deg0
            && !self.settings.flip_h
            && !self.settings.flip_v;
        let no_filters = !self.settings.grayscale && !self.settings.invert;

        let color_image = if no_transform && no_filters {
            // Fast path: zero intermediate buffer copy on 4K@60fps!
            self.display_w = self.frame_w;
            self.display_h = self.frame_h;
            egui::ColorImage::from_rgba_unmultiplied(
                [self.frame_w as usize, self.frame_h as usize],
                &self.last_rgba,
            )
        } else {
            let (tw, th) = transform_rgba_into(
                &self.last_rgba,
                self.frame_w,
                self.frame_h,
                self.settings.rotation.quarter_turns(),
                self.settings.flip_h,
                self.settings.flip_v,
                &mut self.work_rgba,
            );
            apply_pixel_filters(
                &mut self.work_rgba,
                self.settings.grayscale,
                self.settings.invert,
            );
            self.display_w = tw;
            self.display_h = th;
            egui::ColorImage::from_rgba_unmultiplied(
                [tw as usize, th as usize],
                &self.work_rgba,
            )
        };

        match &mut self.texture {
            Some(tex) => tex.set(color_image, egui::TextureOptions::LINEAR),
            None => {
                self.texture = Some(ctx.load_texture(
                    "microscope_frame",
                    color_image,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
        self.needs_texture_rebuild = false;
    }

    fn pull_latest_frame(&mut self, ctx: &egui::Context) {
        let Some(handle) = &self.handle else {
            return;
        };

        if let Ok(sc) = handle.controls.lock() {
            if sc.version != self.last_controls_version {
                self.last_controls_version = sc.version;
                self.ui_controls = sc.items.clone();
                self.control_error = sc.last_error.clone();
            }
        }

        if self.paused {
            if self.needs_texture_rebuild {
                self.upload_texture(ctx);
            }
            return;
        }

        let got_new = if let Ok(mut fb) = handle.latest.lock() {
            if fb.error.is_some() {
                self.error_msg = fb.error.clone();
                self.measured_fps = 0.0;
                false
            } else {
                self.measured_fps = fb.fps;
                if fb.frame_id != self.last_frame_id
                    && fb.width > 0
                    && fb.height > 0
                    && !fb.rgba.is_empty()
                {
                    self.last_frame_id = fb.frame_id;
                    self.frame_w = fb.width;
                    self.frame_h = fb.height;
                    self.format_label = fb.format_label.clone();
                    self.error_msg = None;
                    std::mem::swap(&mut self.last_rgba, &mut fb.rgba);
                    true
                } else {
                    false
                }
            }
        } else {
            false
        };

        if got_new || self.needs_texture_rebuild {
            if got_new {
                self.measured_luma = estimate_mean_luma(&self.last_rgba);
                self.maybe_step_auto_brightness();
            }
            self.upload_texture(ctx);
        }
    }

    fn maybe_step_auto_brightness(&mut self) {
        if !self.settings.auto_brightness || self.paused {
            return;
        }
        if self.last_auto_brightness_at.elapsed() < Duration::from_millis(220) {
            return;
        }
        self.last_auto_brightness_at = Instant::now();

        let Some(ctrl) = self
            .ui_controls
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case("Brightness"))
        else {
            return;
        };
        if ctrl.auto {
            return;
        }
        if let Some(next) = compute_auto_brightness_step(
            ctrl.value,
            ctrl.min,
            ctrl.max,
            ctrl.step,
            self.measured_luma,
            self.settings.auto_brightness_target,
        ) {
            ctrl.value = next;
            if let Some(h) = &self.handle {
                h.queue_set(ctrl.kind, next, false);
            }
            self.settings.saved_controls.insert(
                ctrl.name.to_string(),
                SavedControl {
                    value: next,
                    auto: false,
                },
            );
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let mut toggle_pause = false;
        let mut do_snap = false;
        let mut do_fit = false;
        let mut toggle_grid = false;
        let mut toggle_cross = false;
        let mut toggle_ruler = false;
        let mut do_rotate = false;
        let mut escape = false;

        ctx.input(|i| {
            toggle_pause = i.key_pressed(egui::Key::Space);
            do_snap = i.key_pressed(egui::Key::S);
            do_fit = i.key_pressed(egui::Key::F);
            toggle_grid = i.key_pressed(egui::Key::G);
            toggle_cross = i.key_pressed(egui::Key::C);
            toggle_ruler = i.key_pressed(egui::Key::M);
            do_rotate = i.key_pressed(egui::Key::R);
            escape = i.key_pressed(egui::Key::Escape);
        });

        if toggle_pause {
            self.paused = !self.paused;
        }
        if do_snap {
            self.save_snapshot();
        }
        if do_fit {
            self.fit_view();
        }
        if toggle_grid {
            self.settings.show_grid = !self.settings.show_grid;
            if !self.settings.show_grid && self.tool == ViewportTool::EditGrid {
                self.set_tool(ViewportTool::Zoom);
            }
        }
        if toggle_cross {
            self.settings.show_crosshair = !self.settings.show_crosshair;
        }
        if toggle_ruler {
            if self.tool == ViewportTool::Ruler {
                self.set_tool(ViewportTool::Zoom);
            } else {
                self.set_tool(ViewportTool::Ruler);
            }
        }
        if do_rotate {
            self.settings.rotation = self.settings.rotation.next();
            self.clear_ruler_points();
            self.needs_texture_rebuild = true;
        }
        if escape {
            self.set_tool(ViewportTool::Zoom);
        }
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("toolbar")
            .exact_height(36.0)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if ui
                        .selectable_label(self.settings.show_sidebar, "◧ Панель")
                        .on_hover_text("Показать / скрыть боковую панель настроек")
                        .clicked()
                    {
                        self.settings.show_sidebar = !self.settings.show_sidebar;
                    }

                    ui.separator();

                    if ui
                        .selectable_label(
                            self.paused,
                            if self.paused { "▶ Пуск" } else { "⏸ Пауза" },
                        )
                        .on_hover_text("Пауза видеопотока (Пробел)")
                        .clicked()
                    {
                        self.paused = !self.paused;
                    }
                    if ui
                        .button("📷 Снимок")
                        .on_hover_text("Сохранить кадр в PNG (клавиша S)")
                        .clicked()
                    {
                        self.save_snapshot();
                    }
                    if ui
                        .button("📂")
                        .on_hover_text("Открыть папку со снимками")
                        .clicked()
                    {
                        self.open_snapshot_folder();
                    }

                    ui.separator();

                    // Unified mutually-exclusive tool selector
                    ui.label("Режим:");
                    if ui
                        .selectable_label(self.tool == ViewportTool::Zoom, "🔍 Зум")
                        .on_hover_text(
                            "ЛКМ рамка — увеличить область; при зуме ЛКМ — двигать, ПКМ — сбросить в Fit",
                        )
                        .clicked()
                    {
                        self.set_tool(ViewportTool::Zoom);
                    }
                    if ui
                        .selectable_label(self.tool == ViewportTool::Ruler, "📏 Линейка")
                        .on_hover_text(
                            "Измерение расстояний (клавиша M). Концы линии можно двигать мышью, ПКМ — сбросить точки",
                        )
                        .clicked()
                    {
                        let next = if self.tool == ViewportTool::Ruler {
                            ViewportTool::Zoom
                        } else {
                            ViewportTool::Ruler
                        };
                        self.set_tool(next);
                    }
                    if ui
                        .selectable_label(self.tool == ViewportTool::Calibrate, "🎯 Калибровка")
                        .on_hover_text("Выделить отрезок известной длины и задать масштаб мм")
                        .clicked()
                    {
                        if self.tool == ViewportTool::Calibrate {
                            self.set_tool(ViewportTool::Zoom);
                        } else {
                            self.clear_ruler_points();
                            self.set_tool(ViewportTool::Calibrate);
                        }
                    }
                    if ui
                        .selectable_label(self.tool == ViewportTool::EditGrid, "⊞ Правка сетки")
                        .on_hover_text("Двигать сетку и менять её шаг мышью прямо на кадре")
                        .clicked()
                    {
                        let next = if self.tool == ViewportTool::EditGrid {
                            ViewportTool::Zoom
                        } else {
                            ViewportTool::EditGrid
                        };
                        self.set_tool(next);
                    }

                    ui.separator();

                    // View & zoom shortcuts
                    if ui
                        .button("Fit")
                        .on_hover_text("Вписать в окно (клавиша F или ПКМ при зуме)")
                        .clicked()
                    {
                        self.fit_view();
                    }
                    if ui
                        .button("1:1")
                        .on_hover_text("Масштаб пиксель-в-пиксель (100% сенсора)")
                        .clicked()
                    {
                        self.set_pixel_1to1();
                    }
                    if ui
                        .button(format!("↻ {}", self.settings.rotation.label()))
                        .on_hover_text("Повернуть кадр на 90° (клавиша R)")
                        .clicked()
                    {
                        self.settings.rotation = self.settings.rotation.next();
                        self.clear_ruler_points();
                        self.needs_texture_rebuild = true;
                    }

                    ui.separator();

                    // Compact overlay toggles
                    ui.toggle_value(&mut self.settings.show_crosshair, "✛ Центр")
                        .on_hover_text("Перекрестие в центре кадра (клавиша C)");
                    if ui
                        .toggle_value(&mut self.settings.show_grid, "# Сетка")
                        .on_hover_text("Показать сетку (клавиша G)")
                        .changed()
                        && !self.settings.show_grid
                        && self.tool == ViewportTool::EditGrid
                    {
                        self.set_tool(ViewportTool::Zoom);
                    }
                    if ui
                        .add_enabled(
                            self.settings.is_calibrated,
                            egui::Button::new("Шкала").selected(self.settings.show_scale_bar),
                        )
                        .on_hover_text(if self.settings.is_calibrated {
                            "Динамическая шкала масштаба в правом нижнем углу"
                        } else {
                            "Шкала появится после калибровки масштаба"
                        })
                        .clicked()
                    {
                        self.settings.show_scale_bar = !self.settings.show_scale_bar;
                    }
                });
            });
    }

    fn render_status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("statusbar")
            .exact_height(24.0)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let cam_name = self
                        .cameras
                        .get(self.selected_camera)
                        .map(|c| c.name.trim())
                        .unwrap_or("—");
                    ui.small(format!("📷 {cam_name}"));
                    ui.separator();
                    if self.frame_w > 0 && self.frame_h > 0 {
                        let scale_str = if self.settings.is_calibrated {
                            format!("{:.1} px/мм", self.settings.px_per_mm)
                        } else {
                            "не откалибровано".to_string()
                        };
                        ui.small(format!(
                            "{}  |  {:.1} FPS  |  Зум {:.0}%  |  {}",
                            self.format_label,
                            self.measured_fps,
                            self.zoom * 100.0,
                            scale_str
                        ));
                    } else {
                        ui.small("Ожидание видеопотока...");
                    }
                    if !self.status_note.is_empty() {
                        ui.separator();
                        ui.small(
                            egui::RichText::new(&self.status_note)
                                .color(egui::Color32::from_rgb(130, 210, 255)),
                        );
                    }
                });
            });
    }

    fn render_sidebar(&mut self, ctx: &egui::Context) {
        if !self.settings.show_sidebar {
            return;
        }
        egui::SidePanel::left("sidebar")
            .default_width(355.0)
            .min_width(325.0)
            .max_width(460.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(4.0);

                    // 1. Camera & Format
                    egui::CollapsingHeader::new(egui::RichText::new("📷 Камера и режим").strong())
                        .default_open(true)
                        .show(ui, |ui| {
                            let prev_cam = self.selected_camera;
                            let prev_fmt = self.selected_format;
                            egui::Grid::new("cam_fmt_grid")
                                .num_columns(2)
                                .spacing([8.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label("Камера:");
                                    ui.horizontal(|ui| {
                                        let current_cam_label = self
                                            .cameras
                                            .get(self.selected_camera)
                                            .map(|c| format!("[{}] {}", c.index, c.name.trim()))
                                            .unwrap_or_else(|| "Нет камер".to_string());
                                        egui::ComboBox::from_id_salt("cam_select")
                                            .selected_text(current_cam_label)
                                            .width(210.0)
                                            .show_ui(ui, |ui| {
                                                for (i, cam) in self.cameras.iter().enumerate() {
                                                    ui.selectable_value(
                                                        &mut self.selected_camera,
                                                        i,
                                                        format!("[{}] {}", cam.index, cam.name.trim()),
                                                    );
                                                }
                                            });
                                        if ui
                                            .button("🔄")
                                            .on_hover_text("Обновить список камер")
                                            .clicked()
                                        {
                                            self.cameras = list_cameras().unwrap_or_default();
                                            if self.selected_camera >= self.cameras.len() {
                                                self.selected_camera = 0;
                                            }
                                            if !self.cameras.is_empty() {
                                                self.reload_camera_and_start(ctx, true);
                                            }
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("Формат:");
                                    let current_fmt_label = self
                                        .formats
                                        .get(self.selected_format)
                                        .map(|f| f.label())
                                        .unwrap_or_else(|| "auto".to_string());
                                    egui::ComboBox::from_id_salt("fmt_select")
                                        .selected_text(current_fmt_label)
                                        .width(242.0)
                                        .show_ui(ui, |ui| {
                                            for (i, f) in self.formats.iter().enumerate() {
                                                ui.selectable_value(
                                                    &mut self.selected_format,
                                                    i,
                                                    f.label(),
                                                );
                                            }
                                        });
                                    ui.end_row();
                                });

                            if self.selected_camera != prev_cam {
                                self.reload_camera_and_start(ctx, true);
                                self.save_settings_silent();
                            } else if self.selected_format != prev_fmt {
                                self.start_stream(ctx);
                                self.save_settings_silent();
                            }
                        });

                    ui.add_space(4.0);

                    // 2. UVC Hardware Controls + Auto-brightness
                    egui::CollapsingHeader::new(
                        egui::RichText::new("☀ Настройки сенсора (UVC)").strong(),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .small_button("↻ Перечитать")
                                .on_hover_text("Обновить текущие значения с камеры")
                                .clicked()
                            {
                                if let Some(h) = &self.handle {
                                    h.queue_refresh();
                                }
                            }
                            if ui
                                .small_button("Сбросить всё")
                                .on_hover_text("Вернуть все параметры UVC к заводским")
                                .clicked()
                            {
                                if let Some(h) = &self.handle {
                                    h.queue_reset_all();
                                }
                                self.settings.auto_brightness = false;
                                self.settings.pre_auto_brightness = None;
                                self.settings.saved_controls.clear();
                                self.save_settings_silent();
                            }
                        });

                        if let Some(err) = &self.control_error {
                            ui.colored_label(egui::Color32::LIGHT_RED, err);
                        }

                        // Auto-brightness card
                        let has_brightness = self
                            .ui_controls
                            .iter()
                            .any(|c| c.name.eq_ignore_ascii_case("Brightness"));
                        if has_brightness {
                            let prev_auto = self.settings.auto_brightness;
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut self.settings.auto_brightness, "Автояркость")
                                    .on_hover_text(
                                        "Автоматически подстраивает яркость; при выключении возвращает исходное значение",
                                    );
                                ui.add(
                                    egui::ProgressBar::new(
                                        (self.measured_luma / 255.0).clamp(0.0, 1.0),
                                    )
                                    .desired_width(120.0)
                                    .text(format!("кадр {:.0}/255", self.measured_luma)),
                                );
                            });
                            if self.settings.auto_brightness != prev_auto {
                                if self.settings.auto_brightness {
                                    self.settings.pre_auto_brightness = self
                                        .ui_controls
                                        .iter()
                                        .find(|c| c.name.eq_ignore_ascii_case("Brightness"))
                                        .map(|c| c.value);
                                } else if let Some(prev_val) =
                                    self.settings.pre_auto_brightness.take()
                                {
                                    if let Some(ctrl) = self
                                        .ui_controls
                                        .iter_mut()
                                        .find(|c| c.name.eq_ignore_ascii_case("Brightness"))
                                    {
                                        let restored = prev_val.clamp(ctrl.min, ctrl.max);
                                        ctrl.value = restored;
                                        ctrl.auto = false;
                                        if let Some(h) = &self.handle {
                                            h.queue_set(ctrl.kind, restored, false);
                                        }
                                        self.settings.saved_controls.insert(
                                            ctrl.name.to_string(),
                                            SavedControl {
                                                value: restored,
                                                auto: false,
                                            },
                                        );
                                        self.status_note =
                                            format!("Яркость возвращена: {restored}");
                                    }
                                }
                            }
                            if self.settings.auto_brightness {
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.settings.auto_brightness_target,
                                        30.0..=225.0,
                                    )
                                    .text("Целевая яркость"),
                                );
                            }
                            ui.separator();
                        }

                        if self.ui_controls.is_empty() {
                            ui.label("Аппаратные параметры не обнаружены.");
                        } else {
                            let mut changed = Vec::new();
                            let mut reset_names = Vec::new();
                            let mut disable_auto_brightness = false;

                            // Uniform slider width so all buttons and labels align vertically!
                            let prev_slider_w = ui.spacing().slider_width;
                            ui.spacing_mut().slider_width = 105.0;

                            egui::Grid::new("uvc_controls_grid")
                                .num_columns(4)
                                .spacing([6.0, 5.0])
                                .show(ui, |ui| {
                                    for ctrl in &mut self.ui_controls {
                                        let ru_name = localized_control_name(ctrl.name);
                                        let mut auto_changed = false;
                                        let mut reset_this = false;

                                        let resp = ui
                                            .push_id(ctrl.name, |ui| {
                                                ui.add_enabled(
                                                    !ctrl.auto,
                                                    egui::Slider::new(
                                                        &mut ctrl.value,
                                                        ctrl.min..=ctrl.max,
                                                    )
                                                    .step_by(ctrl.step as f64),
                                                )
                                            })
                                            .inner
                                            .on_hover_text(format!(
                                                "{} ({}) — двойной клик: сброс к {}",
                                                ru_name, ctrl.name, ctrl.default
                                            ));

                                        if ui
                                            .small_button("↺")
                                            .on_hover_text(format!(
                                                "Сбросить «{}» к {}",
                                                ru_name, ctrl.default
                                            ))
                                            .clicked()
                                        {
                                            reset_this = true;
                                        }

                                        let lbl = ui
                                            .add(
                                                egui::Label::new(ru_name)
                                                    .sense(egui::Sense::click()),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!(
                                                "Двойной клик — сброс к {}",
                                                ctrl.default
                                            ));
                                        if lbl.double_clicked() {
                                            reset_this = true;
                                        }

                                        if ctrl.supports_auto {
                                            if ui.checkbox(&mut ctrl.auto, "Auto").changed() {
                                                auto_changed = true;
                                            }
                                        } else {
                                            ui.label("");
                                        }

                                        let ptr_dbl = ui.input(|i| {
                                            i.pointer
                                                .button_double_clicked(egui::PointerButton::Primary)
                                                && i.pointer.interact_pos().is_some_and(|p| {
                                                    lbl.rect.contains(p) || resp.rect.contains(p)
                                                })
                                        });
                                        if resp.double_clicked() || ptr_dbl {
                                            reset_this = true;
                                        }

                                        if reset_this {
                                            let def_auto = ctrl.default_auto_flag();
                                            ctrl.value = ctrl.default;
                                            ctrl.auto = def_auto;
                                            changed.push((
                                                ctrl.name.to_string(),
                                                ctrl.kind,
                                                ctrl.default,
                                                def_auto,
                                            ));
                                            reset_names.push(ru_name.to_string());
                                            if ctrl.name.eq_ignore_ascii_case("Brightness") {
                                                disable_auto_brightness = true;
                                            }
                                        } else if resp.changed() || auto_changed {
                                            changed.push((
                                                ctrl.name.to_string(),
                                                ctrl.kind,
                                                ctrl.value,
                                                ctrl.auto,
                                            ));
                                            if ctrl.name.eq_ignore_ascii_case("Brightness") {
                                                disable_auto_brightness = true;
                                            }
                                        }

                                        ui.end_row();
                                    }
                                });

                            ui.spacing_mut().slider_width = prev_slider_w;

                            if disable_auto_brightness && self.settings.auto_brightness {
                                self.settings.auto_brightness = false;
                                self.settings.pre_auto_brightness = None;
                            }
                            if !changed.is_empty() {
                                if let Some(h) = &self.handle {
                                    for (name, kind, val, auto) in changed {
                                        h.queue_set(kind, val, auto);
                                        self.settings
                                            .saved_controls
                                            .insert(name, SavedControl { value: val, auto });
                                    }
                                }
                            }
                            if let Some(last) = reset_names.last() {
                                self.status_note = format!("Сброшено к умолчанию: {last}");
                            }
                        }
                    });

                    ui.add_space(4.0);

                    // 3. Orientation & Filters
                    egui::CollapsingHeader::new(
                        egui::RichText::new("🖼 Ориентация и фильтры").strong(),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Поворот:");
                            for rot in [
                                Rotation::Deg0,
                                Rotation::Deg90,
                                Rotation::Deg180,
                                Rotation::Deg270,
                            ] {
                                if ui
                                    .selectable_value(&mut self.settings.rotation, rot, rot.label())
                                    .changed()
                                {
                                    self.clear_ruler_points();
                                    self.needs_texture_rebuild = true;
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut self.settings.flip_h, "Зеркало H").changed() {
                                self.clear_ruler_points();
                                self.needs_texture_rebuild = true;
                            }
                            if ui.checkbox(&mut self.settings.flip_v, "Зеркало V").changed() {
                                self.clear_ruler_points();
                                self.needs_texture_rebuild = true;
                            }
                            if ui.checkbox(&mut self.settings.grayscale, "Ч/Б").changed() {
                                self.needs_texture_rebuild = true;
                            }
                            if ui.checkbox(&mut self.settings.invert, "Инверт").changed() {
                                self.needs_texture_rebuild = true;
                            }
                        });
                    });

                    ui.add_space(4.0);

                    // 4. Measurements & Calibration
                    egui::CollapsingHeader::new(
                        egui::RichText::new("📏 Линейка и калибровка").strong(),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let is_ruler = self.tool == ViewportTool::Ruler;
                            if ui.selectable_label(is_ruler, "📏 Измерять").clicked() {
                                self.set_tool(if is_ruler {
                                    ViewportTool::Zoom
                                } else {
                                    ViewportTool::Ruler
                                });
                            }
                            let is_cal = self.tool == ViewportTool::Calibrate;
                            if ui.selectable_label(is_cal, "🎯 Калибровать").clicked() {
                                if is_cal {
                                    self.set_tool(ViewportTool::Zoom);
                                } else {
                                    self.clear_ruler_points();
                                    self.set_tool(ViewportTool::Calibrate);
                                }
                            }
                            if (self.measure_p1.is_some() || self.measure_p2.is_some())
                                && ui.button("Очистить").clicked()
                            {
                                self.clear_ruler_points();
                            }
                        });

                        if let (Some(p1), Some(p2)) = (self.measure_p1, self.measure_p2) {
                            let dist_px = (p2 - p1).length();
                            let text = if self.settings.is_calibrated {
                                let dist_mm = dist_px / self.settings.px_per_mm.max(0.001);
                                let dist_um = dist_mm * 1000.0;
                                format!(
                                    "Отрезок: {dist_mm:.3} мм  ({dist_um:.0} мкм  |  {dist_px:.1} px)"
                                )
                            } else {
                                format!("Отрезок: {dist_px:.1} px (нужна калибровка для мм)")
                            };
                            ui.label(
                                egui::RichText::new(text)
                                    .color(egui::Color32::YELLOW)
                                    .strong(),
                            );
                        }

                        ui.horizontal(|ui| {
                            ui.label("Масштаб (px/мм):");
                            if ui
                                .add(
                                    egui::DragValue::new(&mut self.settings.px_per_mm)
                                        .speed(0.5)
                                        .range(1.0..=20000.0),
                                )
                                .changed()
                            {
                                self.settings.is_calibrated = true;
                            }
                            if self.settings.is_calibrated && ui.small_button("Сброс").clicked() {
                                self.settings.is_calibrated = false;
                                self.save_settings_silent();
                            }
                        });

                        if self.tool == ViewportTool::Calibrate {
                            ui.separator();
                            if self.measure_p1.is_some() && self.measure_p2.is_some() {
                                ui.horizontal(|ui| {
                                    ui.label("Длина отрезка:");
                                    ui.add(
                                        egui::DragValue::new(&mut self.settings.calibration_mm)
                                            .speed(0.1)
                                            .range(0.01..=1000.0)
                                            .suffix(" мм"),
                                    );
                                    if ui.button("✓ Задать").clicked() {
                                        self.apply_calibration();
                                    }
                                });
                            } else {
                                ui.small("Отметьте на кадре 2 точки известного размера.");
                            }
                        }
                    });

                    ui.add_space(4.0);

                    // 5. Grid Configuration
                    egui::CollapsingHeader::new(egui::RichText::new("⊞ Настройки сетки").strong())
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui
                                    .checkbox(&mut self.settings.show_grid, "Показать сетку")
                                    .changed()
                                    && !self.settings.show_grid
                                    && self.tool == ViewportTool::EditGrid
                                {
                                    self.set_tool(ViewportTool::Zoom);
                                }
                                let is_edit = self.tool == ViewportTool::EditGrid;
                                if ui
                                    .selectable_label(is_edit, "Править мышью")
                                    .clicked()
                                {
                                    self.set_tool(if is_edit {
                                        ViewportTool::Zoom
                                    } else {
                                        ViewportTool::EditGrid
                                    });
                                }
                            });
                            ui.add(
                                egui::Slider::new(&mut self.settings.grid_cols, 2..=64)
                                    .text("Столбцы"),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.settings.grid_rows, 2..=64)
                                    .text("Строки"),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.settings.grid_scale, 0.2..=4.0)
                                    .text("Шаг"),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.settings.grid_offset_x, -0.5..=0.5)
                                    .text("Сдвиг X"),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.settings.grid_offset_y, -0.5..=0.5)
                                    .text("Сдвиг Y"),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.settings.grid_thickness, 0.5..=5.0)
                                    .text("Толщина"),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.settings.grid_alpha, 15..=255)
                                    .text("Прозрачность"),
                            );
                            ui.horizontal(|ui| {
                                ui.label("Цвет:");
                                ui.color_edit_button_srgb(&mut self.settings.grid_color);
                                if ui.small_button("Бирюза").clicked() {
                                    self.settings.grid_color = [0, 220, 180];
                                }
                                if ui.small_button("Жёлтый").clicked() {
                                    self.settings.grid_color = [255, 220, 60];
                                }
                                if ui.small_button("Белый").clicked() {
                                    self.settings.grid_color = [240, 240, 240];
                                }
                                if ui.small_button("Сброс").clicked() {
                                    self.settings.grid_offset_x = 0.0;
                                    self.settings.grid_offset_y = 0.0;
                                    self.settings.grid_scale = 1.0;
                                    self.settings.grid_cols = 10;
                                    self.settings.grid_rows = 10;
                                }
                            });
                        });

                    ui.add_space(4.0);

                    // 6. Snapshots & Configuration
                    egui::CollapsingHeader::new(
                        egui::RichText::new("💾 Снимки и настройки").strong(),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.label("Папка для снимков:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings.snapshot_dir)
                                .desired_width(f32::INFINITY)
                                .hint_text("Путь к папке снимков..."),
                        );
                        ui.horizontal(|ui| {
                            if ui
                                .button("📁 Выбрать...")
                                .on_hover_text("Выбрать папку через системный диалог Windows")
                                .clicked()
                            {
                                if let Some(picked) =
                                    pick_folder_dialog(&self.settings.snapshot_dir)
                                {
                                    self.settings.snapshot_dir = picked;
                                    self.save_settings_silent();
                                    self.status_note = format!(
                                        "Папка снимков: {}",
                                        self.settings.snapshot_dir
                                    );
                                }
                            }
                            if ui
                                .button("📂 Открыть")
                                .on_hover_text("Открыть папку снимков в Проводнике")
                                .clicked()
                            {
                                self.open_snapshot_folder();
                            }
                            if ui
                                .small_button("По умолчанию")
                                .on_hover_text("Папка snapshots рядом с программой")
                                .clicked()
                            {
                                self.settings.snapshot_dir =
                                    default_snapshot_dir().to_string_lossy().to_string();
                                self.save_settings_silent();
                            }
                        });
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("💾 Сохранить настройки").clicked() {
                                self.save_settings_silent();
                                self.status_note =
                                    format!("Сохранено: {}", self.config_path.display());
                            }
                        });
                        ui.small(
                            "Space — пауза · S — снимок · F — вписать · R — поворот 90°\n\
                             G — сетка · C — центр · M — линейка · Esc — режим Зум\n\
                             Колесо — зум под курсор · СКМ — сдвиг при зуме · ПКМ — сброс",
                        );
                    });
                });
            });
    }

    fn render_viewport(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::from_rgb(14, 15, 18)))
            .show(ctx, |ui| {
                let avail = ui.available_size();
                self.last_viewport_size = avail;
                let (viewport_rect, response) =
                    ui.allocate_exact_size(avail, egui::Sense::click_and_drag());

                // 1. Scroll wheel zooms smoothly around the cursor!
                if response.hovered() {
                    let scroll = ui.input(|i| i.smooth_scroll_delta.y);
                    if scroll.abs() > 0.1 {
                        let factor = (scroll * 0.002).exp();
                        let cursor = ui
                            .input(|i| i.pointer.hover_pos())
                            .unwrap_or_else(|| viewport_rect.center());
                        let (nz, np) = zoom_around_cursor(
                            self.zoom,
                            self.pan,
                            factor,
                            cursor,
                            viewport_rect.center(),
                        );
                        self.zoom = nz;
                        self.pan = np;
                    }
                }

                // 2. Middle mouse drag pans whenever zoomed in, regardless of active tool!
                if self.zoom > 1.001 && response.dragged_by(egui::PointerButton::Middle) {
                    self.pan += response.drag_delta();
                }

                // 3. Left mouse drag pans in Zoom mode when already zoomed in.
                if self.tool == ViewportTool::Zoom
                    && self.zoom > 1.001
                    && response.dragged_by(egui::PointerButton::Primary)
                {
                    self.pan += response.drag_delta();
                }

                // 4. Right-click context action:
                // - In Ruler/Calibrate with points: clear points first; if already empty & zoomed -> Fit.
                // - Otherwise when zoomed in -> Fit.
                if response.secondary_clicked() {
                    if matches!(self.tool, ViewportTool::Ruler | ViewportTool::Calibrate)
                        && (self.measure_p1.is_some() || self.measure_p2.is_some())
                    {
                        self.clear_ruler_points();
                    } else if self.zoom > 1.001 {
                        self.fit_view();
                    }
                }

                if self.zoom <= 1.001 {
                    self.pan = egui::Vec2::ZERO;
                }

                if let Some(err) = &self.error_msg {
                    ui.painter().text(
                        viewport_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        err,
                        egui::FontId::proportional(16.0),
                        egui::Color32::LIGHT_RED,
                    );
                    return;
                }

                let Some(tex) = &self.texture else {
                    ui.painter().text(
                        viewport_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "Подключение к камере...",
                        egui::FontId::proportional(16.0),
                        egui::Color32::GRAY,
                    );
                    return;
                };

                let img_w = self.display_w.max(1) as f32;
                let img_h = self.display_h.max(1) as f32;
                let fit_scale = (viewport_rect.width() / img_w)
                    .min(viewport_rect.height() / img_h)
                    .max(0.01);
                let draw_size = egui::vec2(img_w, img_h) * fit_scale * self.zoom;
                let max_pan_x = ((draw_size.x - viewport_rect.width()) * 0.5).max(0.0);
                let max_pan_y = ((draw_size.y - viewport_rect.height()) * 0.5).max(0.0);
                self.pan.x = self.pan.x.clamp(-max_pan_x, max_pan_x);
                self.pan.y = self.pan.y.clamp(-max_pan_y, max_pan_y);
                let center = viewport_rect.center() + self.pan;
                let img_rect = egui::Rect::from_center_size(center, draw_size);

                // 5. Box-zoom selection when in Zoom tool and zoom == 1.0
                if self.tool == ViewportTool::Zoom && self.zoom <= 1.001 {
                    if response.drag_started_by(egui::PointerButton::Primary) {
                        self.zoom_box_start = response.interact_pointer_pos();
                        self.zoom_box_current = self.zoom_box_start;
                    }
                    if response.dragged_by(egui::PointerButton::Primary) {
                        self.zoom_box_current = response.interact_pointer_pos();
                    }
                    if response.drag_stopped_by(egui::PointerButton::Primary) {
                        if let (Some(p1), Some(p2)) =
                            (self.zoom_box_start.take(), self.zoom_box_current.take())
                        {
                            let sel = egui::Rect::from_two_pos(p1, p2).intersect(img_rect);
                            if sel.width() >= 12.0 && sel.height() >= 12.0 {
                                let rel_cx = (sel.center().x - img_rect.center().x)
                                    / img_rect.width().max(1.0);
                                let rel_cy = (sel.center().y - img_rect.center().y)
                                    / img_rect.height().max(1.0);
                                let cur_scale = fit_scale * self.zoom;
                                let sel_img_w = sel.width() / cur_scale.max(1e-4);
                                let sel_img_h = sel.height() / cur_scale.max(1e-4);
                                let new_zoom = (viewport_rect.width() / (sel_img_w * fit_scale))
                                    .min(viewport_rect.height() / (sel_img_h * fit_scale))
                                    .clamp(1.0, 16.0);
                                let new_draw_w = img_w * fit_scale * new_zoom;
                                let new_draw_h = img_h * fit_scale * new_zoom;
                                let max_px = ((new_draw_w - viewport_rect.width()) * 0.5).max(0.0);
                                let max_py = ((new_draw_h - viewport_rect.height()) * 0.5).max(0.0);
                                self.zoom = new_zoom;
                                self.pan = egui::vec2(
                                    (-rel_cx * new_draw_w).clamp(-max_px, max_px),
                                    (-rel_cy * new_draw_h).clamp(-max_py, max_py),
                                );
                            }
                        }
                    }
                } else {
                    self.zoom_box_start = None;
                    self.zoom_box_current = None;
                }

                let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                let painter = ui.painter_at(viewport_rect);
                painter.image(tex.id(), img_rect, uv, egui::Color32::WHITE);

                // Active box-zoom rectangle
                if let (Some(p1), Some(p2)) = (self.zoom_box_start, self.zoom_box_current) {
                    let sel = egui::Rect::from_two_pos(p1, p2).intersect(img_rect);
                    painter.rect_filled(
                        sel,
                        2.0,
                        egui::Color32::from_rgba_unmultiplied(80, 180, 255, 45),
                    );
                    painter.rect_stroke(
                        sel,
                        2.0,
                        egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(80, 200, 255)),
                        egui::StrokeKind::Inside,
                    );
                }

                // 6. Grid overlay + interactive editing in EditGrid tool
                if self.settings.show_grid {
                    let [r, g, b] = self.settings.grid_color;
                    let stroke = egui::Stroke::new(
                        self.settings.grid_thickness.clamp(0.5, 5.0),
                        egui::Color32::from_rgba_unmultiplied(r, g, b, self.settings.grid_alpha),
                    );
                    let cols = self.settings.grid_cols.max(2) as f32;
                    let rows = self.settings.grid_rows.max(2) as f32;
                    let scale = self.settings.grid_scale.clamp(0.2, 4.0);
                    let step_x = (img_rect.width() / cols) * scale;
                    let step_y = (img_rect.height() / rows) * scale;
                    let origin = egui::pos2(
                        img_rect.center().x + self.settings.grid_offset_x * img_rect.width(),
                        img_rect.center().y + self.settings.grid_offset_y * img_rect.height(),
                    );

                    let k_min_x = ((img_rect.left() - origin.x) / step_x).floor() as i32;
                    let k_max_x = ((img_rect.right() - origin.x) / step_x).ceil() as i32;
                    for k in k_min_x..=k_max_x {
                        let x = origin.x + k as f32 * step_x;
                        if x >= img_rect.left() - 0.5 && x <= img_rect.right() + 0.5 {
                            painter.line_segment(
                                [
                                    egui::pos2(x, img_rect.top()),
                                    egui::pos2(x, img_rect.bottom()),
                                ],
                                stroke,
                            );
                        }
                    }

                    let k_min_y = ((img_rect.top() - origin.y) / step_y).floor() as i32;
                    let k_max_y = ((img_rect.bottom() - origin.y) / step_y).ceil() as i32;
                    for k in k_min_y..=k_max_y {
                        let y = origin.y + k as f32 * step_y;
                        if y >= img_rect.top() - 0.5 && y <= img_rect.bottom() + 0.5 {
                            painter.line_segment(
                                [
                                    egui::pos2(img_rect.left(), y),
                                    egui::pos2(img_rect.right(), y),
                                ],
                                stroke,
                            );
                        }
                    }

                    if self.tool == ViewportTool::EditGrid {
                        let resize_handle = egui::pos2(origin.x + step_x, origin.y + step_y);
                        let handle_color = egui::Color32::from_rgb(255, 220, 60);

                        if response.drag_started_by(egui::PointerButton::Primary) {
                            if let Some(pos) = response.interact_pointer_pos() {
                                if pos.distance(resize_handle) <= 20.0 {
                                    self.grid_drag_kind = Some(GridDragKind::Resize);
                                } else {
                                    self.grid_drag_kind = Some(GridDragKind::Move);
                                }
                            }
                        }
                        if response.dragged_by(egui::PointerButton::Primary) {
                            match self.grid_drag_kind {
                                Some(GridDragKind::Move) => {
                                    let d = response.drag_delta();
                                    self.settings.grid_offset_x = (self.settings.grid_offset_x
                                        + d.x / img_rect.width().max(1.0))
                                    .clamp(-0.5, 0.5);
                                    self.settings.grid_offset_y = (self.settings.grid_offset_y
                                        + d.y / img_rect.height().max(1.0))
                                    .clamp(-0.5, 0.5);
                                }
                                Some(GridDragKind::Resize) => {
                                    if let Some(pos) = response.interact_pointer_pos() {
                                        let base_step_x = img_rect.width() / cols;
                                        let base_step_y = img_rect.height() / rows;
                                        let dx = (pos.x - origin.x).abs() / base_step_x.max(1.0);
                                        let dy = (pos.y - origin.y).abs() / base_step_y.max(1.0);
                                        self.settings.grid_scale = dx.max(dy).clamp(0.2, 4.0);
                                    }
                                }
                                None => {}
                            }
                        }
                        if response.drag_stopped() {
                            self.grid_drag_kind = None;
                        }

                        painter.circle_filled(origin, 6.0, handle_color);
                        painter.circle_stroke(
                            origin,
                            9.0,
                            egui::Stroke::new(1.5_f32, egui::Color32::BLACK),
                        );
                        let rh_rect =
                            egui::Rect::from_center_size(resize_handle, egui::vec2(12.0, 12.0));
                        painter.rect_filled(rh_rect, 2.0, handle_color);
                        painter.rect_stroke(
                            rh_rect,
                            2.0,
                            egui::Stroke::new(1.5_f32, egui::Color32::BLACK),
                            egui::StrokeKind::Outside,
                        );
                        draw_pill_label(
                            &painter,
                            origin + egui::vec2(0.0, -22.0),
                            "● сдвиг сетки   ■ шаг ячейки",
                            12.0,
                            handle_color,
                        );
                    } else {
                        self.grid_drag_kind = None;
                    }
                }

                // 7. Center crosshair
                if self.settings.show_crosshair {
                    let c = img_rect.center();
                    let stroke = egui::Stroke::new(
                        1.0_f32,
                        egui::Color32::from_rgba_unmultiplied(255, 80, 80, 175),
                    );
                    painter.line_segment(
                        [
                            egui::pos2(img_rect.left(), c.y),
                            egui::pos2(img_rect.right(), c.y),
                        ],
                        stroke,
                    );
                    painter.line_segment(
                        [
                            egui::pos2(c.x, img_rect.top()),
                            egui::pos2(c.x, img_rect.bottom()),
                        ],
                        stroke,
                    );
                    painter.circle_stroke(c, 16.0, stroke);
                }

                // 8. Ruler & Calibration point placement + draggable endpoints
                let in_ruler = matches!(self.tool, ViewportTool::Ruler | ViewportTool::Calibrate);
                if in_ruler {
                    let s1_cur = self.measure_p1.map(|p1| {
                        egui::pos2(
                            img_rect.left() + (p1.x / img_w) * img_rect.width(),
                            img_rect.top() + (p1.y / img_h) * img_rect.height(),
                        )
                    });
                    let s2_cur = self.measure_p2.map(|p2| {
                        egui::pos2(
                            img_rect.left() + (p2.x / img_w) * img_rect.width(),
                            img_rect.top() + (p2.y / img_h) * img_rect.height(),
                        )
                    });

                    // Change cursor when hovering near an endpoint so user sees it's draggable.
                    if let Some(hpos) = response.hover_pos() {
                        let near_end = s1_cur.is_some_and(|s| hpos.distance(s) <= 16.0)
                            || s2_cur.is_some_and(|s| hpos.distance(s) <= 16.0);
                        if near_end || self.ruler_drag_end.is_some() {
                            ctx.set_cursor_icon(egui::CursorIcon::Grab);
                        } else {
                            ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                        }
                    }

                    if response.drag_started_by(egui::PointerButton::Primary) {
                        if let Some(pos) = response.interact_pointer_pos() {
                            let d1 = s1_cur.map(|s| pos.distance(s)).unwrap_or(f32::INFINITY);
                            let d2 = s2_cur.map(|s| pos.distance(s)).unwrap_or(f32::INFINITY);
                            if d1 <= 16.0 && d1 <= d2 {
                                self.ruler_drag_end = Some(1);
                            } else if d2 <= 16.0 {
                                self.ruler_drag_end = Some(2);
                            } else {
                                self.ruler_drag_end = None;
                            }
                        }
                    }
                    if response.dragged_by(egui::PointerButton::Primary) {
                        if let (Some(which), Some(pos)) =
                            (self.ruler_drag_end, response.interact_pointer_pos())
                        {
                            let nx = (((pos.x - img_rect.left()) / img_rect.width()) * img_w)
                                .clamp(0.0, img_w);
                            let ny = (((pos.y - img_rect.top()) / img_rect.height()) * img_h)
                                .clamp(0.0, img_h);
                            let pt = egui::pos2(nx, ny);
                            if which == 1 {
                                self.measure_p1 = Some(pt);
                            } else if which == 2 {
                                self.measure_p2 = Some(pt);
                            }
                        }
                    }
                    // Capture whether an endpoint was being dragged BEFORE clearing on drag_stopped,
                    // preventing short micro-drags from accidentally placing a new point.
                    let was_dragging_end = self.ruler_drag_end.is_some();
                    if response.drag_stopped() {
                        self.ruler_drag_end = None;
                    }

                    if response.clicked_by(egui::PointerButton::Primary) && !was_dragging_end {
                        if let Some(pos) = response.interact_pointer_pos() {
                            let nx = (((pos.x - img_rect.left()) / img_rect.width()) * img_w)
                                .clamp(0.0, img_w);
                            let ny = (((pos.y - img_rect.top()) / img_rect.height()) * img_h)
                                .clamp(0.0, img_h);
                            let pt = egui::pos2(nx, ny);
                            match (self.measure_p1, self.measure_p2) {
                                (None, _) => self.measure_p1 = Some(pt),
                                (Some(_), None) => self.measure_p2 = Some(pt),
                                (Some(_), Some(_)) => {
                                    // Don't overwrite if clicking right on an existing endpoint.
                                    let near = s1_cur.is_some_and(|s| pos.distance(s) <= 16.0)
                                        || s2_cur.is_some_and(|s| pos.distance(s) <= 16.0);
                                    if !near {
                                        self.measure_p1 = Some(pt);
                                        self.measure_p2 = None;
                                    }
                                }
                            }
                        }
                    }
                } else {
                    self.ruler_drag_end = None;
                }

                // Draw ruler line & thin perpendicular end ticks (visible even when switching back to Zoom if points exist!)
                if let Some(p1) = self.measure_p1 {
                    let s1 = egui::pos2(
                        img_rect.left() + (p1.x / img_w) * img_rect.width(),
                        img_rect.top() + (p1.y / img_h) * img_rect.height(),
                    );
                    let ruler_color = egui::Color32::from_rgb(255, 230, 50);
                    let ruler_stroke = egui::Stroke::new(1.0_f32, ruler_color);
                    if let Some(p2) = self.measure_p2 {
                        let s2 = egui::pos2(
                            img_rect.left() + (p2.x / img_w) * img_rect.width(),
                            img_rect.top() + (p2.y / img_h) * img_rect.height(),
                        );
                        painter.line_segment([s1, s2], ruler_stroke);
                        let dir = s2 - s1;
                        let len = dir.length();
                        let perp = if len > 0.001 {
                            egui::vec2(-dir.y / len, dir.x / len)
                        } else {
                            egui::vec2(0.0, 1.0)
                        };
                        let tick = perp * 8.0;
                        painter.line_segment([s1 - tick, s1 + tick], ruler_stroke);
                        painter.line_segment([s2 - tick, s2 + tick], ruler_stroke);

                        let dist_px = (p2 - p1).length();
                        let label = if self.settings.is_calibrated {
                            let dist_mm = dist_px / self.settings.px_per_mm.max(0.001);
                            if dist_mm < 1.0 {
                                format!("{:.1} мкм  ({dist_px:.1} px)", dist_mm * 1000.0)
                            } else {
                                format!("{dist_mm:.3} мм  ({dist_px:.1} px)")
                            }
                        } else {
                            format!("{dist_px:.1} px")
                        };
                        let mid = egui::pos2((s1.x + s2.x) * 0.5, (s1.y + s2.y) * 0.5 - 16.0);
                        draw_pill_label(&painter, mid, &label, 13.5, ruler_color);
                    } else {
                        let h = egui::vec2(6.0, 0.0);
                        let v = egui::vec2(0.0, 6.0);
                        painter.line_segment([s1 - h, s1 + h], ruler_stroke);
                        painter.line_segment([s1 - v, s1 + v], ruler_stroke);
                    }
                }

                // 9. Dynamic Scale Bar in bottom-right corner — ONLY after calibration!
                if self.settings.is_calibrated && self.settings.show_scale_bar {
                    let screen_px_per_mm =
                        self.settings.px_per_mm.max(0.001) * fit_scale * self.zoom;
                    if let Some((bar_px, label)) =
                        compute_nice_scale_bar(screen_px_per_mm, 120.0)
                    {
                        let margin = 16.0;
                        let box_w = (bar_px + 24.0).max(84.0);
                        let box_h = 38.0;
                        let box_rect = egui::Rect::from_min_size(
                            egui::pos2(
                                viewport_rect.right() - margin - box_w,
                                viewport_rect.bottom() - margin - box_h,
                            ),
                            egui::vec2(box_w, box_h),
                        );
                        painter.rect_filled(
                            box_rect,
                            5.0,
                            egui::Color32::from_rgba_unmultiplied(12, 14, 18, 200),
                        );
                        painter.rect_stroke(
                            box_rect,
                            5.0,
                            egui::Stroke::new(
                                1.0_f32,
                                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 40),
                            ),
                            egui::StrokeKind::Inside,
                        );
                        let bar_y = box_rect.bottom() - 10.0;
                        let bar_x0 = box_rect.center().x - bar_px * 0.5;
                        let bar_x1 = box_rect.center().x + bar_px * 0.5;
                        let s_stroke = egui::Stroke::new(1.5_f32, egui::Color32::WHITE);
                        painter.line_segment(
                            [egui::pos2(bar_x0, bar_y), egui::pos2(bar_x1, bar_y)],
                            s_stroke,
                        );
                        painter.line_segment(
                            [egui::pos2(bar_x0, bar_y - 4.0), egui::pos2(bar_x0, bar_y + 4.0)],
                            s_stroke,
                        );
                        painter.line_segment(
                            [egui::pos2(bar_x1, bar_y - 4.0), egui::pos2(bar_x1, bar_y + 4.0)],
                            s_stroke,
                        );
                        painter.text(
                            egui::pos2(box_rect.center().x, box_rect.top() + 6.0),
                            egui::Align2::CENTER_TOP,
                            label,
                            egui::FontId::proportional(12.5),
                            egui::Color32::WHITE,
                        );
                    }
                }

                // 10. Floating non-jarring Calibration HUD overlay in top-left of viewport
                if self.tool == ViewportTool::Calibrate {
                    let hud_pos = viewport_rect.min + egui::vec2(14.0, 14.0);
                    egui::Area::new(egui::Id::new("calibration_hud"))
                        .fixed_pos(hud_pos)
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            egui::Frame::popup(ui.style())
                                .fill(egui::Color32::from_rgba_unmultiplied(20, 23, 30, 235))
                                .corner_radius(6.0)
                                .inner_margin(10.0)
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.strong("🎯 Калибровка масштаба");
                                        if ui.small_button("✕").clicked() {
                                            self.set_tool(ViewportTool::Zoom);
                                        }
                                    });
                                    if let (Some(p1), Some(p2)) = (self.measure_p1, self.measure_p2)
                                    {
                                        let dist_px = (p2 - p1).length();
                                        ui.small(format!(
                                            "Выделено: {dist_px:.1} px (концы можно подвинуть мышью)"
                                        ));
                                        ui.horizontal(|ui| {
                                            ui.label("Реальный размер:");
                                            ui.add(
                                                egui::DragValue::new(
                                                    &mut self.settings.calibration_mm,
                                                )
                                                .speed(0.1)
                                                .range(0.01..=1000.0)
                                                .suffix(" мм"),
                                            );
                                            if ui.button("✓ Задать масштаб").clicked() {
                                                self.apply_calibration();
                                            }
                                            if ui.button("Сброс").clicked() {
                                                self.clear_ruler_points();
                                            }
                                        });
                                    } else {
                                        ui.label("Отметьте на кадре 2 точки известного размера.");
                                    }
                                });
                        });
                }
            });
    }
}

impl Drop for MicroscopeApp {
    fn drop(&mut self) {
        self.save_settings_silent();
    }
}

impl eframe::App for MicroscopeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_shortcuts(ctx);
        self.pull_latest_frame(ctx);
        self.render_top_bar(ctx);
        self.render_status_bar(ctx);
        self.render_sidebar(ctx);
        self.render_viewport(ctx);
        self.maybe_autosave_settings();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_settings_silent();
    }
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--probe") {
        if let Err(e) = run_probe() {
            eprintln!("Probe error: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    if let Some(pos) = args.iter().position(|a| a == "--snapshot") {
        let out_path = args
            .get(pos + 1)
            .map(|s| s.as_str())
            .unwrap_or("snapshot.png");
        let cameras = match list_cameras() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("List cameras error: {e}");
                std::process::exit(1);
            }
        };
        if cameras.is_empty() {
            eprintln!("No cameras found");
            std::process::exit(1);
        }
        let idx = find_preferred_camera(&cameras, "");
        let desired = probe_camera(idx)
            .ok()
            .and_then(|(fmts, _)| fmts.into_iter().next());
        match capture_single_snapshot(idx, out_path, desired) {
            Ok((w, h, fmt, fps)) => {
                println!(
                    "Saved snapshot {out_path} ({w}x{h}, {fmt}, measured {fps:.1} fps) from [{}] {}",
                    idx, cameras[idx].name
                );
            }
            Err(e) => {
                eprintln!("Snapshot error: {e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Microscope Viewer (YW3609A)")
            .with_inner_size([1320.0, 820.0])
            .with_min_inner_size([720.0, 480.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Microscope Viewer",
        options,
        Box::new(|cc| Ok(Box::new(MicroscopeApp::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_zoom_keeps_point_stationary_and_resets_at_1x() {
        let center = egui::pos2(500.0, 400.0);
        let cursor = egui::pos2(600.0, 350.0);
        let (z1, pan1) = zoom_around_cursor(1.0, egui::Vec2::ZERO, 2.0, cursor, center);
        assert!((z1 - 2.0).abs() < 1e-4);
        // Point at +100,-50 doubled away from center -> image center must shift by -100,+50
        assert!((pan1.x - (-100.0)).abs() < 1e-3);
        assert!((pan1.y - 50.0).abs() < 1e-3);

        // Zooming back to <=1.0 resets pan to zero
        let (z2, pan2) = zoom_around_cursor(z1, pan1, 0.4, cursor, center);
        assert_eq!(z2, 1.0);
        assert_eq!(pan2, egui::Vec2::ZERO);
    }

    #[test]
    fn localized_names_cover_yw3609a_controls() {
        assert_eq!(localized_control_name("Brightness"), "Яркость");
        assert_eq!(localized_control_name("WhiteBalance"), "Баланс белого");
        assert_eq!(localized_control_name("CustomProp"), "CustomProp");
    }
}
