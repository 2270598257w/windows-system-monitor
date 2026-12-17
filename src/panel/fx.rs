//! 桌面音频特效：屏幕底部正中的特效层。
//!
//! 特效层是一块贴桌面的分层窗口（HWND_BOTTOM：壁纸之上、其它窗口之下），
//! 用一块 32bpp 预乘 ARGB 缓冲软件渲染，再用 `UpdateLayeredWindow` 提交。
//! 只有有声音时才渲染，静音时窗口隐藏，开销为零。
//!
//! 方案：频谱柱 / 声波曲线 / 粒子流 / 脉冲环（极光光带在 `glow.rs`）。

use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU8, Ordering};

use windows_sys::Win32::Foundation::{HWND, POINT, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, HWND_BOTTOM, RegisterClassExW, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNA, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::glow::hsv_to_rgb;
use super::power::wide_nul;

const CLASS: &str = "SysMonFxWnd";
/// 特效层高度（像素）。
const HEIGHT: i32 = 300;
/// 特效层最大宽度（像素）。
const MAX_WIDTH: i32 = 1600;
/// 最多同时存在的粒子数。
const MAX_PARTICLES: usize = 420;
/// 最多同时存在的脉冲环数。
const MAX_RINGS: usize = 10;

/// 特效层：32bpp 预乘 ARGB 缓冲 + 一次 `UpdateLayeredWindow` 提交。
pub(super) struct Surface {
    pub(super) hwnd: HWND,
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    pub(super) w: i32,
    pub(super) h: i32,
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) shown: bool,
}

impl Surface {
    pub(super) unsafe fn new(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) -> Option<Self> {
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        ReleaseDC(null_mut(), screen);
        if dc.is_null() {
            return None;
        }
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB as u32;
        let mut bits: *mut std::ffi::c_void = null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp as HGDIOBJ);
        Some(Self {
            hwnd,
            dc,
            bmp,
            old,
            bits: bits as *mut u32,
            w,
            h,
            x,
            y,
            shown: false,
        })
    }

    pub(super) fn clear(&mut self) {
        unsafe { std::ptr::write_bytes(self.bits, 0, (self.w * self.h) as usize) }
    }

    /// 加色混合一块矩形（预乘 ARGB，亮度与透明度一起累加并饱和），不做任何变换。
    pub(super) fn rect_raw(&mut self, x: i32, y: i32, w: i32, h: i32, c: (u8, u8, u8), a: f32) {
        let a = a.clamp(0.0, 1.0);
        if a <= 0.004 || w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.w);
        let y1 = (y + h).min(self.h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (r, g, b) = (c.0 as f32 * a, c.1 as f32 * a, c.2 as f32 * a);
        let da = a * 255.0;
        let stride = self.w as usize;
        for yy in y0..y1 {
            let row = yy as usize * stride;
            for xx in x0..x1 {
                unsafe {
                    let p = *self.bits.add(row + xx as usize);
                    let na = ((p >> 24) as f32 + da).min(255.0) as u32;
                    let nr = (((p >> 16) & 0xFF) as f32 + r).min(255.0) as u32;
                    let ng = (((p >> 8) & 0xFF) as f32 + g).min(255.0) as u32;
                    let nb = ((p & 0xFF) as f32 + b).min(255.0) as u32;
                    *self.bits.add(row + xx as usize) = (na << 24) | (nr << 16) | (ng << 8) | nb;
                }
            }
        }
    }

    /// 加色混合一块矩形（预乘 ARGB，亮度与透明度一起累加并饱和）。
    ///
    /// 积木的「位置」与「尺寸」统一在这里做仿射变换：绘制函数只管按自己的
    /// 画法输出，尺寸围绕基线缩放、位置决定基线落在特效层的哪一条水平线上。
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: (u8, u8, u8), a: f32) {
        let k = [0.6f32, 1.0, 1.4][SIZE.load(Ordering::Relaxed).min(2) as usize];
        let base = match PLACE.load(Ordering::Relaxed) {
            1 => self.h as f32 * 0.55,
            2 => self.h as f32 * 0.15,
            _ => self.h as f32,
        };
        let cx = self.w as f32 / 2.0;
        let x = (cx - (cx - x as f32) * k).floor() as i32;
        let y = (base - (self.h as f32 - y as f32) * k).floor() as i32;
        let w = (w as f32 * k).round().max(1.0) as i32;
        let h = (h as f32 * k).round().max(1.0) as i32;
        self.rect_raw(x, y, w, h, c, a);
    }

    /// 把一张同尺寸的三通道灰度文字遮罩合成到缓冲上（标准 src-over，预乘 ARGB）。
    ///
    /// 遮罩来自 GDI 文字绘制：红通道是正文、绿通道是程序名、蓝通道是指标数值。
    /// 这样一次 GDI 绘制就能得到三种颜色的混合文字，不需要逐段重画。
    pub(super) fn composite_channels(
        &mut self,
        mask: &[u8],
        main: (u8, u8, u8),
        prog: (u8, u8, u8),
        metric: (u8, u8, u8),
    ) {
        let n = (self.w as usize) * (self.h as usize);
        if mask.len() < n * 4 {
            return;
        }
        for i in 0..n {
            let r = mask[i * 4 + 2] as u32; // 红通道：正文（含暗色的第二行）
            let g = mask[i * 4 + 1] as u32; // 绿通道：程序名
            let b = mask[i * 4] as u32; // 蓝通道：指标数值
            if (r | g | b) == 0 {
                continue;
            }
            // 三通道互不重叠：直接线性叠加成预乘源颜色。
            let sr = (r * main.0 as u32 + g * prog.0 as u32 + b * metric.0 as u32) / 255;
            let sg = (r * main.1 as u32 + g * prog.1 as u32 + b * metric.1 as u32) / 255;
            let sb = (r * main.2 as u32 + g * prog.2 as u32 + b * metric.2 as u32) / 255;
            let sa = r.max(g).max(b);
            unsafe {
                let p = *self.bits.add(i);
                let da = (p >> 24) & 0xFF;
                let dr = (p >> 16) & 0xFF;
                let dg = (p >> 8) & 0xFF;
                let db = p & 0xFF;
                // src-over：dst = src + dst * (1 - a_src)
                let inv = 255 - sa;
                let na = (sa + da * inv / 255).min(255);
                let nr = (sr + dr * inv / 255).min(255);
                let ng = (sg + dg * inv / 255).min(255);
                let nb = (sb + db * inv / 255).min(255);
                *self.bits.add(i) = (na << 24) | (nr << 16) | (ng << 8) | nb;
            }
        }
    }

    /// 以指定整体不透明度提交（0~255）：用于做淡入淡出，不需要重画位图。
    pub(super) unsafe fn present_alpha(&mut self, alpha: u8) {
        let dst = POINT { x: self.x, y: self.y };
        let size = SIZE {
            cx: self.w,
            cy: self.h,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: 0,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: 1,
        };
        UpdateLayeredWindow(
            self.hwnd,
            null_mut(),
            &dst,
            &size,
            self.dc,
            &src,
            0,
            &blend,
            ULW_ALPHA,
        );
        if !self.shown {
            ShowWindow(self.hwnd, SW_SHOWNA);
            self.shown = true;
        }
    }

    pub(super) unsafe fn present(&mut self) {
        self.present_alpha(255);
    }

    pub(super) unsafe fn hide(&mut self) {
        if self.shown {
            ShowWindow(self.hwnd, SW_HIDE);
            self.shown = false;
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp as HGDIOBJ);
            DeleteDC(self.dc);
        }
    }
}

struct Particle {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    life: f32,
    max: f32,
    size: i32,
    hue: f32,
}

struct Ring {
    r: f32,
    a: f32,
    hue: f32,
}

/// 桌面特效控制器。
pub struct Fx {
    surface: Option<Surface>,
    /// 特效开关位图：bit i = 方案 i 启用（bit 0 的极光光带由 glow.rs 负责）。
    /// 可以多选叠加；1~8 全部为 0 时不渲染。
    pub mask: u32,
    /// 每块积木自己的配色编号（0~4）。
    pub palettes: [u8; 9],
    /// 每块积木的位置（0=底部 1=居中 2=顶部）。
    pub places: [u8; 9],
    /// 每块积木的尺寸（0=小 1=中 2=大）。
    pub sizes: [u8; 9],
    pub intensity: u32,
    pub speed: u32,
    particles: Vec<Particle>,
    rings: Vec<Ring>,
    phase: f32,
    last_level: f32,
    seed: u32,
}

fn next_rand(state: &mut u32) -> f32 {
    *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    (*state >> 8) as f32 / 16_777_216.0
}

/// 当前正在绘制的积木的配色编号（渲染循环按积木切换，绘制函数只读它）。
static PALETTE: AtomicU8 = AtomicU8::new(0);
/// 当前积木的位置：0=底部 1=居中 2=顶部。
static PLACE: AtomicU8 = AtomicU8::new(0);
/// 当前积木的尺寸：0=小 1=中 2=大。
static SIZE: AtomicU8 = AtomicU8::new(1);

/// 位置 → 颜色：按当前积木的配色取色（同一套位置渐变，换的是色相区间）。
/// 0=极光（青绿→蓝紫） 1=暖色（橙→金） 2=冰蓝 3=彩虹 4=霓虹（紫→粉）
fn hue_rgb(t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let hue = match PALETTE.load(Ordering::Relaxed) {
        0 => 150.0 + t * 135.0,
        1 => 18.0 + t * 42.0,
        2 => 188.0 + t * 42.0,
        3 => (t * 360.0) % 360.0,
        _ => 285.0 + t * 70.0,
    };
    hsv_to_rgb(hue, 0.85, 1.0)
}

/// 取某个位置（0 中间 ~ 1 两侧）的频段能量；没有频谱时退化为电平的一半。
fn band_at(bands: Option<&[f32]>, d: f32, level: f32) -> f32 {
    match bands {
        Some(b) if !b.is_empty() => {
            let pos = d.clamp(0.0, 1.0) * (b.len() - 1) as f32;
            let i0 = pos.floor() as usize;
            let i1 = (i0 + 1).min(b.len() - 1);
            let t = pos - i0 as f32;
            (b[i0] * (1.0 - t) + b[i1] * t).clamp(0.0, 1.0)
        }
        _ => (level * 0.5).clamp(0.0, 1.0),
    }
}

/// 频谱柱：中间低频、两侧高频，柱体自下而上分四段渐亮，顶部一颗光点。
fn draw_bars(s: &mut Surface, level: f32, bands: Option<&[f32]>, gain: f32) {
    let n = 48;
    let bw = s.w as f32 / n as f32;
    let max_h = s.h as f32 * 0.86;
    for i in 0..n {
        let d = (i as f32 - (n as f32 - 1.0) / 2.0).abs() / ((n - 1) as f32 / 2.0);
        let v = band_at(bands, d, level);
        let bh = (v * max_h).clamp(3.0, max_h) as i32;
        let x = (i as f32 * bw) as i32;
        let w = (bw - 3.0).max(1.0) as i32;
        let color = hue_rgb(d);
        for seg in 0..4 {
            let y1 = s.h - bh * seg / 4;
            let y0 = s.h - bh * (seg + 1) / 4;
            let a = (0.22 + 0.78 * seg as f32 / 3.0) * gain;
            s.rect(x + 1, y0, w, (y1 - y0).max(1), color, a);
        }
        s.rect(x + 1, s.h - bh - 3, w, 3, color, gain);
    }
}

/// 声波曲线：把频段能量连成一条平滑曲线，外加一层柔光。
fn draw_wave(s: &mut Surface, level: f32, bands: Option<&[f32]>, gain: f32, phase: f32) {
    let n = 180;
    let mid = s.h as f32 * 0.58;
    let amp = s.h as f32 * 0.44;
    let step = (s.w / n).max(1);
    let mut prev = mid;
    for i in 0..=n {
        let t = i as f32 / n as f32;
        let d = (t - 0.5).abs() * 2.0;
        let v = band_at(bands, d, level);
        let wob = (t * 9.0 + phase).sin() * 0.05 * s.h as f32;
        let y = mid - v * amp + wob;
        let x = (t * s.w as f32) as i32;
        let color = hue_rgb(d);
        let (y0, y1) = if y < prev { (y, prev) } else { (prev, y) };
        let span = (y1 - y0) as i32 + 2;
        // 外晕 + 亮线
        s.rect(x, y0 as i32 - 5, step, span + 10, color, 0.16 * gain);
        s.rect(x, y0 as i32 - 1, step, span, color, 0.9 * gain);
        prev = y;
    }
}

/// 粒子流：底部正中不断升起粒子，速度与亮度跟随电平。
fn draw_particles(
    s: &mut Surface,
    level: f32,
    gain: f32,
    speed: f32,
    dt: f32,
    ps: &mut Vec<Particle>,
    seed: &mut u32,
) {
    let emit = ((level * 14.0 * speed) as usize).min(26);
    for _ in 0..emit {
        if ps.len() >= MAX_PARTICLES {
            break;
        }
        let x = next_rand(seed) * s.w as f32;
        let hue = (x / s.w as f32 - 0.5).abs() * 2.0;
        ps.push(Particle {
            x,
            y: s.h as f32 - 3.0,
            vx: (next_rand(seed) - 0.5) * 46.0,
            vy: -(70.0 + next_rand(seed) * 170.0) * (0.45 + level) * speed,
            life: 0.0,
            max: 0.9 + next_rand(seed) * 1.5,
            size: 1 + (next_rand(seed) * 3.0) as i32,
            hue,
        });
    }
    ps.retain_mut(|p| {
        p.life += dt;
        if p.life >= p.max {
            return false;
        }
        p.x += p.vx * dt;
        p.y += p.vy * dt;
        let k = 1.0 - p.life / p.max;
        s.rect(p.x as i32, p.y as i32, p.size, p.size, hue_rgb(p.hue), k * k * gain);
        true
    });
}

/// 脉冲环：电平突然抬升（节拍）时从底部正中放出一圈椭圆环。
fn draw_rings(
    s: &mut Surface,
    level: f32,
    gain: f32,
    speed: f32,
    dt: f32,
    rings: &mut Vec<Ring>,
    last: &mut f32,
    seed: &mut u32,
) {
    if level - *last > 0.1 && rings.len() < MAX_RINGS {
        rings.push(Ring {
            r: 10.0,
            a: 1.0,
            hue: next_rand(seed),
        });
    }
    *last = level;
    let cx = s.w as f32 / 2.0;
    let cy = s.h as f32 - 6.0;
    rings.retain_mut(|r| {
        r.r += dt * 280.0 * speed;
        r.a -= dt * 0.5;
        if r.a <= 0.0 {
            return false;
        }
        let n = 96;
        for i in 0..n {
            let ang = i as f32 / n as f32 * std::f32::consts::TAU;
            let x = cx + r.r * ang.cos();
            let y = cy - r.r * ang.sin() * 0.5;
            if y < 0.0 {
                continue;
            }
            s.rect(x as i32, y as i32, 3, 3, hue_rgb(r.hue), r.a * gain);
        }
        true
    });
}

/// 星空闪烁：固定位置的星点，亮度按频段与相位闪烁，亮星带十字星芒。
fn draw_starry(s: &mut Surface, level: f32, bands: Option<&[f32]>, gain: f32, phase: f32) {
    let n = 260;
    for i in 0..n {
        let hx = hash(i * 2 + 1);
        let hy = hash(i * 2 + 2);
        let x = (hx * s.w as f32) as i32;
        let y = (hy * s.h as f32 * 0.95) as i32;
        let d = (x as f32 / s.w as f32 - 0.5).abs() * 2.0;
        let v = band_at(bands, d, level);
        let twinkle = (phase * (1.5 + hx * 3.0) + hx * 40.0).sin() * 0.5 + 0.5;
        let a = (0.12 + 0.88 * v * twinkle) * gain;
        let size = if hy > 0.9 {
            3
        } else if hy > 0.6 {
            2
        } else {
            1
        };
        let color = hue_rgb(d);
        s.rect(x, y, size, size, color, a);
        if size >= 3 && a > 0.5 {
            s.rect(x - 2, y, 7, 1, color, a * 0.35);
            s.rect(x, y - 2, 1, 7, color, a * 0.35);
        }
    }
}

/// 位置哈希：星点位置固定，不随帧变化。
fn hash(n: u32) -> f32 {
    let mut x = n.wrapping_mul(0x9E37_79B9);
    x ^= x >> 15;
    x = x.wrapping_mul(0x85EB_CA6B);
    x ^= x >> 13;
    (x & 0x00FF_FFFF) as f32 / 16_777_216.0
}

/// 液态波纹：三层不同速度的正弦叠加，振幅跟电平走。
fn draw_ripple(s: &mut Surface, level: f32, bands: Option<&[f32]>, gain: f32, phase: f32) {
    let n = 200;
    let step = (s.w / n).max(1);
    for layer in 0..3 {
        let base = s.h as f32 * (0.74 - layer as f32 * 0.17);
        let speed = 1.0 + layer as f32 * 0.6;
        let mut prev = base;
        for i in 0..=n {
            let t = i as f32 / n as f32;
            let d = (t - 0.5).abs() * 2.0;
            let v = band_at(bands, d, level);
            let wave = (t * (7.0 + layer as f32 * 3.0) + phase * speed).sin();
            let y = base - (v * 0.5 + 0.12) * s.h as f32 * 0.5 * (0.6 + 0.4 * wave);
            let x = (t * s.w as f32) as i32;
            let color = hue_rgb((d + layer as f32 * 0.15).min(1.0));
            let (y0, y1) = if y < prev { (y, prev) } else { (prev, y) };
            let span = (y1 - y0) as i32 + 2;
            let a = (0.75 - layer as f32 * 0.18) * gain;
            s.rect(x, y0 as i32 - 6, step, span + 12, color, a * 0.14);
            s.rect(x, y0 as i32 - 1, step, span, color, a);
            prev = y;
        }
    }
}

/// 极光幕布：竖向光幕从上垂下，长度与亮度跟频段走，整体缓慢摆动。
fn draw_curtain(s: &mut Surface, level: f32, bands: Option<&[f32]>, gain: f32, phase: f32) {
    let step = 6;
    let mut x = 0;
    while x < s.w {
        let t = x as f32 / s.w as f32;
        let d = (t - 0.5).abs() * 2.0;
        let v = band_at(bands, d, level);
        let sway = (t * 5.0 + phase * 0.8).sin() * 14.0;
        let len = ((0.25 + 0.75 * v) * s.h as f32 * 0.9) as i32;
        let top = (s.h as f32 * 0.04 + sway).max(0.0) as i32;
        let color = hue_rgb(d);
        for seg in 0..6 {
            let y0 = top + len * seg / 6;
            let y1 = top + len * (seg + 1) / 6;
            let a = (0.85 - seg as f32 * 0.13) * gain * (0.35 + 0.65 * v);
            s.rect(x, y0, step - 1, (y1 - y0).max(1), color, a);
        }
        x += step;
    }
}

/// 律动方阵：方块矩阵自下而上点亮，点亮高度就是频段能量。
fn draw_matrix(s: &mut Surface, level: f32, bands: Option<&[f32]>, gain: f32, phase: f32) {
    let cols = 40;
    let rows = 12;
    let cw = s.w as f32 / cols as f32;
    let rh = s.h as f32 / rows as f32;
    for c in 0..cols {
        let d = (c as f32 - (cols as f32 - 1.0) / 2.0).abs() / ((cols - 1) as f32 / 2.0);
        let v = band_at(bands, d, level);
        let lit = v * rows as f32;
        for r in 0..rows {
            let k = (lit - r as f32).clamp(0.0, 1.0);
            if k <= 0.02 {
                continue;
            }
            let pulse = (phase * 2.0 + c as f32 * 0.3 + r as f32 * 0.5).sin() * 0.15 + 0.85;
            let x = (c as f32 * cw) as i32 + 2;
            let y = s.h - ((r + 1) as f32 * rh) as i32 + 2;
            s.rect(
                x,
                y,
                (cw - 4.0).max(1.0) as i32,
                (rh - 4.0).max(1.0) as i32,
                hue_rgb(d),
                k * pulse * gain * 0.85,
            );
        }
    }
}

impl Fx {
    /// 在工作区底部正中创建特效层（不创建窗口时返回空控制器）。
    pub unsafe fn new(work: &RECT, mask: u32, intensity: u32, speed: u32) -> Self {
        let class = wide_nul(CLASS);
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(DefWindowProcW);
        wc.hInstance = GetModuleHandleW(null());
        wc.lpszClassName = class.as_ptr();
        RegisterClassExW(&wc);

        let full = (work.right - work.left).max(1);
        let w = ((full as f32) * 0.7) as i32;
        let w = w.clamp(320, MAX_WIDTH.min(full));
        let x = work.left + (full - w) / 2;
        let y = work.bottom - HEIGHT;
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            class.as_ptr(),
            null(),
            WS_POPUP,
            x,
            y,
            w,
            HEIGHT,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null_mut(),
        );
        let surface = if hwnd.is_null() {
            None
        } else {
            SetWindowPos(
                hwnd,
                HWND_BOTTOM,
                x,
                y,
                w,
                HEIGHT,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            Surface::new(hwnd, x, y, w, HEIGHT)
        };
        Self {
            surface,
            mask,
            palettes: [0; 9],
            places: [0; 9],
            sizes: [1; 9],
            intensity,
            speed,
            particles: Vec::new(),
            rings: Vec::new(),
            phase: 0.0,
            last_level: 0.0,
            seed: 0x1234_5678,
        }
    }

    /// 每帧调用：没有声音时直接隐藏，不渲染。
    /// 多种方案同时启用时依次叠加绘制（加色混合）。
    pub unsafe fn render(&mut self, level: f32, bands: Option<&[f32]>, dt: f32) {
        let mask = self.mask;
        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        // bit 0 是边缘极光光带（glow.rs），这里只管 1~8 的桌面特效。
        if mask & 0x1FE == 0 || level < 0.012 {
            surface.hide();
            return;
        }
        let gain = [0.55, 0.8, 1.0][self.intensity.min(2) as usize];
        let speed = [0.6, 1.0, 1.6][self.speed.min(2) as usize];
        self.phase += dt * speed * 1.5;
        let phase = self.phase;
        surface.clear();
        for kind in 1..=8u32 {
            if mask & (1 << kind) == 0 {
                continue;
            }
            // 每块积木用自己的配色 / 位置 / 尺寸：绘制函数只读这三个全局量。
            let i = kind as usize;
            PALETTE.store(self.palettes[i], Ordering::Relaxed);
            PLACE.store(self.places[i], Ordering::Relaxed);
            SIZE.store(self.sizes[i], Ordering::Relaxed);
            match kind {
                1 => draw_bars(surface, level, bands, gain),
                2 => draw_wave(surface, level, bands, gain, phase),
                3 => draw_particles(
                    surface,
                    level,
                    gain,
                    speed,
                    dt,
                    &mut self.particles,
                    &mut self.seed,
                ),
                4 => draw_rings(
                    surface,
                    level,
                    gain,
                    speed,
                    dt,
                    &mut self.rings,
                    &mut self.last_level,
                    &mut self.seed,
                ),
                5 => draw_starry(surface, level, bands, gain, phase),
                6 => draw_ripple(surface, level, bands, gain, phase),
                7 => draw_curtain(surface, level, bands, gain, phase),
                8 => draw_matrix(surface, level, bands, gain, phase),
                _ => {}
            }
        }
        surface.present();
    }

    pub unsafe fn hide(&mut self) {
        if let Some(s) = self.surface.as_mut() {
            s.hide();
        }
    }
}
