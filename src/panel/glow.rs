//! 屏幕边缘光带：跟随音频电平呼吸的"氛围灯"。
//!
//! 每个光带段是一个独立的分层窗口：
//! - 渐变只在创建时画一次（从屏幕边缘向内由亮变黑）；
//! - 之后每帧只调 `SetLayeredWindowAttributes` 改整体透明度，没有任何逐像素重绘；
//! - 黑色作为色键透明，渐变的暗端自然淡出。
//!
//! 这是"资源占用最低"的关键：每帧的开销只有几十次系统调用，CPU 几乎不涨，
//! 真正的开销只在有声音、需要改透明度的那几帧。

use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, DC_BRUSH, EndPaint, FillRect, HBRUSH, HDC, GetStockObject, PAINTSTRUCT,
    SetDCBrushColor,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GWLP_USERDATA, GetWindowLongPtrW, HWND_TOPMOST,
    LWA_ALPHA, LWA_COLORKEY, RegisterClassExW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNA,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_ERASEBKGND,
    WM_PAINT, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_POPUP,
};

use super::power::wide_nul;

const CLASS: &str = "SysMonGlowWnd";
/// 光带厚度（像素）：从屏幕边缘向内渐变的宽度。
const DEPTH: i32 = 56;
/// 上下边各分多少段。
const TOP_SEGMENTS: usize = 16;
/// 左右边各分多少段。
const SIDE_SEGMENTS: usize = 8;
/// 色键：纯黑作为透明色，渐变的暗端自然淡出。
const COLOR_KEY: u32 = 0x0000_0000;
/// 满强度时的整体透明度。
const MAX_ALPHA: f32 = 235.0;
/// 没有频谱时各段的亮度占比；有频谱时频段能量只补足剩下的部分。
const BASE_SHARE: f32 = 0.42;

/// 频段 → 颜色：低频偏青绿、高频偏蓝紫，整圈是一条极光渐变。
/// 颜色在创建时烘进位图，运行期只改透明度，所以配色不花任何 CPU。
fn band_color(band: usize, total: usize, base: (u8, u8, u8)) -> (u8, u8, u8) {
    let t = if total > 1 {
        band as f32 / (total - 1) as f32
    } else {
        0.0
    };
    // 色相从 150°（青绿）扫到 285°（蓝紫）；饱和度拉满，亮度取面板能量条的水平。
    let hue = 150.0 + t * 135.0;
    let (r, g, b) = hsv_to_rgb(hue, 0.85, 1.0);
    // 与面板配色做一点混合，保证整体还是同一套色调。
    (
        ((r as u16 * 3 + base.0 as u16) / 4) as u8,
        ((g as u16 * 3 + base.1 as u16) / 4) as u8,
        ((b as u16 * 3 + base.2 as u16) / 4) as u8,
    )
}

pub(crate) fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h as u32 / 60 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((r + m) * 255.0) as u8,
        ((g + m) * 255.0) as u8,
        ((b + m) * 255.0) as u8,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

/// 一段光带的绘制参数（挂在窗口的用户数据上，WM_PAINT 时取用）。
struct SegPaint {
    edge: Edge,
    w: i32,
    h: i32,
    color: (u8, u8, u8),
}

/// 一段光带窗口。
pub struct Segment {
    hwnd: HWND,
    /// 频段编号：频谱阶段按频段能量点亮，纯电平阶段不用。
    pub band: usize,
    shown: bool,
}

/// 屏幕四周的光带。
pub struct Glow {
    segs: Vec<Segment>,
}

#[inline]
fn colorref(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// 把一段光带的渐变画进给定 DC：边缘最亮，向内衰减到纯黑（色键透明）。
unsafe fn paint_dc(hdc: HDC, p: &SegPaint) {
    let brush = GetStockObject(DC_BRUSH) as HBRUSH;
    let (r, g, b) = p.color;
    match p.edge {
        Edge::Top | Edge::Bottom => {
            for row in 0..p.h {
                let from_edge = if p.edge == Edge::Top {
                    row
                } else {
                    p.h - 1 - row
                };
                let k = (1.0 - from_edge as f32 / DEPTH as f32)
                    .clamp(0.0, 1.0)
                    .powf(1.6);
                SetDCBrushColor(
                    hdc,
                    colorref(
                        (r as f32 * k) as u8,
                        (g as f32 * k) as u8,
                        (b as f32 * k) as u8,
                    ),
                );
                let rc = RECT {
                    left: 0,
                    top: row,
                    right: p.w,
                    bottom: row + 1,
                };
                FillRect(hdc, &rc, brush);
            }
        }
        Edge::Left | Edge::Right => {
            for col in 0..p.w {
                let from_edge = if p.edge == Edge::Left {
                    col
                } else {
                    p.w - 1 - col
                };
                let k = (1.0 - from_edge as f32 / DEPTH as f32)
                    .clamp(0.0, 1.0)
                    .powf(1.6);
                SetDCBrushColor(
                    hdc,
                    colorref(
                        (r as f32 * k) as u8,
                        (g as f32 * k) as u8,
                        (b as f32 * k) as u8,
                    ),
                );
                let rc = RECT {
                    left: col,
                    top: 0,
                    right: col + 1,
                    bottom: p.h,
                };
                FillRect(hdc, &rc, brush);
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SegPaint;
            if !p.is_null() {
                paint_dc(hdc, &*p);
            }
            EndPaint(hwnd, &ps);
            0
        }
        // 自己整段重画，不需要系统先擦背景（擦一次就白闪一下）。
        WM_ERASEBKGND => 1,
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

unsafe fn register() {
    let class = wide_nul(CLASS);
    let mut wc: WNDCLASSEXW = std::mem::zeroed();
    wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
    wc.lpfnWndProc = Some(wnd_proc);
    wc.hInstance = GetModuleHandleW(null());
    wc.lpszClassName = class.as_ptr();
    RegisterClassExW(&wc);
}

unsafe fn create_segment(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    edge: Edge,
    color: (u8, u8, u8),
    band: usize,
) -> Option<Segment> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let class = wide_nul(CLASS);
    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
        class.as_ptr(),
        null(),
        WS_POPUP,
        x,
        y,
        w,
        h,
        null_mut(),
        null_mut(),
        GetModuleHandleW(null()),
        null_mut(),
    );
    if hwnd.is_null() {
        return None;
    }
    let paint = Box::into_raw(Box::new(SegPaint { edge, w, h, color }));
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, paint as isize);
    // 初始完全透明：有声音时才显示。
    SetLayeredWindowAttributes(hwnd, COLOR_KEY, 0, LWA_COLORKEY | LWA_ALPHA);
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        x,
        y,
        w,
        h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    Some(Segment {
        hwnd,
        band,
        shown: true,
    })
}

impl Glow {
    /// 沿工作区（不含任务栏）四边铺一圈光带段。
    pub unsafe fn new(work: &RECT, color: (u8, u8, u8)) -> Self {
        register();
        let mut segs = Vec::new();
        let width = (work.right - work.left).max(1);
        let height = (work.bottom - work.top).max(1);

        let seg_w = width / TOP_SEGMENTS as i32;
        for i in 0..TOP_SEGMENTS {
            let x = work.left + i as i32 * seg_w;
            let w = if i == TOP_SEGMENTS - 1 {
                work.right - x
            } else {
                seg_w
            };
            let top_color = band_color(i, TOP_SEGMENTS, color);
            let bottom_color = band_color(TOP_SEGMENTS - 1 - i, TOP_SEGMENTS, color);
            if let Some(s) = create_segment(x, work.top, w, DEPTH, Edge::Top, top_color, i) {
                segs.push(s);
            }
            if let Some(s) = create_segment(
                x,
                work.bottom - DEPTH,
                w,
                DEPTH,
                Edge::Bottom,
                bottom_color,
                TOP_SEGMENTS - 1 - i,
            ) {
                segs.push(s);
            }
        }

        let seg_h = height / SIDE_SEGMENTS as i32;
        for i in 0..SIDE_SEGMENTS {
            let y = work.top + i as i32 * seg_h;
            let h = if i == SIDE_SEGMENTS - 1 {
                work.bottom - y
            } else {
                seg_h
            };
            let left_color = band_color(i * 2, TOP_SEGMENTS, color);
            let right_color = band_color((SIDE_SEGMENTS - 1 - i) * 2, TOP_SEGMENTS, color);
            if let Some(s) = create_segment(work.left, y, DEPTH, h, Edge::Left, left_color, i * 2)
            {
                segs.push(s);
            }
            if let Some(s) = create_segment(
                work.right - DEPTH,
                y,
                DEPTH,
                h,
                Edge::Right,
                right_color,
                (SIDE_SEGMENTS - 1 - i) * 2,
            ) {
                segs.push(s);
            }
        }

        Glow { segs }
    }

    /// 每帧只改透明度：没有逐像素重绘。
    ///
    /// `level` 是平滑后的输出电平（0~1）；`bands` 给出时按频段能量点亮各段
    /// （频谱阶段），否则所有段用同一个亮度（纯电平阶段）。
    pub unsafe fn update(&mut self, level: f32, bands: Option<&[f32]>) {
        let level = level.clamp(0.0, 1.0);
        for s in &mut self.segs {
            let v = match bands {
                Some(b) if s.band < b.len() => {
                    level * (BASE_SHARE + (1.0 - BASE_SHARE) * b[s.band].clamp(0.0, 1.0))
                }
                _ => level,
            };
            let alpha = (v * MAX_ALPHA).round() as u8;
            if alpha == 0 {
                if s.shown {
                    ShowWindow(s.hwnd, SW_HIDE);
                    s.shown = false;
                }
            } else {
                SetLayeredWindowAttributes(s.hwnd, COLOR_KEY, alpha, LWA_COLORKEY | LWA_ALPHA);
                if !s.shown {
                    ShowWindow(s.hwnd, SW_SHOWNA);
                    s.shown = true;
                }
            }
        }
    }

    /// 全部隐藏（面板隐藏时用）。
    pub unsafe fn hide(&mut self) {
        for s in &mut self.segs {
            if s.shown {
                ShowWindow(s.hwnd, SW_HIDE);
                s.shown = false;
            }
        }
    }
}
