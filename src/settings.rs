use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
    FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Rotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl Rotation {
    pub fn next(self) -> Self {
        match self {
            Rotation::Deg0 => Rotation::Deg90,
            Rotation::Deg90 => Rotation::Deg180,
            Rotation::Deg180 => Rotation::Deg270,
            Rotation::Deg270 => Rotation::Deg0,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Rotation::Deg0 => "0°",
            Rotation::Deg90 => "90°",
            Rotation::Deg180 => "180°",
            Rotation::Deg270 => "270°",
        }
    }

    pub fn quarter_turns(self) -> u8 {
        match self {
            Rotation::Deg0 => 0,
            Rotation::Deg90 => 1,
            Rotation::Deg180 => 2,
            Rotation::Deg270 => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedControl {
    pub value: i32,
    pub auto: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub preferred_camera_name: String,
    pub preferred_width: u32,
    pub preferred_height: u32,
    pub preferred_fps: u32,
    pub preferred_subtype: String,
    pub px_per_mm: f32,
    pub is_calibrated: bool,
    pub calibration_mm: f32,
    pub show_crosshair: bool,
    pub show_scale_bar: bool,
    pub show_grid: bool,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub grid_offset_x: f32, // -0.5..=0.5 normalized to image width
    pub grid_offset_y: f32, // -0.5..=0.5 normalized to image height
    pub grid_scale: f32,    // 0.1..=4.0 multiplier for grid spacing
    pub grid_thickness: f32,
    pub grid_alpha: u8,
    pub grid_color: [u8; 3],
    pub auto_brightness: bool,
    pub auto_brightness_target: f32, // 0..=255 mean luma target
    pub pre_auto_brightness: Option<i32>,
    pub flip_h: bool,
    pub flip_v: bool,
    pub grayscale: bool,
    pub invert: bool,
    pub rotation: Rotation,
    pub show_sidebar: bool,
    pub snapshot_dir: String,
    pub saved_controls: BTreeMap<String, SavedControl>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            preferred_camera_name: String::new(),
            preferred_width: 1920,
            preferred_height: 1080,
            preferred_fps: 60,
            preferred_subtype: "MJPG".to_string(),
            px_per_mm: 100.0,
            is_calibrated: false,
            calibration_mm: 1.0,
            show_crosshair: true,
            show_scale_bar: true,
            show_grid: false,
            grid_cols: 10,
            grid_rows: 10,
            grid_offset_x: 0.0,
            grid_offset_y: 0.0,
            grid_scale: 1.0,
            grid_thickness: 1.0,
            grid_alpha: 120,
            grid_color: [0, 220, 180],
            auto_brightness: false,
            auto_brightness_target: 128.0,
            pre_auto_brightness: None,
            flip_h: false,
            flip_v: false,
            grayscale: false,
            invert: false,
            rotation: Rotation::Deg0,
            show_sidebar: true,
            snapshot_dir: default_snapshot_dir().to_string_lossy().to_string(),
            saved_controls: BTreeMap::new(),
        }
    }
}

pub fn default_config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("microscope_settings.json");
        }
    }
    PathBuf::from("microscope_settings.json")
}

pub fn fallback_config_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|dir| {
        PathBuf::from(dir)
            .join("microscope-viewer")
            .join("microscope_settings.json")
    })
}

pub fn load_settings_auto() -> (PathBuf, AppSettings) {
    let primary = default_config_path();
    if primary.exists() {
        return (primary.clone(), AppSettings::load_from(&primary));
    }
    if let Some(fb) = fallback_config_path() {
        if fb.exists() {
            return (fb.clone(), AppSettings::load_from(&fb));
        }
    }
    (primary, AppSettings::default())
}

pub fn save_settings_auto(preferred: &mut PathBuf, settings: &AppSettings) -> Result<(), String> {
    if settings.save_to(preferred).is_ok() {
        return Ok(());
    }
    if let Some(fb) = fallback_config_path() {
        if fb != *preferred {
            settings.save_to(&fb)?;
            *preferred = fb;
            return Ok(());
        }
    }
    settings.save_to(preferred)
}

pub fn default_snapshot_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("snapshots");
        }
    }
    PathBuf::from("snapshots")
}

impl AppSettings {
    pub fn load_from(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create config dir: {e}"))?;
            }
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize settings: {e}"))?;
        std::fs::write(path, text).map_err(|e| format!("Failed to write settings: {e}"))
    }
}

/// Opens the native Windows folder picker dialog (Windows Vista / 7 / 8 / 10 / 11).
pub fn pick_folder_dialog(initial_dir: &str) -> Option<String> {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let com_inited = hr.is_ok();

        let result = (|| -> Option<String> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let opts = dialog.GetOptions().ok()?;
            let _ = dialog
                .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
            let title = HSTRING::from("Выберите папку для снимков");
            let _ = dialog.SetTitle(&title);

            if !initial_dir.trim().is_empty() && Path::new(initial_dir).is_dir() {
                let initial_h = HSTRING::from(initial_dir);
                if let Ok(item) =
                    SHCreateItemFromParsingName::<PCWSTR, _, IShellItem>(PCWSTR(initial_h.as_ptr()), None)
                {
                    let _ = dialog.SetFolder(&item);
                }
            }

            if dialog.Show(None).is_err() {
                return None;
            }
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.as_ptr() as *const _));
            path
        })();

        if com_inited {
            CoUninitialize();
        }
        result
    }
}

/// Computes calibrated pixels-per-mm from a measured segment in image pixels and its real length in mm.
pub fn calibrate_px_per_mm(dist_px: f32, known_mm: f32) -> Result<f32, &'static str> {
    if !dist_px.is_finite() || dist_px <= 0.5 {
        return Err("Измеренный отрезок слишком короткий");
    }
    if !known_mm.is_finite() || known_mm <= 0.0001 {
        return Err("Реальная длина должна быть > 0 мм");
    }
    Ok(dist_px / known_mm)
}

/// Picks a clean "1 / 2 / 5 × 10^n" scale-bar length in millimeters so its on-screen width
/// lands close to `target_screen_px` (typically ~90..160 px).
/// Returns `(bar_screen_px, label)` e.g. `(120.0, "500 мкм")` or `(100.0, "2 мм")`.
pub fn compute_nice_scale_bar(
    screen_px_per_mm: f32,
    target_screen_px: f32,
) -> Option<(f32, String)> {
    if !screen_px_per_mm.is_finite() || screen_px_per_mm <= 0.01 || target_screen_px <= 10.0 {
        return None;
    }
    let raw_mm = target_screen_px / screen_px_per_mm;
    let exp = raw_mm.log10().floor();
    let base = 10.0_f32.powf(exp);
    let frac = raw_mm / base;
    let nice_mult = if frac < 1.5 {
        1.0
    } else if frac < 3.5 {
        2.0
    } else if frac < 7.5 {
        5.0
    } else {
        10.0
    };
    let nice_mm = nice_mult * base;
    let bar_px = nice_mm * screen_px_per_mm;
    let label = if nice_mm < 1.0 {
        let um = nice_mm * 1000.0;
        if um >= 10.0 {
            format!("{um:.0} мкм")
        } else {
            format!("{um:.1} мкм")
        }
    } else if nice_mm >= 10.0 || (nice_mm - nice_mm.round()).abs() < 1e-3 {
        format!("{nice_mm:.0} мм")
    } else {
        format!("{nice_mm:.1} мм")
    };
    Some((bar_px, label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_json() {
        let mut s = AppSettings::default();
        s.preferred_camera_name = "YW3609A".to_string();
        s.preferred_width = 3840;
        s.preferred_height = 2160;
        s.preferred_fps = 30;
        s.px_per_mm = 245.5;
        s.rotation = Rotation::Deg90;
        s.saved_controls.insert(
            "Brightness".to_string(),
            SavedControl {
                value: 120,
                auto: false,
            },
        );

        let tmp = std::env::temp_dir().join("microscope_viewer_test_settings.json");
        s.save_to(&tmp).expect("save should succeed");
        let loaded = AppSettings::load_from(&tmp);
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(loaded, s);
    }

    #[test]
    fn settings_corrupted_json_falls_back_to_default() {
        let tmp = std::env::temp_dir().join("microscope_viewer_test_bad.json");
        std::fs::write(&tmp, "{not valid json").unwrap();
        let loaded = AppSettings::load_from(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(loaded.px_per_mm, AppSettings::default().px_per_mm);
    }

    #[test]
    fn calibration_valid_and_invalid() {
        assert!((calibrate_px_per_mm(500.0, 2.5).unwrap() - 200.0).abs() < 1e-4);
        assert!(calibrate_px_per_mm(0.0, 2.5).is_err());
        assert!(calibrate_px_per_mm(100.0, 0.0).is_err());
        assert!(calibrate_px_per_mm(100.0, -1.0).is_err());
        assert!(!AppSettings::default().is_calibrated);
    }

    #[test]
    fn rotation_cycles_all_four_steps() {
        let r = Rotation::Deg0;
        assert_eq!(r.next(), Rotation::Deg90);
        assert_eq!(r.next().next(), Rotation::Deg180);
        assert_eq!(r.next().next().next(), Rotation::Deg270);
        assert_eq!(r.next().next().next().next(), Rotation::Deg0);
    }

    #[test]
    fn nice_scale_bar_picks_round_units() {
        // 200 screen px per mm, target 110 px -> raw 0.55 mm -> 0.5 mm ("500 мкм", 100 px)
        let (px, lbl) = compute_nice_scale_bar(200.0, 110.0).unwrap();
        assert!((px - 100.0).abs() < 0.1);
        assert_eq!(lbl, "500 мкм");

        // 50 screen px per mm, target 110 px -> raw 2.2 mm -> 2 мм (100 px)
        let (px2, lbl2) = compute_nice_scale_bar(50.0, 110.0).unwrap();
        assert!((px2 - 100.0).abs() < 0.1);
        assert_eq!(lbl2, "2 мм");

        assert!(compute_nice_scale_bar(0.0, 100.0).is_none());
    }
}
