use std::fmt;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{BOOL, GUID, Interface};
use windows::Win32::Media::DirectShow::{
    CameraControl_Exposure, CameraControl_Flags_Auto, CameraControl_Flags_Manual,
    CameraControl_Focus, CameraControl_Iris, CameraControl_Pan, CameraControl_Roll,
    CameraControl_Tilt, CameraControl_Zoom, IAMCameraControl, IAMVideoProcAmp,
    VideoProcAmp_BacklightCompensation, VideoProcAmp_Brightness, VideoProcAmp_ColorEnable,
    VideoProcAmp_Contrast, VideoProcAmp_Flags_Auto, VideoProcAmp_Flags_Manual, VideoProcAmp_Gain,
    VideoProcAmp_Gamma, VideoProcAmp_Hue, VideoProcAmp_Saturation, VideoProcAmp_Sharpness,
    VideoProcAmp_WhiteBalance,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaSource, IMFMediaType, IMFSourceReader, MFCreateAttributes,
    MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFVideoFormat_I420, MFVideoFormat_IYUV,
    MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_RGB24, MFVideoFormat_RGB32,
    MFVideoFormat_RGB555, MFVideoFormat_RGB565, MFVideoFormat_UYVY, MFVideoFormat_YUY2,
    MFVideoFormat_YV12, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};

/// Legacy Media Foundation API version (Vista / Windows 7 fallback).
const MF_VERSION_LEGACY: u32 = 0x0001_0070;

pub struct MfGuard {
    com_inited: bool,
}

impl MfGuard {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let com_inited = hr.is_ok();
            // Ignore RPC_E_CHANGED_MODE if caller thread is STA (e.g. GUI thread).
            if hr.is_err() && hr.0 as u32 != 0x8001_0106 {
                return Err(format!("CoInitializeEx failed: {:?}", hr));
            }
            // Try current MF_VERSION (0x0002_0070, Win7+); fall back to 0x0001_0070 if needed.
            if let Err(e1) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                MFStartup(MF_VERSION_LEGACY, MFSTARTUP_NOSOCKET)
                    .map_err(|e2| format!("MFStartup failed: {e1} (legacy fallback: {e2})"))?;
            }
            Ok(Self { com_inited })
        }
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            if self.com_inited {
                CoUninitialize();
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct CameraDeviceInfo {
    pub index: usize,
    pub name: String,
    pub symbolic_link: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFormatInfo {
    pub media_type_index: u32,
    pub subtype_name: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
}

impl VideoFormatInfo {
    pub fn fps(&self) -> f64 {
        if self.fps_den == 0 {
            0.0
        } else {
            self.fps_num as f64 / self.fps_den as f64
        }
    }

    pub fn label(&self) -> String {
        format!(
            "{}x{} @ {:.1} fps ({})",
            self.width,
            self.height,
            self.fps(),
            self.subtype_name
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativePixelFormat {
    Mjpg,
    Nv12,
    Yuy2,
    Uyvy,
    I420,
    Rgb24,
    Rgb32,
}

impl NativePixelFormat {
    fn from_guid(guid: &GUID) -> Option<Self> {
        if *guid == MFVideoFormat_MJPG {
            Some(Self::Mjpg)
        } else if *guid == MFVideoFormat_NV12 {
            Some(Self::Nv12)
        } else if *guid == MFVideoFormat_YUY2 {
            Some(Self::Yuy2)
        } else if *guid == MFVideoFormat_UYVY {
            Some(Self::Uyvy)
        } else if *guid == MFVideoFormat_I420 || *guid == MFVideoFormat_IYUV {
            Some(Self::I420)
        } else if *guid == MFVideoFormat_RGB24 {
            Some(Self::Rgb24)
        } else if *guid == MFVideoFormat_RGB32 {
            Some(Self::Rgb32)
        } else {
            None
        }
    }

    fn default_stride(self, width: u32) -> i32 {
        match self {
            Self::Mjpg => 0,
            Self::Nv12 | Self::I420 => width as i32,
            Self::Yuy2 | Self::Uyvy => (width * 2) as i32,
            Self::Rgb24 => (width * 3) as i32,
            Self::Rgb32 => (width * 4) as i32,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlKind {
    ProcAmp(i32),
    Camera(i32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraControlInfo {
    pub name: &'static str,
    pub kind: ControlKind,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
    pub supports_auto: bool,
    pub value: i32,
    pub auto: bool,
}

impl CameraControlInfo {
    pub fn default_auto_flag(&self) -> bool {
        self.supports_auto
            && (self.kind == ControlKind::ProcAmp(VideoProcAmp_WhiteBalance.0)
                || self.kind == ControlKind::Camera(CameraControl_Exposure.0))
    }
}

impl fmt::Display for CameraControlInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} [{}..{}, step {}, default {}]{}{}",
            self.name,
            self.value,
            self.min,
            self.max,
            self.step,
            self.default,
            if self.auto { " (Auto)" } else { " (Manual)" },
            if self.supports_auto { " [auto ok]" } else { "" }
        )
    }
}

pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub frame_id: u64,
    pub fps: f32,
    pub format_label: String,
    pub error: Option<String>,
}

pub struct SharedControls {
    pub version: u64,
    pub items: Vec<CameraControlInfo>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlCommand {
    Set {
        kind: ControlKind,
        value: i32,
        auto: bool,
    },
    ResetAll,
    Refresh,
}

/// Coalesces a batch of control commands so rapid slider drags only send the latest value per control.
pub fn coalesce_commands(cmds: Vec<ControlCommand>) -> (Vec<(ControlKind, i32, bool)>, bool, bool) {
    let mut sets: Vec<(ControlKind, i32, bool)> = Vec::new();
    let mut reset = false;
    let mut refresh = false;

    for cmd in cmds {
        match cmd {
            ControlCommand::Set { kind, value, auto } => {
                if let Some(existing) = sets.iter_mut().find(|(k, _, _)| *k == kind) {
                    existing.1 = value;
                    existing.2 = auto;
                } else {
                    sets.push((kind, value, auto));
                }
            }
            ControlCommand::ResetAll => {
                sets.clear();
                reset = true;
            }
            ControlCommand::Refresh => {
                refresh = true;
            }
        }
    }

    (sets, reset, refresh)
}

#[inline(always)]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline(always)]
fn yuv_to_rgb(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let c = (y as i32 - 16).max(0);
    let d = u as i32 - 128;
    let e = v as i32 - 128;
    let r = (298 * c + 409 * e + 128) >> 8;
    let g = (298 * c - 100 * d - 208 * e + 128) >> 8;
    let b = (298 * c + 516 * d + 128) >> 8;
    (clamp_u8(r), clamp_u8(g), clamp_u8(b))
}

/// Converts a BGRA32 (RGB32) buffer with arbitrary stride (including negative bottom-up stride)
/// into tightly packed RGBA8. Returns false if the source buffer is too small.
pub fn bgra_to_rgba_into(
    src: &[u8],
    width: usize,
    height: usize,
    stride: i32,
    dst: &mut Vec<u8>,
) -> bool {
    let row_bytes = width * 4;
    let stride_abs = stride.unsigned_abs() as usize;
    let bottom_up = stride < 0;

    if width == 0 || height == 0 || stride_abs < row_bytes {
        return false;
    }
    let min_required = (height - 1) * stride_abs + row_bytes;
    if src.len() < min_required {
        return false;
    }

    let expected = width * height * 4;
    if dst.len() != expected {
        dst.resize(expected, 255);
    }

    for y in 0..height {
        let sy = if bottom_up { height - 1 - y } else { y };
        let s_off = sy * stride_abs;
        let d_off = y * row_bytes;
        let s_row = &src[s_off..s_off + row_bytes];
        let d_row = &mut dst[d_off..d_off + row_bytes];
        for x in 0..width {
            let i = x * 4;
            d_row[i] = s_row[i + 2];
            d_row[i + 1] = s_row[i + 1];
            d_row[i + 2] = s_row[i];
            d_row[i + 3] = 255;
        }
    }
    true
}

/// Converts BGR24 (RGB24) into tightly packed RGBA8.
pub fn bgr24_to_rgba_into(
    src: &[u8],
    width: usize,
    height: usize,
    stride: i32,
    dst: &mut Vec<u8>,
) -> bool {
    let row_bytes = width * 3;
    let stride_abs = stride.unsigned_abs() as usize;
    let bottom_up = stride < 0;
    if width == 0 || height == 0 || stride_abs < row_bytes {
        return false;
    }
    if src.len() < (height - 1) * stride_abs + row_bytes {
        return false;
    }
    dst.resize(width * height * 4, 255);
    for y in 0..height {
        let sy = if bottom_up { height - 1 - y } else { y };
        let s_row = &src[sy * stride_abs..sy * stride_abs + row_bytes];
        let d_row = &mut dst[y * width * 4..(y + 1) * width * 4];
        for x in 0..width {
            let si = x * 3;
            let di = x * 4;
            d_row[di] = s_row[si + 2];
            d_row[di + 1] = s_row[si + 1];
            d_row[di + 2] = s_row[si];
            d_row[di + 3] = 255;
        }
    }
    true
}

/// Converts NV12 (Y plane followed by interleaved UV plane) into tightly packed RGBA8.
pub fn nv12_to_rgba_into(
    src: &[u8],
    width: usize,
    height: usize,
    stride: i32,
    dst: &mut Vec<u8>,
) -> bool {
    let stride_abs = stride.unsigned_abs().max(width as u32) as usize;
    if width == 0 || height == 0 {
        return false;
    }
    let y_plane_size = stride_abs * height;
    let uv_rows = height / 2;
    let min_required = y_plane_size + uv_rows.saturating_sub(1) * stride_abs + width;
    if src.len() < min_required {
        return false;
    }
    dst.resize(width * height * 4, 255);

    for y in 0..height {
        let y_row = &src[y * stride_abs..y * stride_abs + width];
        let uv_row_off = y_plane_size + (y / 2) * stride_abs;
        let uv_row = &src[uv_row_off..uv_row_off + width];
        let d_row = &mut dst[y * width * 4..(y + 1) * width * 4];
        for x in 0..width {
            let uv_idx = (x & !1).min(width.saturating_sub(2));
            let (r, g, b) = yuv_to_rgb(y_row[x], uv_row[uv_idx], uv_row[uv_idx + 1]);
            let di = x * 4;
            d_row[di] = r;
            d_row[di + 1] = g;
            d_row[di + 2] = b;
            d_row[di + 3] = 255;
        }
    }
    true
}

/// Converts YUY2 (`Y0 U Y1 V`) into tightly packed RGBA8.
pub fn yuy2_to_rgba_into(
    src: &[u8],
    width: usize,
    height: usize,
    stride: i32,
    dst: &mut Vec<u8>,
) -> bool {
    let row_bytes = width * 2;
    let stride_abs = stride.unsigned_abs().max(row_bytes as u32) as usize;
    if width < 2 || height == 0 || src.len() < (height - 1) * stride_abs + row_bytes {
        return false;
    }
    dst.resize(width * height * 4, 255);
    for y in 0..height {
        let s_row = &src[y * stride_abs..y * stride_abs + row_bytes];
        let d_row = &mut dst[y * width * 4..(y + 1) * width * 4];
        let pairs = width / 2;
        for p in 0..pairs {
            let si = p * 4;
            let y0 = s_row[si];
            let u = s_row[si + 1];
            let y1 = s_row[si + 2];
            let v = s_row[si + 3];
            let (r0, g0, b0) = yuv_to_rgb(y0, u, v);
            let (r1, g1, b1) = yuv_to_rgb(y1, u, v);
            let di = p * 8;
            d_row[di] = r0;
            d_row[di + 1] = g0;
            d_row[di + 2] = b0;
            d_row[di + 3] = 255;
            d_row[di + 4] = r1;
            d_row[di + 5] = g1;
            d_row[di + 6] = b1;
            d_row[di + 7] = 255;
        }
    }
    true
}

/// Converts UYVY (`U Y0 V Y1`) into tightly packed RGBA8.
pub fn uyvy_to_rgba_into(
    src: &[u8],
    width: usize,
    height: usize,
    stride: i32,
    dst: &mut Vec<u8>,
) -> bool {
    let row_bytes = width * 2;
    let stride_abs = stride.unsigned_abs().max(row_bytes as u32) as usize;
    if width < 2 || height == 0 || src.len() < (height - 1) * stride_abs + row_bytes {
        return false;
    }
    dst.resize(width * height * 4, 255);
    for y in 0..height {
        let s_row = &src[y * stride_abs..y * stride_abs + row_bytes];
        let d_row = &mut dst[y * width * 4..(y + 1) * width * 4];
        let pairs = width / 2;
        for p in 0..pairs {
            let si = p * 4;
            let u = s_row[si];
            let y0 = s_row[si + 1];
            let v = s_row[si + 2];
            let y1 = s_row[si + 3];
            let (r0, g0, b0) = yuv_to_rgb(y0, u, v);
            let (r1, g1, b1) = yuv_to_rgb(y1, u, v);
            let di = p * 8;
            d_row[di] = r0;
            d_row[di + 1] = g0;
            d_row[di + 2] = b0;
            d_row[di + 3] = 255;
            d_row[di + 4] = r1;
            d_row[di + 5] = g1;
            d_row[di + 6] = b1;
            d_row[di + 7] = 255;
        }
    }
    true
}

/// Converts I420 / IYUV (planar Y, U, V) into tightly packed RGBA8.
pub fn i420_to_rgba_into(
    src: &[u8],
    width: usize,
    height: usize,
    stride: i32,
    dst: &mut Vec<u8>,
) -> bool {
    let y_stride = stride.unsigned_abs().max(width as u32) as usize;
    let uv_stride = y_stride / 2;
    let uv_h = height / 2;
    let y_size = y_stride * height;
    let u_size = uv_stride * uv_h;
    if width == 0 || height == 0 || src.len() < y_size + u_size * 2 {
        return false;
    }
    dst.resize(width * height * 4, 255);
    let u_plane = &src[y_size..y_size + u_size];
    let v_plane = &src[y_size + u_size..y_size + u_size * 2];
    for y in 0..height {
        let y_row = &src[y * y_stride..y * y_stride + width];
        let uv_row = (y / 2) * uv_stride;
        let d_row = &mut dst[y * width * 4..(y + 1) * width * 4];
        for x in 0..width {
            let u = u_plane[uv_row + (x / 2)];
            let v = v_plane[uv_row + (x / 2)];
            let (r, g, b) = yuv_to_rgb(y_row[x], u, v);
            let di = x * 4;
            d_row[di] = r;
            d_row[di + 1] = g;
            d_row[di + 2] = b;
            d_row[di + 3] = 255;
        }
    }
    true
}

/// Decodes a native MJPG (JPEG) frame in pure Rust (works identically on Windows 7..11 without OS codecs).
pub fn mjpg_to_rgba_into(src: &[u8], dst: &mut Vec<u8>) -> Option<(u32, u32)> {
    let img = image::load_from_memory_with_format(src, image::ImageFormat::Jpeg).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let raw = rgba.into_raw();
    if dst.len() == raw.len() {
        dst.copy_from_slice(&raw);
    } else {
        *dst = raw;
    }
    Some((w, h))
}

fn decode_native_frame(
    fmt: NativePixelFormat,
    src: &[u8],
    width: u32,
    height: u32,
    stride: i32,
    dst: &mut Vec<u8>,
) -> Option<(u32, u32)> {
    match fmt {
        NativePixelFormat::Mjpg => mjpg_to_rgba_into(src, dst),
        NativePixelFormat::Nv12 => {
            nv12_to_rgba_into(src, width as usize, height as usize, stride, dst)
                .then_some((width, height))
        }
        NativePixelFormat::Yuy2 => {
            yuy2_to_rgba_into(src, width as usize, height as usize, stride, dst)
                .then_some((width, height))
        }
        NativePixelFormat::Uyvy => {
            uyvy_to_rgba_into(src, width as usize, height as usize, stride, dst)
                .then_some((width, height))
        }
        NativePixelFormat::I420 => {
            i420_to_rgba_into(src, width as usize, height as usize, stride, dst)
                .then_some((width, height))
        }
        NativePixelFormat::Rgb24 => {
            bgr24_to_rgba_into(src, width as usize, height as usize, stride, dst)
                .then_some((width, height))
        }
        NativePixelFormat::Rgb32 => {
            bgra_to_rgba_into(src, width as usize, height as usize, stride, dst)
                .then_some((width, height))
        }
    }
}

/// Applies optional grayscale and color inversion in-place on an RGBA8 buffer.
pub fn apply_pixel_filters(rgba: &mut [u8], grayscale: bool, invert: bool) {
    if !grayscale && !invert {
        return;
    }
    for px in rgba.chunks_exact_mut(4) {
        let mut r = px[0];
        let mut g = px[1];
        let mut b = px[2];
        if grayscale {
            let l = ((77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8) as u8;
            r = l;
            g = l;
            b = l;
        }
        if invert {
            r = 255 - r;
            g = 255 - g;
            b = 255 - b;
        }
        px[0] = r;
        px[1] = g;
        px[2] = b;
    }
}

/// Transforms an RGBA8 image by quarter-turns (0, 1=90° CW, 2=180°, 3=270° CW) and optional H/V flips,
/// writing into `out` to reuse capacity across frames.
pub fn transform_rgba_into(
    src: &[u8],
    width: u32,
    height: u32,
    quarter_turns: u8,
    flip_h: bool,
    flip_v: bool,
    out: &mut Vec<u8>,
) -> (u32, u32) {
    let q = quarter_turns % 4;
    let w = width as usize;
    let h = height as usize;
    let expected = w * h * 4;
    if src.len() < expected {
        out.clear();
        return (0, 0);
    }
    if q == 0 && !flip_h && !flip_v {
        out.resize(expected, 255);
        out.copy_from_slice(&src[..expected]);
        return (width, height);
    }
    let (out_w, out_h) = if q % 2 == 1 { (h, w) } else { (w, h) };
    out.resize(out_w * out_h * 4, 255);

    for sy in 0..h {
        let y1 = if flip_v { h - 1 - sy } else { sy };
        for sx in 0..w {
            let x1 = if flip_h { w - 1 - sx } else { sx };
            let (dx, dy) = match q {
                0 => (x1, y1),
                1 => (h - 1 - y1, x1),
                2 => (w - 1 - x1, h - 1 - y1),
                _ => (y1, w - 1 - x1),
            };
            let s_idx = (sy * w + sx) * 4;
            let d_idx = (dy * out_w + dx) * 4;
            out[d_idx..d_idx + 4].copy_from_slice(&src[s_idx..s_idx + 4]);
        }
    }

    (out_w as u32, out_h as u32)
}

#[cfg(test)]
pub fn transform_rgba(
    src: &[u8],
    width: u32,
    height: u32,
    quarter_turns: u8,
    flip_h: bool,
    flip_v: bool,
) -> (u32, u32, Vec<u8>) {
    let mut out = Vec::new();
    let (w, h) = transform_rgba_into(src, width, height, quarter_turns, flip_h, flip_v, &mut out);
    (w, h, out)
}

/// Finds the best matching format index for saved preferences.
pub fn find_best_format_index(
    formats: &[VideoFormatInfo],
    pref_w: u32,
    pref_h: u32,
    pref_fps: u32,
    pref_subtype: &str,
) -> usize {
    if formats.is_empty() {
        return 0;
    }
    if let Some(i) = formats.iter().position(|f| {
        f.width == pref_w
            && f.height == pref_h
            && f.fps().round() as u32 == pref_fps
            && f.subtype_name.eq_ignore_ascii_case(pref_subtype)
    }) {
        return i;
    }
    if let Some(i) = formats.iter().position(|f| {
        f.width == pref_w
            && f.height == pref_h
            && f.subtype_name.eq_ignore_ascii_case(pref_subtype)
    }) {
        return i;
    }
    if let Some(i) = formats
        .iter()
        .position(|f| f.width == pref_w && f.height == pref_h)
    {
        return i;
    }
    0
}

/// Estimates mean perceived brightness (Rec.601 luma, 0..=255) by sampling RGBA pixels.
pub fn estimate_mean_luma(rgba: &[u8]) -> f32 {
    let pixel_count = rgba.len() / 4;
    if pixel_count == 0 {
        return 0.0;
    }
    let step = (pixel_count / 32_768).max(1);
    let mut sum: f64 = 0.0;
    let mut count: u64 = 0;
    let mut idx = 0;
    while idx < pixel_count {
        let off = idx * 4;
        let r = rgba[off] as f64;
        let g = rgba[off + 1] as f64;
        let b = rgba[off + 2] as f64;
        sum += 0.299 * r + 0.587 * g + 0.114 * b;
        count += 1;
        idx += step;
    }
    if count == 0 {
        0.0
    } else {
        (sum / count as f64) as f32
    }
}

/// Computes the next Brightness UVC value to steer mean luma toward `target_luma`.
pub fn compute_auto_brightness_step(
    current_val: i32,
    min_val: i32,
    max_val: i32,
    step: i32,
    measured_luma: f32,
    target_luma: f32,
) -> Option<i32> {
    let err = target_luma - measured_luma;
    let deadzone = 6.0_f32;
    if err.abs() <= deadzone || max_val <= min_val {
        return None;
    }
    let range = (max_val - min_val) as f32;
    let raw_delta = (err / 255.0) * range * 0.45;
    let max_step = (range * 0.12).max(step.max(1) as f32);
    let delta = raw_delta.clamp(-max_step, max_step);
    let s = step.max(1) as f32;
    let mut quantized = (delta / s).round() * s;
    if quantized.abs() < s {
        quantized = if err > 0.0 { s } else { -s };
    }
    let next = (current_val as f32 + quantized).round() as i32;
    let clamped = next.clamp(min_val, max_val);
    if clamped == current_val {
        None
    } else {
        Some(clamped)
    }
}

pub struct CameraHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    pub latest: Arc<Mutex<FrameBuffer>>,
    pub controls: Arc<Mutex<SharedControls>>,
    pub commands: Arc<Mutex<Vec<ControlCommand>>>,
}

impl CameraHandle {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }

    pub fn queue_set(&self, kind: ControlKind, value: i32, auto: bool) {
        if let Ok(mut cmds) = self.commands.lock() {
            cmds.push(ControlCommand::Set { kind, value, auto });
        }
    }

    pub fn queue_reset_all(&self) {
        if let Ok(mut cmds) = self.commands.lock() {
            cmds.push(ControlCommand::ResetAll);
        }
    }

    pub fn queue_refresh(&self) {
        if let Ok(mut cmds) = self.commands.lock() {
            cmds.push(ControlCommand::Refresh);
        }
    }
}

impl Drop for CameraHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn subtype_to_name(guid: &GUID) -> String {
    if *guid == MFVideoFormat_MJPG {
        "MJPG".to_string()
    } else if *guid == MFVideoFormat_YUY2 {
        "YUY2".to_string()
    } else if *guid == MFVideoFormat_NV12 {
        "NV12".to_string()
    } else if *guid == MFVideoFormat_RGB32 {
        "RGB32".to_string()
    } else if *guid == MFVideoFormat_RGB24 {
        "RGB24".to_string()
    } else if *guid == MFVideoFormat_RGB565 {
        "RGB565".to_string()
    } else if *guid == MFVideoFormat_RGB555 {
        "RGB555".to_string()
    } else if *guid == MFVideoFormat_I420 {
        "I420".to_string()
    } else if *guid == MFVideoFormat_IYUV {
        "IYUV".to_string()
    } else if *guid == MFVideoFormat_UYVY {
        "UYVY".to_string()
    } else if *guid == MFVideoFormat_YV12 {
        "YV12".to_string()
    } else {
        if guid.data2 == 0x0000
            && guid.data3 == 0x0010
            && guid.data4 == [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]
        {
            let bytes = guid.data1.to_le_bytes();
            if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                return String::from_utf8_lossy(&bytes).trim().to_string();
            }
        }
        format!("{guid:?}")
    }
}

fn unpack_u64(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

unsafe fn enum_activates() -> Result<Vec<IMFActivate>, String> {
    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 1).map_err(|e| format!("MFCreateAttributes: {e}"))?;
    let attrs = attrs.ok_or("MFCreateAttributes returned None")?;
    attrs
        .SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
        .map_err(|e| format!("SetGUID VIDCAP: {e}"))?;

    let mut pp_devices: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    MFEnumDeviceSources(&attrs, &mut pp_devices, &mut count)
        .map_err(|e| format!("MFEnumDeviceSources: {e}"))?;

    let mut result = Vec::with_capacity(count as usize);
    if !pp_devices.is_null() {
        let slice = std::slice::from_raw_parts(pp_devices, count as usize);
        for item in slice {
            if let Some(act) = item {
                result.push(act.clone());
            }
        }
        CoTaskMemFree(Some(pp_devices as *const _));
    }
    Ok(result)
}

unsafe fn get_activate_string(act: &IMFActivate, key: &GUID) -> String {
    let mut ptr = windows::core::PWSTR::null();
    let mut len: u32 = 0;
    if act.GetAllocatedString(key, &mut ptr, &mut len).is_ok() && !ptr.is_null() {
        let s = ptr.to_string().unwrap_or_default();
        CoTaskMemFree(Some(ptr.as_ptr() as *const _));
        s
    } else {
        String::new()
    }
}

pub fn list_cameras() -> Result<Vec<CameraDeviceInfo>, String> {
    let _guard = MfGuard::new()?;
    unsafe {
        let acts = enum_activates()?;
        let mut out = Vec::with_capacity(acts.len());
        for (i, act) in acts.iter().enumerate() {
            let name = get_activate_string(act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
            let symbolic_link =
                get_activate_string(act, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK);
            out.push(CameraDeviceInfo {
                index: i,
                name,
                symbolic_link,
            });
        }
        Ok(out)
    }
}

unsafe fn activate_source_by_index(index: usize) -> Result<IMFMediaSource, String> {
    let acts = enum_activates()?;
    let act = acts
        .get(index)
        .ok_or_else(|| format!("Camera index {index} out of range (found {})", acts.len()))?;
    act.ActivateObject::<IMFMediaSource>()
        .map_err(|e| format!("ActivateObject failed: {e}"))
}

unsafe fn query_formats_from_source(source: &IMFMediaSource) -> Result<Vec<VideoFormatInfo>, String> {
    let pd = source
        .CreatePresentationDescriptor()
        .map_err(|e| format!("CreatePresentationDescriptor: {e}"))?;
    let mut selected = BOOL::default();
    let mut sd = None;
    pd.GetStreamDescriptorByIndex(0, &mut selected, &mut sd)
        .map_err(|e| format!("GetStreamDescriptorByIndex: {e}"))?;
    let sd = sd.ok_or("No stream descriptor at index 0")?;
    let handler = sd
        .GetMediaTypeHandler()
        .map_err(|e| format!("GetMediaTypeHandler: {e}"))?;
    let count = handler
        .GetMediaTypeCount()
        .map_err(|e| format!("GetMediaTypeCount: {e}"))?;

    let mut formats = Vec::new();
    for i in 0..count {
        let Ok(mt) = handler.GetMediaTypeByIndex(i) else {
            continue;
        };
        let subtype = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
        let frame_size = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        let (width, height) = unpack_u64(frame_size);
        let frame_rate = mt.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
        let (fps_num, fps_den) = unpack_u64(frame_rate);
        if width == 0 || height == 0 {
            continue;
        }
        formats.push(VideoFormatInfo {
            media_type_index: i,
            subtype_name: subtype_to_name(&subtype),
            width,
            height,
            fps_num,
            fps_den,
        });
    }

    formats.sort_by(|a, b| {
        let area_a = (a.width as u64) * (a.height as u64);
        let area_b = (b.width as u64) * (b.height as u64);
        area_b
            .cmp(&area_a)
            .then_with(|| b.fps().total_cmp(&a.fps()))
            .then_with(|| a.subtype_name.cmp(&b.subtype_name))
    });

    Ok(formats)
}

unsafe fn query_controls_from_source(source: &IMFMediaSource) -> Vec<CameraControlInfo> {
    let mut controls = Vec::new();

    if let Ok(proc_amp) = source.cast::<IAMVideoProcAmp>() {
        let props: &[(&'static str, i32)] = &[
            ("Brightness", VideoProcAmp_Brightness.0),
            ("Contrast", VideoProcAmp_Contrast.0),
            ("Hue", VideoProcAmp_Hue.0),
            ("Saturation", VideoProcAmp_Saturation.0),
            ("Sharpness", VideoProcAmp_Sharpness.0),
            ("Gamma", VideoProcAmp_Gamma.0),
            ("ColorEnable", VideoProcAmp_ColorEnable.0),
            ("WhiteBalance", VideoProcAmp_WhiteBalance.0),
            ("Backlight", VideoProcAmp_BacklightCompensation.0),
            ("Gain", VideoProcAmp_Gain.0),
        ];
        for &(name, prop) in props {
            let (mut min, mut max, mut step, mut default, mut caps) = (0, 0, 0, 0, 0);
            if proc_amp
                .GetRange(prop, &mut min, &mut max, &mut step, &mut default, &mut caps)
                .is_ok()
            {
                let (mut val, mut flags) = (default, VideoProcAmp_Flags_Manual.0);
                let _ = proc_amp.Get(prop, &mut val, &mut flags);
                let auto = (flags & VideoProcAmp_Flags_Auto.0) != 0;
                let supports_auto = (caps & VideoProcAmp_Flags_Auto.0) != 0;
                controls.push(CameraControlInfo {
                    name,
                    kind: ControlKind::ProcAmp(prop),
                    min,
                    max,
                    step: step.max(1),
                    default,
                    supports_auto,
                    value: val,
                    auto,
                });
            }
        }
    }

    if let Ok(cam_ctrl) = source.cast::<IAMCameraControl>() {
        let props: &[(&'static str, i32)] = &[
            ("Pan", CameraControl_Pan.0),
            ("Tilt", CameraControl_Tilt.0),
            ("Roll", CameraControl_Roll.0),
            ("Zoom", CameraControl_Zoom.0),
            ("Exposure", CameraControl_Exposure.0),
            ("Iris", CameraControl_Iris.0),
            ("Focus", CameraControl_Focus.0),
        ];
        for &(name, prop) in props {
            let (mut min, mut max, mut step, mut default, mut caps) = (0, 0, 0, 0, 0);
            if cam_ctrl
                .GetRange(prop, &mut min, &mut max, &mut step, &mut default, &mut caps)
                .is_ok()
            {
                let (mut val, mut flags) = (default, CameraControl_Flags_Manual.0);
                let _ = cam_ctrl.Get(prop, &mut val, &mut flags);
                let auto = (flags & CameraControl_Flags_Auto.0) != 0;
                let supports_auto = (caps & CameraControl_Flags_Auto.0) != 0;
                controls.push(CameraControlInfo {
                    name,
                    kind: ControlKind::Camera(prop),
                    min,
                    max,
                    step: step.max(1),
                    default,
                    supports_auto,
                    value: val,
                    auto,
                });
            }
        }
    }

    controls
}

pub fn probe_camera(index: usize) -> Result<(Vec<VideoFormatInfo>, Vec<CameraControlInfo>), String> {
    let _guard = MfGuard::new()?;
    unsafe {
        let source = activate_source_by_index(index)?;
        let formats = query_formats_from_source(&source)?;
        let controls = query_controls_from_source(&source);
        let _ = source.Shutdown();
        Ok((formats, controls))
    }
}

unsafe fn apply_control(
    source: &IMFMediaSource,
    kind: ControlKind,
    value: i32,
    auto: bool,
) -> Result<(), String> {
    match kind {
        ControlKind::ProcAmp(prop) => {
            let proc_amp = source
                .cast::<IAMVideoProcAmp>()
                .map_err(|e| format!("IAMVideoProcAmp unavailable: {e}"))?;
            let flags = if auto {
                VideoProcAmp_Flags_Auto.0
            } else {
                VideoProcAmp_Flags_Manual.0
            };
            proc_amp
                .Set(prop, value, flags)
                .map_err(|e| format!("VideoProcAmp Set({prop}, {value}, auto={auto}): {e}"))
        }
        ControlKind::Camera(prop) => {
            let cam_ctrl = source
                .cast::<IAMCameraControl>()
                .map_err(|e| format!("IAMCameraControl unavailable: {e}"))?;
            let flags = if auto {
                CameraControl_Flags_Auto.0
            } else {
                CameraControl_Flags_Manual.0
            };
            cam_ctrl
                .Set(prop, value, flags)
                .map_err(|e| format!("CameraControl Set({prop}, {value}, auto={auto}): {e}"))
        }
    }
}

/// Configures `IMFSourceReader` in a Windows 7–compatible way:
/// 1. First opens the reader WITHOUT `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING` (which is Win8+ only!)
///    and reads the camera's native format (MJPG / NV12 / YUY2 / UYVY / I420 / RGB24 / RGB32),
///    decoding frames directly in pure Rust.
/// 2. Only falls back to Media Foundation RGB32 conversion if the camera uses an unknown subtype.
unsafe fn configure_reader(
    source: &IMFMediaSource,
    desired_format: Option<&VideoFormatInfo>,
) -> Result<(IMFSourceReader, NativePixelFormat, u32, u32, i32, String), String> {
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    // Step 1: Win7-safe native reader (no Win8+ video processing attributes).
    let reader = MFCreateSourceReaderFromMediaSource(source, None)
        .map_err(|e| format!("MFCreateSourceReaderFromMediaSource: {e}"))?;

    if let Some(fmt_info) = desired_format {
        // Prefer setting the exact native media type by index via GetNativeMediaType.
        if let Ok(native_mt) = reader.GetNativeMediaType(stream, fmt_info.media_type_index) {
            let _ = reader.SetCurrentMediaType(stream, None, &native_mt);
        } else {
            // Fallback: scan native media types for matching resolution & subtype.
            let mut idx = 0u32;
            while let Ok(mt) = reader.GetNativeMediaType(stream, idx) {
                let st = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
                let (w, h) = unpack_u64(mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
                if w == fmt_info.width
                    && h == fmt_info.height
                    && subtype_to_name(&st).eq_ignore_ascii_case(&fmt_info.subtype_name)
                {
                    let _ = reader.SetCurrentMediaType(stream, None, &mt);
                    break;
                }
                idx += 1;
            }
        }
    }

    let actual_mt = reader
        .GetCurrentMediaType(stream)
        .map_err(|e| format!("GetCurrentMediaType: {e}"))?;
    let subtype_guid = actual_mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
    let subtype_name = subtype_to_name(&subtype_guid);
    let (width, height) = unpack_u64(
        actual_mt
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|e| format!("GetUINT64 frame size: {e}"))?,
    );
    let (fps_num, fps_den) = unpack_u64(actual_mt.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0));
    let actual_fps = if fps_den > 0 {
        fps_num as f64 / fps_den as f64
    } else {
        0.0
    };

    if let Some(pix_fmt) = NativePixelFormat::from_guid(&subtype_guid) {
        let stride = actual_mt
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|s| s as i32)
            .unwrap_or_else(|_| pix_fmt.default_stride(width));
        let label = format!("{width}x{height} @ {actual_fps:.1} fps ({subtype_name})");
        return Ok((reader, pix_fmt, width, height, stride, label));
    }

    // Step 2: Rare exotic pixel format -> fallback to MF video processing -> RGB32 (Win8+).
    drop(reader);
    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 1).map_err(|e| format!("MFCreateAttributes: {e}"))?;
    let attrs = attrs.ok_or("MFCreateAttributes returned None")?;
    let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);

    let reader = MFCreateSourceReaderFromMediaSource(source, &attrs)
        .map_err(|e| format!("MFCreateSourceReaderFromMediaSource(fallback): {e}"))?;

    let out_mt: IMFMediaType =
        MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
    out_mt
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(|e| format!("SetGUID major: {e}"))?;
    out_mt
        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
        .map_err(|e| format!("SetGUID RGB32: {e}"))?;
    reader
        .SetCurrentMediaType(stream, None, &out_mt)
        .map_err(|e| format!("SetCurrentMediaType(RGB32 fallback): {e}"))?;

    let actual_mt = reader
        .GetCurrentMediaType(stream)
        .map_err(|e| format!("GetCurrentMediaType(fallback): {e}"))?;
    let (w, h) = unpack_u64(actual_mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
    let stride = actual_mt
        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
        .map(|s| s as i32)
        .unwrap_or((w * 4) as i32);
    let label = format!("{w}x{h} @ {actual_fps:.1} fps ({subtype_name}->RGB32)");
    Ok((reader, NativePixelFormat::Rgb32, w, h, stride, label))
}

pub fn start_camera(
    index: usize,
    desired_format: Option<VideoFormatInfo>,
    on_frame: impl Fn() + Send + 'static,
) -> CameraHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let latest = Arc::new(Mutex::new(FrameBuffer {
        width: 0,
        height: 0,
        rgba: Vec::new(),
        frame_id: 0,
        fps: 0.0,
        format_label: String::from("starting..."),
        error: None,
    }));
    let controls = Arc::new(Mutex::new(SharedControls {
        version: 0,
        items: Vec::new(),
        last_error: None,
    }));
    let commands = Arc::new(Mutex::new(Vec::<ControlCommand>::new()));

    let stop_t = Arc::clone(&stop);
    let latest_t = Arc::clone(&latest);
    let controls_t = Arc::clone(&controls);
    let commands_t = Arc::clone(&commands);

    let join = thread::spawn(move || {
        let _guard = match MfGuard::new() {
            Ok(g) => g,
            Err(e) => {
                if let Ok(mut fb) = latest_t.lock() {
                    fb.error = Some(e);
                }
                on_frame();
                return;
            }
        };

        unsafe {
            let source = match activate_source_by_index(index) {
                Ok(s) => s,
                Err(e) => {
                    if let Ok(mut fb) = latest_t.lock() {
                        fb.error = Some(e);
                    }
                    on_frame();
                    return;
                }
            };

            let initial_controls = query_controls_from_source(&source);
            if let Ok(mut c) = controls_t.lock() {
                c.items = initial_controls;
                c.version += 1;
            }

            let (reader, pix_fmt, width, height, default_stride, fmt_label) =
                match configure_reader(&source, desired_format.as_ref()) {
                    Ok(v) => v,
                    Err(e) => {
                        if let Ok(mut fb) = latest_t.lock() {
                            fb.error = Some(e);
                        }
                        let _ = source.Shutdown();
                        on_frame();
                        return;
                    }
                };

            let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let mut frame_id: u64 = 0;
            let mut fps_counter: u32 = 0;
            let mut fps_timer = Instant::now();
            let mut last_sample_time = Instant::now();
            let mut measured_fps: f32 = 0.0;
            let mut rgba_scratch: Vec<u8> = vec![0u8; (width as usize) * (height as usize) * 4];

            while !stop_t.load(Ordering::Relaxed) {
                let pending: Vec<ControlCommand> = {
                    if let Ok(mut q) = commands_t.lock() {
                        q.drain(..).collect()
                    } else {
                        Vec::new()
                    }
                };
                if !pending.is_empty() {
                    let (sets, reset, refresh) = coalesce_commands(pending);
                    let mut last_err: Option<String> = None;

                    if reset {
                        let snapshot = controls_t
                            .lock()
                            .map(|c| c.items.clone())
                            .unwrap_or_default();
                        for ctrl in snapshot {
                            if let Err(e) = apply_control(
                                &source,
                                ctrl.kind,
                                ctrl.default,
                                ctrl.default_auto_flag(),
                            ) {
                                last_err = Some(e);
                            }
                        }
                    }

                    for (kind, value, auto) in sets {
                        if let Err(e) = apply_control(&source, kind, value, auto) {
                            last_err = Some(e);
                        }
                    }

                    if reset || refresh || last_err.is_some() {
                        let refreshed = query_controls_from_source(&source);
                        if let Ok(mut c) = controls_t.lock() {
                            c.items = refreshed;
                            c.last_error = last_err;
                            c.version += 1;
                        }
                    }
                }

                let mut stream_index: u32 = 0;
                let mut stream_flags: u32 = 0;
                let mut timestamp: i64 = 0;
                let mut sample = None;

                let hr = reader.ReadSample(
                    stream,
                    0,
                    Some(&mut stream_index),
                    Some(&mut stream_flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                );

                if let Err(e) = hr {
                    if let Ok(mut fb) = latest_t.lock() {
                        fb.error = Some(format!("ReadSample failed: {e}"));
                        fb.fps = 0.0;
                    }
                    on_frame();
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }

                let Some(sample) = sample else {
                    if last_sample_time.elapsed() > Duration::from_secs(1) {
                        measured_fps = 0.0;
                        if let Ok(mut fb) = latest_t.lock() {
                            fb.fps = 0.0;
                        }
                    }
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };

                let Ok(buffer) = sample.ConvertToContiguousBuffer() else {
                    continue;
                };

                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut max_len: u32 = 0;
                let mut cur_len: u32 = 0;
                if buffer
                    .Lock(&mut data_ptr, Some(&mut max_len), Some(&mut cur_len))
                    .is_ok()
                {
                    let src = std::slice::from_raw_parts(data_ptr, cur_len as usize);
                    let decoded = decode_native_frame(
                        pix_fmt,
                        src,
                        width,
                        height,
                        default_stride,
                        &mut rgba_scratch,
                    );
                    let _ = buffer.Unlock();

                    if let Some((dw, dh)) = decoded {
                        last_sample_time = Instant::now();
                        frame_id += 1;
                        fps_counter += 1;
                        let elapsed = fps_timer.elapsed().as_secs_f32();
                        if elapsed >= 0.5 {
                            measured_fps = fps_counter as f32 / elapsed;
                            fps_counter = 0;
                            fps_timer = Instant::now();
                        }

                        if let Ok(mut fb) = latest_t.lock() {
                            fb.width = dw;
                            fb.height = dh;
                            std::mem::swap(&mut fb.rgba, &mut rgba_scratch);
                            fb.frame_id = frame_id;
                            fb.fps = measured_fps;
                            fb.format_label = fmt_label.clone();
                            fb.error = None;
                        }
                        on_frame();
                    }
                }
            }

            drop(reader);
            let _ = source.Shutdown();
        }
    });

    CameraHandle {
        stop,
        join: Some(join),
        latest,
        controls,
        commands,
    }
}

pub fn capture_single_snapshot(
    camera_index: usize,
    output_path: &str,
    desired_format: Option<VideoFormatInfo>,
) -> Result<(u32, u32, String, f32), String> {
    let handle = start_camera(camera_index, desired_format, || {});
    let start = Instant::now();
    let timeout = Duration::from_secs(6);

    loop {
        if let Ok(fb) = handle.latest.lock() {
            if let Some(err) = &fb.error {
                let err = err.clone();
                drop(fb);
                return Err(err);
            }
            if fb.frame_id >= 5 && fb.width > 0 && fb.height > 0 && !fb.rgba.is_empty() {
                let img = image::RgbaImage::from_raw(fb.width, fb.height, fb.rgba.clone())
                    .ok_or("Failed to build RgbaImage from captured frame")?;
                img.save(output_path)
                    .map_err(|e| format!("Failed to save snapshot {output_path}: {e}"))?;
                return Ok((fb.width, fb.height, fb.format_label.clone(), fb.fps));
            }
        }
        if start.elapsed() > timeout {
            return Err("Timed out waiting for camera frames".to_string());
        }
        thread::sleep(Duration::from_millis(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_rgba_top_down_and_padded_stride() {
        let src = [
            10, 20, 30, 0, 40, 50, 60, 0, 99, 99, 99, 99,
            70, 80, 90, 0, 100, 110, 120, 0, 88, 88, 88, 88,
        ];
        let mut dst = Vec::new();
        assert!(bgra_to_rgba_into(&src, 2, 2, 12, &mut dst));
        assert_eq!(
            dst,
            vec![
                30, 20, 10, 255, 60, 50, 40, 255,
                90, 80, 70, 255, 120, 110, 100, 255,
            ]
        );
    }

    #[test]
    fn bgra_to_rgba_bottom_up() {
        let src = [1, 2, 3, 0, 4, 5, 6, 0];
        let mut dst = Vec::new();
        assert!(bgra_to_rgba_into(&src, 1, 2, -4, &mut dst));
        assert_eq!(dst, vec![6, 5, 4, 255, 3, 2, 1, 255]);
    }

    #[test]
    fn bgra_to_rgba_rejects_short_buffer() {
        let src = [0u8; 7];
        let mut dst = Vec::new();
        assert!(!bgra_to_rgba_into(&src, 2, 1, 8, &mut dst));
        assert!(!bgra_to_rgba_into(&src, 0, 1, 8, &mut dst));
    }

    #[test]
    fn nv12_yuy2_uyvy_i420_decode_neutral_gray() {
        // Y=128, U=128, V=128 -> roughly neutral mid-gray (~130, 130, 130, 255)
        let mut dst = Vec::new();
        let nv12 = [128u8, 128, 128, 128, 128, 128]; // 2x2 Y + 2x1 UV
        assert!(nv12_to_rgba_into(&nv12, 2, 2, 2, &mut dst));
        assert_eq!(dst.len(), 16);
        assert!((dst[0] as i32 - 130).abs() <= 2 && dst[3] == 255);

        let yuy2 = [128u8, 128, 128, 128]; // 2x1
        assert!(yuy2_to_rgba_into(&yuy2, 2, 1, 4, &mut dst));
        assert_eq!(dst.len(), 8);
        assert!((dst[0] as i32 - 130).abs() <= 2 && dst[7] == 255);

        let uyvy = [128u8, 128, 128, 128]; // 2x1
        assert!(uyvy_to_rgba_into(&uyvy, 2, 1, 4, &mut dst));
        assert_eq!(dst.len(), 8);
        assert!((dst[0] as i32 - 130).abs() <= 2);

        let i420 = [128u8, 128, 128, 128, 128, 128]; // 2x2 Y + 1 U + 1 V
        assert!(i420_to_rgba_into(&i420, 2, 2, 2, &mut dst));
        assert_eq!(dst.len(), 16);
        assert!((dst[0] as i32 - 130).abs() <= 2);
    }

    #[test]
    fn coalesce_commands_keeps_latest_per_control() {
        let k1 = ControlKind::ProcAmp(0);
        let k2 = ControlKind::ProcAmp(1);
        let cmds = vec![
            ControlCommand::Set { kind: k1, value: 10, auto: false },
            ControlCommand::Set { kind: k2, value: 20, auto: true },
            ControlCommand::Set { kind: k1, value: 99, auto: false },
            ControlCommand::Refresh,
        ];
        let (sets, reset, refresh) = coalesce_commands(cmds);
        assert!(!reset);
        assert!(refresh);
        assert_eq!(sets, vec![(k1, 99, false), (k2, 20, true)]);
    }

    #[test]
    fn coalesce_commands_reset_clears_earlier_sets() {
        let k1 = ControlKind::ProcAmp(0);
        let cmds = vec![
            ControlCommand::Set { kind: k1, value: 50, auto: false },
            ControlCommand::ResetAll,
            ControlCommand::Set { kind: k1, value: 75, auto: false },
        ];
        let (sets, reset, _) = coalesce_commands(cmds);
        assert!(reset);
        assert_eq!(sets, vec![(k1, 75, false)]);
    }

    #[test]
    fn pixel_filters_grayscale_and_invert() {
        let mut px = [255, 0, 0, 255];
        apply_pixel_filters(&mut px, true, false);
        assert_eq!(px[0], px[1]);
        assert_eq!(px[1], px[2]);
        assert_eq!(px[3], 255);

        let mut px2 = [10, 20, 30, 255];
        apply_pixel_filters(&mut px2, false, true);
        assert_eq!(px2, [245, 235, 225, 255]);
    }

    #[test]
    fn transform_rgba_90_cw_and_flips() {
        let src = [255, 0, 0, 255, 0, 255, 0, 255];
        let (w, h, out) = transform_rgba(&src, 2, 1, 1, false, false);
        assert_eq!((w, h), (1, 2));
        assert_eq!(out, vec![255, 0, 0, 255, 0, 255, 0, 255]);

        let (w2, h2, out2) = transform_rgba(&src, 2, 1, 0, true, false);
        assert_eq!((w2, h2), (2, 1));
        assert_eq!(out2, vec![0, 255, 0, 255, 255, 0, 0, 255]);
    }

    #[test]
    fn find_best_format_prefers_exact_then_res_then_first() {
        let formats = vec![
            VideoFormatInfo {
                media_type_index: 0,
                subtype_name: "NV12".into(),
                width: 3840,
                height: 2160,
                fps_num: 60,
                fps_den: 1,
            },
            VideoFormatInfo {
                media_type_index: 1,
                subtype_name: "MJPG".into(),
                width: 1920,
                height: 1080,
                fps_num: 60,
                fps_den: 1,
            },
        ];
        assert_eq!(find_best_format_index(&formats, 1920, 1080, 60, "MJPG"), 1);
        assert_eq!(find_best_format_index(&formats, 1920, 1080, 30, "NV12"), 1);
        assert_eq!(find_best_format_index(&formats, 640, 480, 30, "MJPG"), 0);
    }

    #[test]
    fn subtype_to_name_handles_known_and_fourcc() {
        assert_eq!(subtype_to_name(&MFVideoFormat_MJPG), "MJPG");
        assert_eq!(subtype_to_name(&MFVideoFormat_NV12), "NV12");
        let h264 = GUID::from_values(
            u32::from_le_bytes(*b"H264"),
            0x0000,
            0x0010,
            [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        );
        assert_eq!(subtype_to_name(&h264), "H264");
    }

    #[test]
    fn estimate_mean_luma_handles_black_white_and_empty() {
        assert_eq!(estimate_mean_luma(&[]), 0.0);
        let black = [0, 0, 0, 255, 0, 0, 0, 255];
        let white = [255, 255, 255, 255, 255, 255, 255, 255];
        assert!(estimate_mean_luma(&black).abs() < 0.01);
        assert!((estimate_mean_luma(&white) - 255.0).abs() < 0.01);
    }

    #[test]
    fn auto_brightness_step_deadzone_and_direction() {
        assert_eq!(compute_auto_brightness_step(100, 0, 200, 1, 126.0, 128.0), None);
        let brighter = compute_auto_brightness_step(100, 0, 200, 1, 60.0, 128.0).unwrap();
        assert!(brighter > 100 && brighter <= 124);
        let darker = compute_auto_brightness_step(100, 0, 200, 1, 200.0, 128.0).unwrap();
        assert!(darker < 100 && darker >= 76);
        assert_eq!(compute_auto_brightness_step(200, 0, 200, 1, 20.0, 128.0), None);
    }
}
