//! 分层窗口渲染：GDI 画双通道遮罩（红 = 文字 / 绿 = 能量条）-> Rust 逐像素合成预乘 ARGB ->
//! `UpdateLayeredWindow`。
//!
//! 合成时会对两个通道各做一次半径 2 的盒式模糊，把模糊结果当作"荧光晕"与主色取最大值，
//! 于是文字和能量条都会带一圈柔和的荧光；文字核心再向白色提亮，形成荧光笔效果。
//! 文字用配置的字体颜色（默认蓝），能量条固定用绿色。
//!
//! 进度条与波形支持"正常 / 异常"整段变色（[`Layer::zone_bar`] / [`Layer::zone_wave`]）：
//! 正常时沿用配置的能量条颜色（默认绿色），异常时实际填充部分整条变红；
//! 轨道等低覆盖率背景保持原来的透明底色，不参与变色。

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{HWND, POINT, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW, DC_BRUSH,
    DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FillRect, GetDC, GetStockObject,
    GetTextExtentPoint32W, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, LOGFONTW, ReleaseDC, SelectObject,
    SetBkMode, SetDCBrushColor, SetTextColor,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow};

use super::lines::{Action, Line, LineKind, SideWidget, StripCell};

const TRANSPARENT: i32 = 1;
const FW_NORMAL: i32 = 400;
const FW_BOLD: i32 = 700;
const DEFAULT_CHARSET: u8 = 1;
const OUT_DEFAULT_PRECIS: u8 = 0;
const CLIP_DEFAULT_PRECIS: u8 = 0;
const DEFAULT_PITCH: u8 = 0;
const FF_SWISS: u8 = 32;

const FACE: &str = "Microsoft YaHei UI";

/// 荧光晕的模糊半径（像素）。
const GLOW_RADIUS: usize = 2;
/// 荧光晕强度（0 = 关闭）。
pub const GLOW: f32 = 0.85;
/// 第二条能量条（上行 / 写）不再使用琥珀色：状态颜色与下行一致，
/// 靠"自顶向下 + 空心块"区分方向。
pub const BAR2_RGB: (u8, u8, u8) = (0x5C, 0xF2, 0xFF);

/// 三段状态色：安全绿 / 注意黄 / 危险红。
pub const LEVEL_RGB: [(u8, u8, u8); 3] = [
    (0x38, 0xF2, 0x8C),
    (0xFF, 0xC8, 0x3D),
    (0xFF, 0x4D, 0x5E),
];

/// 轨道底色：中性冷灰，不随能量条状态变化。
pub const TRACK_RGB: (u8, u8, u8) = (0x6E, 0x7D, 0x92);

/// 覆盖率（0~255）到 0~1 的查找表：合成循环里不再逐像素做除法。
const fn build_cov_lut() -> [f32; 256] {
    let mut t = [0.0f32; 256];
    let mut i = 0usize;
    while i < 256 {
        t[i] = i as f32 / 255.0;
        i += 1;
    }
    t
}
static COV_LUT: [f32; 256] = build_cov_lut();

const ZONE_INSIDE: u8 = 0x80;
const ZONE_TRACK: u8 = 0x40;
const ZONE_DOWN_MASK: u8 = 0x03;
const ZONE_UP_SHIFT: u8 = 2;
const ZONE_UP_MASK: u8 = 0x0C;

/// 需要按负载等级着色的能量条或波形区域。
#[derive(Debug, Clone, Copy)]
struct StateRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    down: u8,
    up: u8,
    track: bool,
}

/// 波形条的最大采样列数（与 [`crate::panel::lines::WAVE_LEN`] 一致）。
pub const WAVE_COLUMNS: usize = 40;
/// 右侧竖向波形小窗的宽度（像素）。
pub const SIDE_W: i32 = 92;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

pub struct Fonts {
    pub title: HFONT,
    pub clock: HFONT,
    pub section: HFONT,
    pub normal: HFONT,
    pub small: HFONT,
    pub line_height: i32,
    pub small_height: i32,
    pub title_height: i32,
    pub clock_height: i32,
    pub wave_height: i32,
}

impl Fonts {
    pub fn new(pt: f32, dpi: i32) -> Self {
        let title = make_font(pt * 1.25, true, dpi);
        let clock = make_font(pt * 1.85, true, dpi);
        let section = make_font(pt * 0.98, true, dpi);
        let normal = make_font(pt, false, dpi);
        let small = make_font(pt * 0.85, false, dpi);
        let px = (pt * dpi as f32 / 72.0).round() as i32;
        let line_height = (px as f32 * 1.42).round().max(8.0) as i32;
        Self {
            title,
            clock,
            section,
            normal,
            small,
            line_height,
            small_height: (px as f32 * 1.2).round().max(7.0) as i32,
            title_height: (px as f32 * 1.7).round().max(10.0) as i32,
            clock_height: (px as f32 * 2.35).round().max(14.0) as i32,
            wave_height: (line_height as f32 * 1.35).round().max(14.0) as i32,
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.title);
            DeleteObject(self.clock);
            DeleteObject(self.section);
            DeleteObject(self.normal);
            DeleteObject(self.small);
        }
    }
}

fn make_font(pt: f32, bold: bool, dpi: i32) -> HFONT {
    unsafe {
        let mut lf: LOGFONTW = std::mem::zeroed();
        lf.lfHeight = -((pt * dpi as f32 / 72.0).round() as i32);
        lf.lfWeight = if bold { FW_BOLD } else { FW_NORMAL };
        lf.lfCharSet = DEFAULT_CHARSET;
        lf.lfOutPrecision = OUT_DEFAULT_PRECIS;
        lf.lfClipPrecision = CLIP_DEFAULT_PRECIS;
        lf.lfQuality = ANTIALIASED_QUALITY as u8;
        lf.lfPitchAndFamily = DEFAULT_PITCH | FF_SWISS;
        let name = wide(FACE);
        let n = name.len().min(31);
        lf.lfFaceName[..n].copy_from_slice(&name[..n]);
        CreateFontIndirectW(&lf)
    }
}

struct Dib {
    dc: HDC,
    bmp: HBITMAP,
    bits: *mut u8,
    old: HGDIOBJ,
}

impl Dib {
    fn new(w: i32, h: i32) -> Option<Self> {
        unsafe {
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
            bmi.bmiHeader.biCompression = BI_RGB;
            let mut bits: *mut c_void = null_mut();
            let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp);
            Some(Self {
                dc,
                bmp,
                bits: bits as *mut u8,
                old,
            })
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

/// 一个分层窗口 + 它的两块位图（遮罩 / 输出）。
pub struct Layer {
    pub hwnd: HWND,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    mask: Dib,
    out: Dib,
    dpi: i32,
    cov_t: Vec<u8>,
    cov_b: Vec<u8>,
    cov_b2: Vec<u8>,
    tmp: Vec<u8>,
    glow_t: Vec<u8>,
    glow_b: Vec<u8>,
    glow_b2: Vec<u8>,
    /// 本帧需要按正常 / 异常统一变色的能量条或波形。
    zones: Vec<StateRect>,
    /// 这些矩形里的像素不参与状态变色（异常高亮边框等要保持配置色）。
    zone_clears: Vec<(i32, i32, i32, i32)>,
    /// 上一次 auto_fit 拟合出来的字号与对应的行数（避免每帧重复试几十次字号）。
    fit_pt: f32,
    fit_lines: usize,
    /// 模糊的中间结果（三个通道各一份）。
    tmp_b: Vec<u8>,
    tmp_b2: Vec<u8>,
    /// 垂直模糊的滑动窗口和（每列一个，三个通道共 3*w 个）。
    scratch: Vec<u32>,
}

impl Layer {
    pub fn new(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) -> Option<Self> {
        let w = w.max(1);
        let h = h.max(1);
        Some(Self {
            hwnd,
            x,
            y,
            w,
            h,
            mask: Dib::new(w, h)?,
            out: Dib::new(w, h)?,
            dpi: screen_dpi(),
            cov_t: Vec::new(),
            cov_b: Vec::new(),
            cov_b2: Vec::new(),
            tmp: Vec::new(),
            glow_t: Vec::new(),
            glow_b: Vec::new(),
            glow_b2: Vec::new(),
            zones: Vec::new(),
            zone_clears: Vec::new(),
            fit_pt: 0.0,
            fit_lines: 0,
            tmp_b: Vec::new(),
            tmp_b2: Vec::new(),
            scratch: Vec::new(),
        })
    }

    pub fn resize(&mut self, x: i32, y: i32, w: i32, h: i32) -> bool {
        let w = w.max(1);
        let h = h.max(1);
        // 缩放比例或跨不同 DPI 的显示器后 DPI 会变，每次重排都重新读取。
        self.dpi = screen_dpi();
        if w == self.w && h == self.h {
            self.x = x;
            self.y = y;
            return true;
        }
        let (Some(mask), Some(out)) = (Dib::new(w, h), Dib::new(w, h)) else {
            return false;
        };
        self.mask = mask;
        self.out = out;
        self.x = x;
        self.y = y;
        self.w = w;
        self.h = h;
        self.cov_t.clear();
        self.cov_b.clear();
        self.tmp.clear();
        self.glow_t.clear();
        self.glow_b.clear();
        self.zones.clear();
        self.zone_clears.clear();
        self.fit_pt = 0.0;
        self.fit_lines = 0;
        true
    }

    pub fn dpi(&self) -> i32 {
        self.dpi
    }

    /// 清空遮罩（全黑 = 无内容）
    pub fn clear(&mut self) {
        unsafe {
            SetDCBrushColor(self.mask.dc, 0);
            let brush = GetStockObject(DC_BRUSH) as HBRUSH;
            let rc = RECT {
                left: 0,
                top: 0,
                right: self.w,
                bottom: self.h,
            };
            FillRect(self.mask.dc, &rc, brush);
            SetBkMode(self.mask.dc, TRANSPARENT);
            // 分区通道放在 alpha 字节里，GDI 不会碰它，这里显式清零
            let n = (self.w as usize) * (self.h as usize);
            let mask = std::slice::from_raw_parts_mut(self.mask.bits as *mut u8, n * 4);
            for px in mask.chunks_exact_mut(4) {
                px[3] = 0;
            }
        }
        self.zones.clear();
        self.zone_clears.clear();
    }

    /// 登记一条横向能量条。
    ///
    /// 只给实际填充写入状态色；`track=true` 时同时把整条轨道标为中性底色。
    pub fn zone_bar(&mut self, x: i32, y: i32, w: i32, h: i32, ratio: f32, level: u8) {
        self.zone_bar_dual(x, y, w, h, ratio, level, level);
    }

    /// 与 [`zone_bar`] 相同，但两条通道可分别指定等级。
    pub fn zone_bar_dual(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        ratio: f32,
        down: u8,
        up: u8,
    ) {
        let fill = (w as f32 * ratio.clamp(0.0, 1.0)).round() as i32;
        self.push_zone(x, y, fill, h, down, up, false);
        if fill < w {
            self.push_zone(x + fill, y, w - fill, h, 0, 0, true);
        }
    }

    /// 登记一块波形：下行 / 读与上行 / 写可以分别使用不同等级。
    pub fn zone_wave(&mut self, x: i32, y: i32, w: i32, h: i32, down: u8, up: u8) {
        // 整块波形区域都标为轨道：只有覆盖率高的实心块使用状态色，
        // 基线、参考刻度和淡淡的荧光保持中性底色。
        self.push_zone(x, y, w, h, down, up, true);
    }

    fn push_zone(&mut self, x: i32, y: i32, w: i32, h: i32, down: u8, up: u8, track: bool) {
        if w > 0 && h > 0 {
            self.zones.push(StateRect {
                x,
                y,
                w,
                h,
                down: down.clamp(0, 3),
                up: up.clamp(0, 3),
                track,
            });
        }
    }

    /// 这块区域不参与分区配色（要在登记分区之后调用，覆盖掉相邻分区扩出来的晕）。
    pub fn zone_clear(&mut self, x: i32, y: i32, w: i32, h: i32) {
        if w > 0 && h > 0 {
            self.zone_clears.push((x, y, w, h));
        }
    }

    pub fn select_font(&self, font: HFONT) {
        unsafe {
            SelectObject(self.mask.dc, font);
        }
    }

    pub fn text_width(&self, s: &str) -> i32 {
        let w = wide(s);
        let mut size = SIZE { cx: 0, cy: 0 };
        unsafe {
            GetTextExtentPoint32W(self.mask.dc, w.as_ptr(), w.len() as i32, &mut size);
        }
        size.cx
    }

    /// 在文字通道（红）画文字；gray 决定文字的相对强度（255 = 主色）。
    pub fn text(&self, s: &str, x: i32, y: i32, w: i32, h: i32, gray: u8, align: Align) {
        self.text_channel(s, x, y, w, h, gray, align, 0);
    }

    /// 在能量条通道（绿）画文字。
    pub fn text_bar(&self, s: &str, x: i32, y: i32, w: i32, h: i32, gray: u8, align: Align) {
        self.text_channel(s, x, y, w, h, gray, align, 8);
    }

    fn text_channel(
        &self,
        s: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        gray: u8,
        align: Align,
        shift: u32,
    ) {
        if s.is_empty() || w <= 0 || h <= 0 {
            return;
        }
        let ws = wide(s);
        let mut rc = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        let fmt = DT_NOPREFIX | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS
            | match align {
                Align::Left => DT_LEFT,
                Align::Center => DT_CENTER,
                Align::Right => DT_RIGHT,
            };
        unsafe {
            SetTextColor(self.mask.dc, ((gray as u32) << shift) & 0x00FF_FFFF);
            DrawTextW(self.mask.dc, ws.as_ptr(), ws.len() as i32, &mut rc, fmt);
        }
    }

    /// 文字通道（红）矩形：文字、边框、按钮底色。
    pub fn rect(&self, x: i32, y: i32, w: i32, h: i32, gray: u8) {
        self.rect_channel(x, y, w, h, gray, 0);
    }

    /// 能量条通道（绿）矩形：进度条、波形块。
    pub fn rect_bar(&self, x: i32, y: i32, w: i32, h: i32, gray: u8) {
        self.rect_channel(x, y, w, h, gray, 8);
    }

    /// 第二条能量条通道（蓝）矩形：上行 / 写入波形。
    pub fn rect_bar2(&self, x: i32, y: i32, w: i32, h: i32, gray: u8) {
        self.rect_channel(x, y, w, h, gray, 16);
    }

    fn rect_channel(&self, x: i32, y: i32, w: i32, h: i32, gray: u8, shift: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        unsafe {
            // 用系统自带的 DC 画刷改色填充：每个矩形不再创建 / 销毁一个 GDI 对象，
            // 一帧里有上千个小方块，这一项能省掉上千次 CreateSolidBrush / DeleteObject。
            SetDCBrushColor(self.mask.dc, ((gray as u32) << shift) & 0x00FF_FFFF);
            let brush = GetStockObject(DC_BRUSH) as HBRUSH;
            let rc = RECT {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            };
            FillRect(self.mask.dc, &rc, brush);
        }
    }

    /// 合成并提交到窗口。
    ///
    /// - `text_rgb`：文字（荧光）颜色；`bar_rgb`：能量条颜色；
    /// - `glow`：荧光晕强度（0 = 关闭）。
    ///
    /// 性能：先把整块输出填成"纯背景"，再只处理有内容的行与像素，
    /// 0.3 秒刷新一次时这部分开销可以忽略。
    pub fn present(
        &mut self,
        opacity: f32,
        bg_alpha: f32,
        text_rgb: (u8, u8, u8),
        bar_rgb: (u8, u8, u8),
        bar2_rgb: (u8, u8, u8),
        glow: f32,
    ) {
        let w = self.w as usize;
        let h = self.h as usize;
        let n = w * h;
        let (tr, tg, tb) = text_rgb;
        let (br, bgc, bb) = bar_rgb;
        let (b2r, b2g, b2b) = bar2_rgb;
        let a_bg = (bg_alpha * opacity).clamp(0.0, 1.0);
        let opacity = opacity.clamp(0.0, 1.0);

        unsafe {
            // 0) 状态通道：只登记"异常"的能量条 / 波形，正常时沿用配置的绿色。
            //    写入的区域会向外扩一圈，让荧光晕也变成同样的红色；
            //    合成时只对实际填充（高覆盖率）上色，低覆盖率的轨道背景保持原样。
            if !self.zones.is_empty() || !self.zone_clears.is_empty() {
                let pad = GLOW_RADIUS as i32 + 1;
                let mask_mut = std::slice::from_raw_parts_mut(self.mask.bits as *mut u8, n * 4);
                for z in &self.zones {
                    let x0 = (z.x - pad).max(0);
                    let x1 = (z.x + z.w + pad).min(self.w);
                    let y0 = (z.y - pad).max(0);
                    let y1 = (z.y + z.h + pad).min(self.h);
                    for py in y0..y1 {
                        for px in x0..x1 {
                            let i = (py as usize * w + px as usize) * 4;
                            let inside = px >= z.x
                                && px < z.x + z.w
                                && py >= z.y
                                && py < z.y + z.h;
                            let old = mask_mut[i + 3];
                            // 轨道只标记自身，不向外扩荧光，避免出现一大片灰色。
                            if z.track && !inside {
                                continue;
                            }
                            let was_inside = old & ZONE_INSIDE;
                            let was_track = old & ZONE_TRACK;
                            let dn = (old & ZONE_DOWN_MASK).max(z.down & ZONE_DOWN_MASK);
                            let up = ((old & ZONE_UP_MASK) >> ZONE_UP_SHIFT)
                                .max(z.up & ZONE_DOWN_MASK);
                            let now_inside = if inside { ZONE_INSIDE } else { 0 };
                            let track = if z.track { ZONE_TRACK } else { 0 };
                            mask_mut[i + 3] = was_inside
                                | now_inside
                                | was_track
                                | track
                                | dn
                                | (up << ZONE_UP_SHIFT);
                        }
                    }
                }
                for (cx, cy, cw, ch) in &self.zone_clears {
                    let x0 = (*cx).max(0);
                    let x1 = (*cx + *cw).min(self.w);
                    let y0 = (*cy).max(0);
                    let y1 = (*cy + *ch).min(self.h);
                    for py in y0..y1 {
                        for px in x0..x1 {
                            let i = (py as usize * w + px as usize) * 4;
                            mask_mut[i + 3] = 0;
                        }
                    }
                }
            }

            let mask = std::slice::from_raw_parts(self.mask.bits as *const u8, n * 4);
            let mask32 = std::slice::from_raw_parts(self.mask.bits as *const u32, n);

            // 缓冲区只在尺寸变化时重新分配；每帧都会整块覆盖，不需要先清零。
            if self.cov_t.len() != n {
                self.cov_t.resize(n, 0);
                self.cov_b.resize(n, 0);
                self.cov_b2.resize(n, 0);
                self.glow_t.resize(n, 0);
                self.glow_b.resize(n, 0);
                self.glow_b2.resize(n, 0);
                self.tmp.resize(n, 0);
                self.tmp_b.resize(n, 0);
                self.tmp_b2.resize(n, 0);
            }
            if self.scratch.len() < w * 3 {
                self.scratch.resize(w * 3, 0);
            }

            // 1) 取出三个通道的覆盖率，并找到内容底边（下面的行全是空的）
            let mut max_y = 0usize;
            for y in 0..h {
                let base = y * w;
                let mut any = 0u32;
                for i in base..base + w {
                    let px = mask32[i];
                    self.cov_t[i] = (px >> 16) as u8;
                    self.cov_b[i] = (px >> 8) as u8;
                    self.cov_b2[i] = px as u8;
                    any |= px & 0x00FF_FFFF;
                }
                if any != 0 {
                    max_y = y;
                }
            }
            let rows = (max_y + 1).min(h);
            let used = rows * w;

            // 2) 荧光晕：只在有内容的行上做模糊（三个通道合并成两遍）
            let use_glow = glow > 0.001 && rows > 0;
            if use_glow {
                blur3_rows(
                    &self.cov_t[..used],
                    &self.cov_b[..used],
                    &self.cov_b2[..used],
                    &mut self.tmp[..used],
                    &mut self.tmp_b[..used],
                    &mut self.tmp_b2[..used],
                    w,
                    rows,
                    GLOW_RADIUS,
                );
                blur3_cols(
                    &self.tmp[..used],
                    &self.tmp_b[..used],
                    &self.tmp_b2[..used],
                    &mut self.glow_t[..used],
                    &mut self.glow_b[..used],
                    &mut self.glow_b2[..used],
                    w,
                    rows,
                    GLOW_RADIUS,
                    &mut self.scratch[..w * 3],
                );
            }

            // 3) 整块先填纯背景（预乘黑 + 背景透明度）。
            //    合成循环会跳过空像素并保留输出位图里的旧值，所以每帧都必须整块重填，
            //    否则上一帧的文字会残留在空像素上。
            let bg_val: u32 = ((a_bg * 255.0) as u32) << 24;
            {
                let out32 = std::slice::from_raw_parts_mut(self.out.bits as *mut u32, n);
                out32.fill(bg_val);
            }

            // 4) 只合成有内容的像素
            let out = std::slice::from_raw_parts_mut(self.out.bits as *mut u8, n * 4);
            for i in 0..used {
                let ct_raw = self.cov_t[i];
                let cb_raw = self.cov_b[i];
                let cb2_raw = self.cov_b2[i];
                // 面板里绝大多数像素是空的：先做纯整数判断，避免对空像素做浮点运算。
                if (ct_raw | cb_raw | cb2_raw) == 0
                    && (self.glow_t[i] | self.glow_b[i] | self.glow_b2[i]) == 0
                {
                    continue;
                }
                let ct = COV_LUT[ct_raw as usize];
                let cb = COV_LUT[cb_raw as usize];
                let at = if use_glow {
                    ct.max(COV_LUT[self.glow_t[i] as usize] * glow).clamp(0.0, 1.0)
                } else {
                    ct
                };
                let ab = if use_glow {
                    cb.max(COV_LUT[self.glow_b[i] as usize] * glow * 0.8)
                        .clamp(0.0, 1.0)
                } else {
                    cb
                };
                if at <= 0.002 && ab <= 0.002 && cb2_raw <= 1 {
                    continue;
                }
                // 文字核心向白色提亮，边缘的荧光晕保持原色
                let boost = 0.38 * ct;
                let rt = tr as f32 + (255.0 - tr as f32) * boost;
                let gt = tg as f32 + (255.0 - tg as f32) * boost;
                let bt = tb as f32 + (255.0 - tb as f32) * boost;
                // 第三通道（上行 / 写）也带一点荧光，与下行保持同一视觉强度。
                let ab2 = if use_glow {
                    COV_LUT[cb2_raw as usize]
                        .max(COV_LUT[self.glow_b2[i] as usize] * glow * 0.65)
                        .clamp(0.0, 1.0)
                } else {
                    COV_LUT[cb2_raw as usize]
                };
                let w1 = ab * (1.0 - at);
                let w2 = ab2 * (1.0 - at) * (1.0 - ab);
                let fg = at + w1 + w2;
                // 能量条 / 波形按负载等级取色：绿 / 黄 / 红。
                // 轨道单独使用中性灰，且只在实际有填充时生效，不会跟着状态变色。
                let zone = mask[i * 4 + 3];
                let inside = zone & ZONE_INSIDE != 0;
                let track = zone & ZONE_TRACK != 0;
                let dn_raw = zone & ZONE_DOWN_MASK;
                let up_raw = (zone & ZONE_UP_MASK) >> ZONE_UP_SHIFT;
                let dn_level = dn_raw.saturating_sub(1) as usize;
                let up_level = up_raw.saturating_sub(1) as usize;
                let strong = cb >= 0.45;
                let strong2 = ab2 >= 0.45;
                let zone_color = |lv: usize| -> (f32, f32, f32) {
                    let c = LEVEL_RGB[lv.min(2)];
                    (c.0 as f32, c.1 as f32, c.2 as f32)
                };
                let (cr, cg, cb) = if track && !strong {
                    (TRACK_RGB.0 as f32, TRACK_RGB.1 as f32, TRACK_RGB.2 as f32)
                } else if inside && strong && dn_raw > 0 {
                    zone_color(dn_level)
                } else {
                    (br as f32, bgc as f32, bb as f32)
                };
                let (c2r, c2g, c2b) = if track && !strong2 {
                    (TRACK_RGB.0 as f32, TRACK_RGB.1 as f32, TRACK_RGB.2 as f32)
                } else if inside && strong2 && up_raw > 0 {
                    zone_color(up_level)
                } else {
                    (b2r as f32, b2g as f32, b2b as f32)
                };
                let fr = rt * at + cr * w1 + c2r * w2;
                let fgc = gt * at + cg * w1 + c2g * w2;
                let fb = bt * at + cb * w1 + c2b * w2;

                let t = fg * opacity;
                let inv = 1.0 - t;
                let a = t + a_bg * inv;
                let r = fr * opacity;
                let g = fgc * opacity;
                let b = fb * opacity;
                let lim = a * 255.0;
                out[i * 4] = b.min(lim) as u8;
                out[i * 4 + 1] = g.min(lim) as u8;
                out[i * 4 + 2] = r.min(lim) as u8;
                out[i * 4 + 3] = lim as u8;
            }

            let pos = POINT {
                x: self.x,
                y: self.y,
            };
            let size = SIZE {
                cx: self.w,
                cy: self.h,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &pos,
                &size,
                self.out.dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
        }
    }
}

/// 盒式模糊的倒数表：`(sum * INV[len]) >> 16` 等价于 `sum / len`（len ≤ 5 时完全一致），
/// 合成阶段每帧要做几百万次除法，换成乘法能省掉最贵的那部分。
const INV: [u32; 6] = [0, 65536, 32768, 21845, 16384, 13107];

#[inline(always)]
fn div_len(sum: u32, len: usize) -> u8 {
    if len < INV.len() {
        ((sum * INV[len]) >> 16) as u8
    } else {
        (sum / len as u32) as u8
    }
}

/// 三个通道一起做水平方向的盒式模糊（半径 r）。
/// 滑动窗口求和，三个通道共用同一次遍历，内存带宽占用只有分开做的三分之一。
#[allow(clippy::too_many_arguments)]
fn blur3_rows(
    t: &[u8],
    b: &[u8],
    b2: &[u8],
    dt: &mut [u8],
    db: &mut [u8],
    db2: &mut [u8],
    w: usize,
    h: usize,
    r: usize,
) {
    for y in 0..h {
        let base = y * w;
        let (mut st, mut sb, mut sb2) = (0u32, 0u32, 0u32);
        for x in 0..(r + 1).min(w) {
            st += t[base + x] as u32;
            sb += b[base + x] as u32;
            sb2 += b2[base + x] as u32;
        }
        for x in 0..w {
            let lo = x.saturating_sub(r);
            let hi = (x + r + 1).min(w);
            let len = hi - lo;
            dt[base + x] = div_len(st, len);
            db[base + x] = div_len(sb, len);
            db2[base + x] = div_len(sb2, len);
            if x >= r {
                st -= t[base + x - r] as u32;
                sb -= b[base + x - r] as u32;
                sb2 -= b2[base + x - r] as u32;
            }
            if x + r + 1 < w {
                st += t[base + x + r + 1] as u32;
                sb += b[base + x + r + 1] as u32;
                sb2 += b2[base + x + r + 1] as u32;
            }
        }
    }
}

/// 三个通道一起做垂直方向的盒式模糊（半径 r）。
///
/// 按行推进、每列维护一个滑动窗口和：内存访问全部是顺序的，比按列遍历快得多。
#[allow(clippy::too_many_arguments)]
fn blur3_cols(
    t: &[u8],
    b: &[u8],
    b2: &[u8],
    dt: &mut [u8],
    db: &mut [u8],
    db2: &mut [u8],
    w: usize,
    h: usize,
    r: usize,
    sums: &mut [u32],
) {
    let (st, rest) = sums.split_at_mut(w);
    let (sb, sb2) = rest.split_at_mut(w);
    st.fill(0);
    sb.fill(0);
    sb2.fill(0);
    for y in 0..(r + 1).min(h) {
        let row = y * w;
        for x in 0..w {
            st[x] += t[row + x] as u32;
            sb[x] += b[row + x] as u32;
            sb2[x] += b2[row + x] as u32;
        }
    }
    for y in 0..h {
        let row = y * w;
        let lo = y.saturating_sub(r);
        let hi = (y + r + 1).min(h);
        let len = hi - lo;
        if len < INV.len() {
            let inv = INV[len];
            for x in 0..w {
                dt[row + x] = ((st[x] * inv) >> 16) as u8;
                db[row + x] = ((sb[x] * inv) >> 16) as u8;
                db2[row + x] = ((sb2[x] * inv) >> 16) as u8;
            }
        } else {
            let len = len as u32;
            for x in 0..w {
                dt[row + x] = (st[x] / len) as u8;
                db[row + x] = (sb[x] / len) as u8;
                db2[row + x] = (sb2[x] / len) as u8;
            }
        }
        if y >= r {
            let old = (y - r) * w;
            for x in 0..w {
                st[x] -= t[old + x] as u32;
                sb[x] -= b[old + x] as u32;
                sb2[x] -= b2[old + x] as u32;
            }
        }
        if y + r + 1 < h {
            let new = (y + r + 1) * w;
            for x in 0..w {
                st[x] += t[new + x] as u32;
                sb[x] += b[new + x] as u32;
                sb2[x] += b2[new + x] as u32;
            }
        }
    }
}

/// 把当前合成结果导出为 24 位 BMP（调试/验证用）。
pub fn dump_bmp(layer: &Layer, path: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let w = layer.w as usize;
    let h = layer.h as usize;
    let row = w * 3;
    let pad = (4 - row % 4) % 4;
    let image_size = (row + pad) * h;
    let file_size = 54 + image_size;

    let mut buf: Vec<u8> = Vec::with_capacity(file_size);
    buf.extend_from_slice(b"BM");
    buf.extend_from_slice(&(file_size as u32).to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&54u32.to_le_bytes());
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&(w as i32).to_le_bytes());
    buf.extend_from_slice(&(h as i32).to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&24u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&(image_size as u32).to_le_bytes());
    buf.extend_from_slice(&2835i32.to_le_bytes());
    buf.extend_from_slice(&2835i32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());

    let src = unsafe { std::slice::from_raw_parts(layer.out.bits as *const u8, w * h * 4) };
    for y in (0..h).rev() {
        for x in 0..w {
            let i = (y * w + x) * 4;
            buf.extend_from_slice(&[src[i], src[i + 1], src[i + 2]]);
        }
        for _ in 0..pad {
            buf.push(0);
        }
    }

    let mut f = std::fs::File::create(path)?;
    f.write_all(&buf)?;
    Ok(())
}

/// 截取整个屏幕并导出为 24 位 BMP（验证用）。
pub fn dump_screen_bmp(path: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use windows_sys::Win32::Graphics::Gdi::{BitBlt, SRCCOPY};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SM_CXSCREEN, SM_CYSCREEN, GetSystemMetrics};

    unsafe {
        let w = GetSystemMetrics(SM_CXSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYSCREEN).max(1);
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            ReleaseDC(null_mut(), screen);
            return Err(std::io::Error::other("创建截图位图失败"));
        }
        let old = SelectObject(dc, bmp);
        BitBlt(dc, 0, 0, w, h, screen, 0, 0, SRCCOPY);
        let src = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);

        let (wu, hu) = (w as usize, h as usize);
        let row = wu * 3;
        let pad = (4 - row % 4) % 4;
        let image_size = (row + pad) * hu;
        let file_size = 54 + image_size;
        let mut buf: Vec<u8> = Vec::with_capacity(file_size);
        buf.extend_from_slice(b"BM");
        buf.extend_from_slice(&(file_size as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&54u32.to_le_bytes());
        buf.extend_from_slice(&40u32.to_le_bytes());
        buf.extend_from_slice(&(wu as i32).to_le_bytes());
        buf.extend_from_slice(&(hu as i32).to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&24u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&(image_size as u32).to_le_bytes());
        buf.extend_from_slice(&2835i32.to_le_bytes());
        buf.extend_from_slice(&2835i32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        for y in (0..hu).rev() {
            for x in 0..wu {
                let i = (y * wu + x) * 4;
                buf.extend_from_slice(&[src[i], src[i + 1], src[i + 2]]);
            }
            for _ in 0..pad {
                buf.push(0);
            }
        }

        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);

        let mut f = std::fs::File::create(path)?;
        f.write_all(&buf)?;
        Ok(())
    }
}

pub fn screen_dpi() -> i32 {
    // 96 DPI 为基准；高分屏按实际值放大字号
    unsafe {
        let dc = GetDC(null_mut());
        if dc.is_null() {
            return 96;
        }
        let dpi = windows_sys::Win32::Graphics::Gdi::GetDeviceCaps(dc, 90); // LOGPIXELSY
        ReleaseDC(null_mut(), dc);
        if dpi <= 0 { 96 } else { dpi }
    }
}

/// 面板上的一个可点击区域（面板窗口的客户区坐标）。
#[derive(Debug, Clone)]
pub struct Hit {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub action: Action,
}

impl Hit {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// 一帧的布局结果。
#[derive(Default)]
pub struct Layout {
    pub hits: Vec<Hit>,
    /// 进程区矩形（x, y, w, h），滚轮在这里翻页。
    pub proc_area: Option<(i32, i32, i32, i32)>,
}

/// 无极波形：逐像素列填充，列与列之间不留缝，高度精确到 1 像素。
///
/// 最右列是最新采样，向左每 `w / WAVE_COLUMNS` 像素退一个采样，相邻采样之间线性插值，
/// 所以轮廓是连续起伏的曲线，不再是"一格一格"的方块。
/// `thresholds` 为 false 时不画 40% / 70% 刻度（三档自适应量程的速度波形不需要）。
#[allow(clippy::too_many_arguments)]
fn draw_wave(
    layer: &Layer,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    series: &[f32],
    peak: f32,
    thresholds: bool,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    draw_track(layer, x, y, w, h);
    if series.is_empty() || peak <= 0.0 {
        return;
    }
    let bottom = y + h;
    for px in x..x + w {
        let Some(ratio) = wave_ratio_at(series, peak, (x + w - 1 - px) as f32, w) else {
            continue;
        };
        let fill = (h as f32 * ratio).round() as i32;
        if fill <= 0 {
            continue;
        }
        let top = (bottom - fill).max(y);
        layer.rect_bar(px, top, 1, bottom - top, 235);
        // 顶边再提亮一像素：轮廓线清晰，数值变化一眼可辨。
        layer.rect_bar(px, top, 1, 1, 255);
    }
    if thresholds {
        draw_thresholds(layer, x, y, w, h, false);
    }
}

/// 某个像素列对应的波形占比（0~1）。
///
/// `dist_from_right` 是该列到最右列的像素距离：0 = 最新采样，数值越大越旧。
/// 返回 `None` 表示这一列已经早于最早的采样（没有数据可画）。
fn wave_ratio_at(series: &[f32], peak: f32, dist_from_right: f32, w: i32) -> Option<f32> {
    let n = series.len();
    if n == 0 || peak <= 0.0 {
        return None;
    }
    let step = (w as f32 / WAVE_COLUMNS as f32).max(1.0);
    let pos = n as f32 - 1.0 - dist_from_right / step;
    if pos < 0.0 {
        return None;
    }
    let i0 = (pos.floor() as usize).min(n - 1);
    let i1 = (i0 + 1).min(n - 1);
    let frac = pos - pos.floor();
    let v = series[i0] * (1.0 - frac) + series[i1] * frac;
    Some((v / peak).clamp(0.0, 1.0))
}

/// 波形背景：只保留一条中性基线和很淡的参考线，不使用整块彩色底。
fn draw_track(layer: &Layer, x: i32, y: i32, w: i32, h: i32) {
    layer.rect_bar(x, y + h - 1, w, 1, 46);
    if h > 18 {
        layer.rect_bar(x, y + h / 2, w, 1, 14);
    }
}

/// 40% / 70% 阈值刻度（速度类按峰值归一化，百分比类同样适用）。
fn draw_thresholds(layer: &Layer, x: i32, y: i32, w: i32, h: i32, dual: bool) {
    if h < 18 {
        return;
    }
    // 双通道时上下半区各自按 0~100% 归一化，阈值也要分别画在各自半区。
    let half = h / 2;
    let bands: [(i32, i32); 2] = if dual {
        [(y, half), (y + h - half, half)]
    } else {
        [(y, h), (y, 0)]
    };
    for (by, bh) in bands {
        if bh < 10 {
            continue;
        }
        for pct in [0.4f32, 0.7] {
            let yy = by + bh - 1 - (bh as f32 * pct).round() as i32;
            for tx in (x..x + w).step_by(6) {
                layer.rect_bar(tx, yy, 2, 1, 52);
            }
        }
    }
    if dual {
        // 顶部淡线 + 中点基线：上行在上半区向下，下行在下半区向上。
        layer.rect_bar(x, y, w, 1, 26);
        let mid = y + h / 2;
        for tx in (x..x + w).step_by(8) {
            layer.rect_bar(tx, mid, 3, 1, 60);
        }
    }
}

/// 区块标题对应的小图标类型。
fn icon_kind(label: &str) -> Option<&'static str> {
    match label {
        "CPU" => Some("CPU"),
        "内存" => Some("内存"),
        "GPU" => Some("GPU"),
        "磁盘" => Some("磁盘"),
        "网络" => Some("网络"),
        _ => None,
    }
}

/// 用方块拼出来的小图标（画在能量条通道里，和进度条同色）。
fn draw_icon(layer: &Layer, kind: &str, x: i32, y: i32, s: i32) {
    let u = |v: f32| ((v * s as f32).round() as i32).max(1);
    match kind {
        "CPU" => {
            // 芯片：中间的方块 + 四周引脚
            layer.rect_bar(x + u(0.28), y + u(0.28), u(0.44), u(0.44), 235);
            for i in 0..3 {
                let p = u(0.28) + i * u(0.16);
                layer.rect_bar(x, y + p, u(0.22), u(0.07), 200);
                layer.rect_bar(x + s - u(0.22), y + p, u(0.22), u(0.07), 200);
                layer.rect_bar(x + p, y, u(0.07), u(0.22), 200);
                layer.rect_bar(x + p, y + s - u(0.22), u(0.07), u(0.22), 200);
            }
        }
        "内存" => {
            // 内存条：三条横杠
            for i in 0..3 {
                layer.rect_bar(x, y + u(0.14) + i * u(0.28), s, u(0.18), 235);
            }
        }
        "GPU" => {
            // 显卡：外框 + 风扇
            layer.rect_bar(x, y + u(0.2), s, u(0.6), 110);
            layer.rect_bar(x + u(0.12), y + u(0.3), u(0.34), u(0.4), 235);
            layer.rect_bar(x + u(0.56), y + u(0.3), u(0.3), u(0.4), 200);
        }
        "磁盘" => {
            // 硬盘：上下两层 + 指示灯
            layer.rect_bar(x, y + u(0.14), s, u(0.3), 235);
            layer.rect_bar(x, y + u(0.56), s, u(0.3), 235);
            layer.rect_bar(x + u(0.68), y + u(0.63), u(0.16), u(0.14), 255);
        }
        "网络" => {
            // 上下行箭头
            layer.rect_bar(x + u(0.12), y + u(0.1), u(0.26), u(0.6), 235);
            layer.rect_bar(x + u(0.04), y + u(0.7), u(0.42), u(0.16), 235);
            layer.rect_bar(x + u(0.62), y + u(0.3), u(0.26), u(0.6), 200);
            layer.rect_bar(x + u(0.54), y + u(0.14), u(0.42), u(0.16), 200);
        }
        _ => {}
    }
}

/// 双通道无极波形：下行 / 读 自底向上（实心），上行 / 写 自顶向下（半透明 + 亮边）。
/// 两条波共用同一个量程上限，占满同一个通道宽度；轮廓同样逐像素插值，没有格子感。
#[allow(clippy::too_many_arguments)]
fn draw_wave_dual(
    layer: &Layer,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    down: &[f32],
    up: &[f32],
    peak: f32,
    thresholds: bool,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    draw_track(layer, x, y, w, h);
    if peak <= 0.0 {
        return;
    }

    // 上下行各占一半高度：下行从底部基线向上，上行从顶部基线向下。
    // 这样两条波不再重叠，实心 / 半透明的方向差异一眼可辨。
    let half_h = (h / 2).max(4);
    let down_y = y + h - half_h;
    let up_y = y;
    let bottom = y + h;

    for px in x..x + w {
        let dist = (x + w - 1 - px) as f32;
        // 下行 / 读：自底向上（下半区，实心）
        if let Some(ratio) = wave_ratio_at(down, peak, dist, w) {
            let fill = (half_h as f32 * ratio).round() as i32;
            if fill > 0 {
                let top = (bottom - fill).max(down_y);
                layer.rect_bar(px, top, 1, bottom - top, 235);
                layer.rect_bar(px, top, 1, 1, 255);
            }
        }
        // 上行 / 写：自顶向下（上半区，半透明填充 + 亮边）
        if let Some(ratio) = wave_ratio_at(up, peak, dist, w) {
            let fill = (half_h as f32 * ratio).round() as i32;
            if fill > 0 {
                let end = (up_y + fill).min(up_y + half_h);
                layer.rect_bar2(px, up_y, 1, end - up_y, 120);
                layer.rect_bar2(px, end - 1, 1, 1, 235);
            }
        }
    }
    // 中间分隔线就是两条波各自的基线；顶部再补一条淡线提示上行方向。
    layer.rect_bar(x, y + half_h, w, 1, 40);
    if thresholds {
        draw_thresholds(layer, x, y, w, h, true);
    }
}

/// 画一屏面板内容：自动字号、标签/数值左右对齐、绿色能量条、实体波形、顶部按钮、
/// 贴屏幕外缘的竖向波形小窗。返回本帧的可点击区域与进程区矩形。
#[allow(clippy::too_many_arguments)]
pub fn draw_panel(
    layer: &mut Layer,
    lines: &[Line],
    opacity: f32,
    bg_alpha: f32,
    text_rgb: (u8, u8, u8),
    bar_rgb: (u8, u8, u8),
    base_pt: f32,
    auto_fit: bool,
    outer_right: bool,
) -> Layout {
    let scale = (layer.w as f32 / 384.0).clamp(0.6, 3.0);
    let mut pt = base_pt * scale;
    let margin = (layer.w as f32 * 0.05).round().max(8.0) as i32;
    let side_w = SIDE_W;
    // 小窗贴在屏幕外缘（面板在右侧就贴右边，在左侧就贴左边）
    let side_x = if outer_right { layer.w - side_w } else { 0 };
    let text_x = if outer_right { margin } else { side_w + 8 };
    let text_w = layer.w - text_x - margin;

    let mut fonts = Fonts::new(pt, layer.dpi());
    let mut height = measure_height(&fonts, lines);
    if auto_fit {
        let limit = layer.h - margin * 2;
        // 行数没变时直接复用上一次拟合出来的字号：否则每帧都要重建几十次字体。
        if layer.fit_lines == lines.len() && layer.fit_pt > 0.0 && layer.fit_pt < pt {
            pt = layer.fit_pt;
            fonts = Fonts::new(pt, layer.dpi());
            height = measure_height(&fonts, lines);
        }
        if height > limit {
            while height > limit && pt > 6.0 {
                pt -= 0.5;
                fonts = Fonts::new(pt, layer.dpi());
                height = measure_height(&fonts, lines);
            }
            layer.fit_pt = pt;
            layer.fit_lines = lines.len();
        }
    }

    layer.clear();
    let mut hits: Vec<Hit> = Vec::new();
    let mut pending_widget: Option<(SideWidget, i32)> = None;
    let mut side_visible = false;
    let mut proc_area: Option<(i32, i32, i32, i32)> = None;
    let mut y = margin;
    for line in lines {
        // 每个区块之间留一段呼吸空间，形成自然的分组卡片节奏。
        if line.kind == LineKind::Section && y > margin + 1 {
            y += (fonts.line_height as f32 * 0.55).round().max(4.0) as i32;
        }
        // 区块小窗：从区块标题开始，到下一个区块标题（或内容结束）为止；
        // 没有数据的小窗（磁盘/网络空闲）整块不画，文字区也恢复整行宽度
        if line.kind == LineKind::Section {
            if let Some((pw, py)) = pending_widget.take() {
                if pw.visible {
                    draw_side_widget(layer, side_x, py, side_w, y - py - 2, &pw, &fonts);
                }
            }
            side_visible = line.widget.as_ref().map(|w| w.visible).unwrap_or(false);
            pending_widget = line.widget.clone().map(|w| (w, y));
        }

        let start_y = y;
        // 有小窗的区块，文字区要让出小窗那一列。
        // 面板在左侧时 text_x 已经把整列让出去了，不能再减一次，否则右侧白白空出一截。
        let margin = text_x;
        let avail_w = if side_visible && outer_right {
            text_w - side_w - 8
        } else {
            text_w
        };

        match line.kind {
            LineKind::Title => {
                layer.select_font(fonts.title);
                let lh = fonts.title_height;
                layer.text(&line.label, margin, y, avail_w, lh, 255, Align::Left);
                y += lh;
                layer.rect(margin, y + 2, avail_w, 1, 90);
                y += 6;
            }
            LineKind::Buttons => {
                layer.select_font(fonts.normal);
                let bh = fonts.line_height + 8;
                let gap = 6;
                let bw = (avail_w - gap * 3) / 4;
                let buttons: [(&str, Action); 4] = [
                    ("关机", Action::Shutdown),
                    ("睡眠", Action::Sleep),
                    ("关屏", Action::MonitorOff),
                    ("清理", Action::Cleanup),
                ];
                for (i, (label, action)) in buttons.iter().enumerate() {
                    let bx = margin + (bw + gap) * i as i32;
                    // 扁平卡片 + 顶部高光线，比原来的全描边更轻、更有层次。
                    layer.rect(bx, y, bw, bh, 26);
                    layer.rect(bx, y, bw, 1, 96);
                    layer.rect(bx, y + bh - 1, bw, 1, 42);
                    layer.rect(bx, y, 1, bh, 52);
                    layer.rect(bx + bw - 1, y, 1, bh, 52);
                    layer.rect_bar(bx + 8, y + 1, bw - 16, 1, 120);
                    layer.text(label, bx, y + 1, bw, bh, 235, Align::Center);
                    hits.push(Hit {
                        x: bx,
                        y,
                        w: bw,
                        h: bh,
                        action: action.clone(),
                    });
                }
                y += bh + 7;
            }
            LineKind::Buttons2 => {
                layer.select_font(fonts.normal);
                let bh = fonts.line_height + 8;
                let gap = 6;
                let bw = (avail_w - gap * 3) / 4;
                // 第一列（"关机"正下方）是整机冻结 / 解冻按钮
                let bx = margin;
                let label = if line.label.is_empty() {
                    "冻结"
                } else {
                    line.label.as_str()
                };
                layer.rect(bx, y, bw, bh, 26);
                layer.rect(bx, y, bw, 1, 96);
                layer.rect(bx, y + bh - 1, bw, 1, 42);
                layer.rect(bx, y, 1, bh, 52);
                layer.rect(bx + bw - 1, y, 1, bh, 52);
                layer.rect_bar(bx + 8, y + 1, bw - 16, 1, 120);
                layer.text(label, bx, y + 1, bw, bh, 235, Align::Center);
                if let Some(action) = &line.action {
                    hits.push(Hit {
                        x: bx,
                        y,
                        w: bw,
                        h: bh,
                        action: action.clone(),
                    });
                }
                y += bh + 7;
            }
            LineKind::Clock => {
                let date_h = fonts.small_height;
                layer.select_font(fonts.small);
                layer.text(&line.label, margin, y, avail_w, date_h, 150, Align::Left);
                y += date_h - 2;
                layer.select_font(fonts.clock);
                let lh = fonts.clock_height;
                layer.text(&line.value, margin, y, avail_w, lh, 255, Align::Left);
                // 时间下方一道渐隐式分隔线（用分段矩形模拟）。
                let ly = y + lh - 2;
                let segs = 14;
                for i in 0..segs {
                    let sw = avail_w / segs;
                    let gray = (110 - i * 7).max(18) as u8;
                    layer.rect(margin + i * sw, ly, sw.saturating_sub(2), 1, gray);
                }
                y += lh + 4;
            }
            LineKind::Section => {
                layer.select_font(fonts.section);
                let lh = fonts.small_height + 3;
                // 左侧亮条 + 上下两段光晕（能量通道），让每个区块有"标题铭牌"的质感。
                let bar_w = 3;
                layer.rect_bar(margin, y + 1, bar_w, lh - 2, 90);
                layer.rect_bar(margin, y + 3, bar_w, (lh - 6).max(2), 255);
                let icon = icon_kind(&line.label);
                let icon_size = (lh as f32 * 1.30).round().max(14.0) as i32;
                let mut text_x = margin + bar_w + 7;
                if let Some(kind) = icon {
                    draw_icon(layer, kind, text_x, y + (lh - icon_size) / 2, icon_size);
                    text_x += icon_size + 5;
                }
                let half_w = (avail_w - (text_x - margin)) / 2;
                // 长标题（如"进程占用（…）"）直接占满整行，不再被省略。
                let long_title = line.label.chars().count() > 13;
                let (title_w, line_x) = if long_title {
                    (avail_w - (text_x - margin), margin + avail_w)
                } else {
                    (half_w, text_x + half_w + 8)
                };
                layer.text(&line.label, text_x, y, title_w, lh, 235, Align::Left);
                let line_w = margin + avail_w - line_x;
                if line_w > 10 {
                    layer.rect(line_x, y + lh / 2, line_w, 1, 58);
                    layer.rect(line_x, y + lh / 2, (line_w as f32 * 0.25) as i32, 1, 110);
                }
                y += lh + 1;
            }
            LineKind::Kv => {
                layer.select_font(fonts.normal);
                let lh = fonts.line_height;
                let ratio = if line.wide { 0.78 } else { 0.55 };
                let value_w = ((avail_w as f32) * ratio).round().max(40.0) as i32;
                layer.text(&line.label, margin, y, avail_w - value_w - 6, lh, 150, Align::Left);
                layer.text(
                    &line.value,
                    margin + avail_w - value_w,
                    y,
                    value_w,
                    lh,
                    255,
                    Align::Right,
                );
                y += lh;
                // 带动作的键值行（权限 / 电源计划）整行可点：命中区与绘制行严格一致。
                if let Some(action) = &line.action {
                    hits.push(Hit {
                        x: margin,
                        y: start_y,
                        w: avail_w,
                        h: lh,
                        action: action.clone(),
                    });
                }
            }
            LineKind::Bar => {
                layer.select_font(fonts.normal);
                let lh = fonts.line_height;
                let pct_w = ((avail_w as f32) * 0.22).round().max(34.0) as i32;
                let label_w = ((avail_w as f32) * 0.30).round().max(40.0) as i32;
                let bar_x = margin + label_w;
                let bar_w = avail_w - label_w - pct_w - 6;
                layer.text(&line.label, margin, y, label_w - 4, lh, 150, Align::Left);
                let bar_y = y + lh / 2 - 2;
                let bar_h = (lh as f32 * 0.42).round().max(3.0) as i32;
                layer.rect_bar(bar_x, bar_y, bar_w, bar_h, 40);
                let fill = (bar_w as f32 * line.ratio.clamp(0.0, 1.0)).round() as i32;
                layer.rect_bar(bar_x, bar_y, fill, bar_h, 235);
                layer.zone_bar(
                    bar_x,
                    bar_y,
                    bar_w,
                    bar_h,
                    line.ratio,
                    line.level.code(),
                );
                // 40% / 70% 刻度：让黄绿红区间在任何进度条上都能对齐。
                for pct in [0.4f32, 0.7] {
                    let tx = bar_x + (bar_w as f32 * pct).round() as i32;
                    layer.rect(tx, bar_y - 1, 1, bar_h + 2, 80);
                }
                layer.text(
                    &line.value,
                    margin + avail_w - pct_w,
                    y,
                    pct_w,
                    lh,
                    255,
                    Align::Right,
                );
                y += lh;
            }
            LineKind::Wave => {
                // 波形区常驻：空闲时也照画（刻度与档位都在）。原来"最近没流量就不画"，
                // 流量一断一续就整块消失 / 出现，看起来就是一闪一闪。
                {
                    let h = fonts.wave_height;
                    layer.select_font(fonts.small);
                    let label_w = ((avail_w as f32) * 0.34).round().max(48.0) as i32;
                    layer.text(&line.label, margin, y, label_w - 4, h, 160, Align::Left);
                    let wave_x = margin + label_w;
                    let wave_w = avail_w - label_w;
                    layer.zone_wave(
                        wave_x,
                        y,
                        wave_w,
                        h,
                        line.wave_level.code(),
                        line.wave_level2.code(),
                    );
                    if line.series2.is_empty() {
                        draw_wave(
                            layer,
                            margin + label_w,
                            y,
                            avail_w - label_w,
                            h,
                            &line.series,
                            line.peak,
                            !line.speed,
                        );
                    } else {
                        draw_wave_dual(
                            layer,
                            margin + label_w,
                            y,
                            avail_w - label_w,
                            h,
                            &line.series,
                            &line.series2,
                            line.peak,
                            !line.speed,
                        );
                    }
                    y += h;
                }
            }
            LineKind::Disk => {
                layer.select_font(fonts.normal);
                let lh = fonts.line_height;
                let label_w = ((avail_w as f32) * 0.14).round().max(30.0) as i32;
                let value_w = ((avail_w as f32) * 0.46).round().max(90.0) as i32;
                let bar_x = margin + label_w;
                let bar_w = avail_w - label_w - value_w - 6;
                layer.text(&line.label, margin, y, label_w - 4, lh, 225, Align::Left);
                let bar_y = y + lh / 2 - 2;
                let bar_h = (lh as f32 * 0.42).round().max(3.0) as i32;
                layer.rect_bar(bar_x, bar_y, bar_w, bar_h, 40);
                let fill = (bar_w as f32 * line.ratio.clamp(0.0, 1.0)).round() as i32;
                layer.rect_bar(bar_x, bar_y, fill, bar_h, 235);
                layer.zone_bar(
                    bar_x,
                    bar_y,
                    bar_w,
                    bar_h,
                    line.ratio,
                    line.level.code(),
                );
                // 40% / 70% 刻度：让黄绿红区间在任何进度条上都能对齐。
                for pct in [0.4f32, 0.7] {
                    let tx = bar_x + (bar_w as f32 * pct).round() as i32;
                    layer.rect(tx, bar_y - 1, 1, bar_h + 2, 80);
                }
                layer.text(
                    &line.value,
                    margin + avail_w - value_w,
                    y,
                    value_w,
                    lh,
                    255,
                    Align::Right,
                );
                y += lh;

                layer.select_font(fonts.small);
                layer.text(&line.aux, margin, y, avail_w, fonts.small_height, 160, Align::Left);
                y += fonts.small_height;

                // 磁盘空闲（最近约 2 秒没有读写）时整块波形不画：没有读写就不占位
                let has_io = line.series.iter().rev().take(6).any(|v| *v > 0.0)
                    || line.series2.iter().rev().take(6).any(|v| *v > 0.0);
                if has_io {
                    layer.zone_wave(
                        margin,
                        y,
                        avail_w,
                        fonts.wave_height,
                        line.wave_level.code(),
                        line.wave_level2.code(),
                    );
                    if line.series2.is_empty() {
                        draw_wave(
                            layer,
                            margin,
                            y,
                            avail_w,
                            fonts.wave_height,
                            &line.series,
                            line.peak,
                            !line.speed,
                        );
                    } else {
                        draw_wave_dual(
                            layer,
                            margin,
                            y,
                            avail_w,
                            fonts.wave_height,
                            &line.series,
                            &line.series2,
                            line.peak,
                            !line.speed,
                        );
                    }
                    y += fonts.wave_height;
                }

                if let Some(action) = &line.action {
                    hits.push(Hit {
                        x: margin,
                        y: start_y,
                        w: avail_w,
                        h: y - start_y,
                        action: action.clone(),
                    });
                }
            }
            LineKind::Channel => {
                layer.select_font(fonts.normal);
                let lh = fonts.line_height;
                // 名称独占一行，速率单独占一行并用最高亮度：这一块里最该被看见的就是速率。
                layer.text(&line.label, margin, y, avail_w, lh, 225, Align::Left);
                y += lh;
                layer.text(&line.value, margin, y, avail_w, lh, 255, Align::Left);
                y += lh;
                layer.select_font(fonts.small);
                layer.text(&line.aux, margin, y, avail_w, fonts.small_height, 145, Align::Left);
                y += fonts.small_height;
                // 波形区常驻（空闲时也画），避免流量一断一续时整块闪。
                {
                    let wh = fonts.wave_height;
                    layer.zone_wave(
                        margin,
                        y,
                        avail_w,
                        wh,
                        line.wave_level.code(),
                        line.wave_level2.code(),
                    );
                    draw_wave_dual(
                        layer,
                        margin,
                        y,
                        avail_w,
                        wh,
                        &line.series,
                        &line.series2,
                        line.peak,
                        !line.speed,
                    );
                    y += wh;
                }
            }
            LineKind::Proc => {
                layer.select_font(fonts.small);
                let kill_label = "强制关闭";
                let frozen = matches!(
                    &line.freeze,
                    Some(Action::ToggleFreezeProc { pid, .. }) if crate::panel::freeze::is_frozen(*pid)
                );
                let freeze_label = if frozen { "解冻" } else { "冻结" };
                // 右侧两个按钮：冻结/解冻 + 强制关闭（宽度按文字实测，窄面板也不挤字）
                let btn_w = (layer.text_width(kill_label) + 12)
                    .min((avail_w as f32 * 0.30) as i32)
                    .max(36);
                let btn_x = margin + avail_w - btn_w;
                let freeze_w = (layer
                    .text_width("解冻")
                    .max(layer.text_width("冻结"))
                    + 12)
                    .min((avail_w as f32 * 0.20) as i32)
                    .max(32);
                let freeze_x = (btn_x - freeze_w - 4).max(margin);
                layer.select_font(fonts.normal);
                let lh = fonts.line_height;
                let value_right = (freeze_x - 6).max(margin);
                let value_span = (value_right - margin).max(40);
                let value_w = ((value_span as f32) * 0.42).round().max(48.0) as i32;
                let value_x = value_right - value_w;
                let name_w = (value_x - margin - 4).max(20);
                // 极淡的隔行底纹：必须先画，否则会盖住下面的文字。
                let row_index = (start_y / lh).max(0);
                if row_index % 2 == 0 {
                    layer.rect(margin - 3, y + 1, avail_w + 6, lh - 2, 10);
                }
                // 分类标签 [CPU+内存] 用弱色，进程名保持高亮，形成两级文字层次。
                if let Some(close) = line.label.find(']') {
                    let tag = &line.label[..=close];
                    let name = &line.label[close + 1..];
                    let tag_w = layer.text_width(tag).min(name_w / 2);
                    layer.text(tag, margin, y, tag_w + 2, lh, 115, Align::Left);
                    layer.text(
                        name,
                        margin + tag_w + 4,
                        y,
                        (name_w - tag_w - 4).max(20),
                        lh,
                        235,
                        Align::Left,
                    );
                } else {
                    layer.text(&line.label, margin, y, name_w, lh, 215, Align::Left);
                }
                layer.text(&line.value, value_x, y, value_w, lh, 255, Align::Right);
                if let Some(freeze) = &line.freeze {
                    // 冻结按钮：蓝/绿色系，与红色强制关闭区分
                    let by = y + 1;
                    let bh = lh - 2;
                    layer.rect(freeze_x, by, freeze_w, bh, 26);
                    layer.rect(freeze_x, by, freeze_w, 1, 96);
                    layer.rect(freeze_x, by + bh - 1, freeze_w, 1, 42);
                    layer.rect(freeze_x + freeze_w - 1, by, 1, bh, 52);
                    if frozen {
                        layer.rect_bar(freeze_x, by, 2, bh, 230);
                        layer.zone_bar(freeze_x, by, 2, bh, 1.0, 1);
                    } else {
                        layer.rect_bar(freeze_x, by, 2, bh, 180);
                    }
                    layer.select_font(fonts.small);
                    layer.text(
                        freeze_label,
                        freeze_x + 3,
                        y,
                        freeze_w - 6,
                        lh,
                        225,
                        Align::Center,
                    );
                    hits.push(Hit {
                        x: freeze_x,
                        y: start_y,
                        w: freeze_w,
                        h: lh,
                        action: freeze.clone(),
                    });
                }
                if let Some(kill) = &line.kill {
                    // 扁平卡片 + 左侧红色危险条：一眼能看出这个按钮会结束进程。
                    let by = y + 1;
                    let bh = lh - 2;
                    layer.rect(btn_x, by, btn_w, bh, 26);
                    layer.rect(btn_x, by, btn_w, 1, 96);
                    layer.rect(btn_x, by + bh - 1, btn_w, 1, 42);
                    layer.rect(btn_x + btn_w - 1, by, 1, bh, 52);
                    layer.rect_bar(btn_x, by, 2, bh, 255);
                    layer.zone_bar(btn_x, by, 2, bh, 1.0, 3);
                    layer.select_font(fonts.small);
                    layer.text(kill_label, btn_x + 3, y, btn_w - 6, lh, 225, Align::Center);
                    // 强制关闭的命中区必须排在整行之前，否则会被整行的双击区盖住。
                    hits.push(Hit {
                        x: btn_x,
                        y: start_y,
                        w: btn_w,
                        h: lh,
                        action: kill.clone(),
                    });
                }
                if let Some(action) = &line.action {
                    hits.push(Hit {
                        x: margin,
                        y: start_y,
                        w: avail_w,
                        h: lh,
                        action: action.clone(),
                    });
                }
                proc_area = Some(match proc_area {
                    Some((x0, y0, w0, h0)) => (
                        x0.min(margin),
                        y0.min(start_y),
                        w0.max(avail_w),
                        (start_y + lh).max(y0 + h0) - y0.min(start_y),
                    ),
                    None => (margin, start_y, avail_w, lh),
                });
                y += lh;
            }
            LineKind::Note => {
                layer.select_font(fonts.small);
                let lh = fonts.small_height;
                layer.text(&line.label, margin, y, avail_w, lh, 120, Align::Left);
                y += lh;
            }
            LineKind::Spacer => y += (fonts.line_height as f32 * 0.5) as i32,
        }
        if y > layer.h - margin {
            break;
        }
    }

    if let Some((pw, py)) = pending_widget.take() {
        if pw.visible {
            draw_side_widget(layer, side_x, py, side_w, y - py - 2, &pw, &fonts);
        }
    }

    layer.present(opacity, bg_alpha, text_rgb, bar_rgb, BAR2_RGB, GLOW);
    Layout { hits, proc_area }
}

/// 面板内侧的窄条：每格 = 标题 + 占用最高的程序 + 数值 + 自底向上的竖向波形。
pub fn draw_strip(
    layer: &mut Layer,
    cells: &[StripCell],
    opacity: f32,
    text_rgb: (u8, u8, u8),
    bar_rgb: (u8, u8, u8),
) {
    let n = cells.len().max(1) as i32;
    let cell_h = layer.h / n;
    let fonts = Fonts::new(8.5, layer.dpi());
    layer.clear();
    for (i, cell) in cells.iter().enumerate() {
        let y = i as i32 * cell_h + 3;
        let h = cell_h - 6;
        let x = 2;
        let w = layer.w - 4;
        if w <= 4 || h <= 8 {
            continue;
        }
        layer.rect_bar(x, y, w, h, 18);
        // 左侧 2px 状态条：整格的负载等级一眼可见。
        layer.rect_bar(x, y + 4, 2, h - 8, 220);
        layer.zone_wave(x, y + 4, 2, h - 8, cell.level.code(), cell.level2.code());
        if cell.active {
            // 注意 / 危险：中性细描边，不再整块高亮。
            layer.rect(x, y, w, 1, 110);
            layer.rect(x, y + h - 1, w, 1, 110);
        }

        let lh = fonts.small_height;
        let mut cy = y + 3;
        layer.select_font(fonts.section);
        layer.text(&cell.title, x + 6, cy, w - 16, lh + 2, 235, Align::Left);
        // 右上角等级点：下行颜色为主，网速/磁盘在第二格补上上行颜色。
        let dot = 3;
        let dy = cy + (lh + 2 - dot) / 2;
        layer.rect_bar(x + w - 7, dy, dot, dot, 235);
        layer.zone_bar_dual(
            x + w - 7,
            dy,
            dot,
            dot,
            1.0,
            cell.level.code(),
            cell.level2.code(),
        );
        cy += lh + 2;
        layer.select_font(fonts.small);
        layer.text(&cell.proc_name, x + 6, cy, w - 8, lh, 175, Align::Left);
        cy += lh;
        layer.select_font(fonts.small);
        // 数值可能包含两行（↓下行 / ↑上行、R读 / W写）。
        for value_line in cell.value.lines().take(2) {
            if cy + lh > y + h - 4 {
                break;
            }
            layer.text(value_line, x + 6, cy, w - 8, lh, 225, Align::Left);
            cy += lh;
        }
        // 异常（工作状态）时才把详细信息展开
        if let Some(detail) = &cell.detail {
            for l in detail.lines() {
                if cy + lh > y + h - 4 {
                    break;
                }
                layer.text(l, x + 2, cy, w - 4, lh, 235, Align::Left);
                cy += lh;
            }
        }

        let wave_h = y + h - cy - 2;
        if wave_h > 4 {
            layer.zone_wave(
                x + 2,
                cy,
                w - 4,
                wave_h,
                cell.level.code(),
                cell.level2.code(),
            );
            if cell.active {
                // 异常高亮边框保持配置色，不跟着波形一起变色
                layer.zone_clear(x, y, w, 1);
                layer.zone_clear(x, y + h - 1, w, 1);
                layer.zone_clear(x, y, 1, h);
                layer.zone_clear(x + w - 1, y, 1, h);
            }
            match &cell.series2 {
                Some(up) => draw_wave_dual(
                    layer,
                    x + 2,
                    cy,
                    w - 4,
                    wave_h,
                    &cell.series,
                    up,
                    cell.peak,
                    !cell.speed,
                ),
                None => draw_wave(
                    layer,
                    x + 2,
                    cy,
                    w - 4,
                    wave_h,
                    &cell.series,
                    cell.peak,
                    !cell.speed,
                ),
            }
            // 波形上限（历史最大速度）写在波形里面
            if !cell.peak_text.is_empty() && wave_h > lh {
                layer.text(
                    &cell.peak_text,
                    x + 5,
                    cy + 1,
                    w - 10,
                    lh,
                    165,
                    Align::Right,
                );
            }
        }
    }
    layer.present(opacity, 0.0, text_rgb, bar_rgb, BAR2_RGB, GLOW);
}

/// 右侧竖向波形小窗：标题 + 工作状态详情 + 单独标出的程序 + 自底向上的方块波形。
fn draw_side_widget(
    layer: &Layer,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    widget: &SideWidget,
    fonts: &Fonts,
) {
    if w <= 6 || h <= 10 {
        return;
    }
    layer.rect_bar(x, y, w, h, 16);
    if widget.active {
        layer.rect_bar(x, y, w, 1, 210);
        layer.rect_bar(x, y + h - 1, w, 1, 210);
        layer.rect_bar(x, y, 1, h, 210);
        layer.rect_bar(x + w - 1, y, 1, h, 210);
    }

    let lh = fonts.small_height;
    let mut cy = y + 2;
    layer.select_font(fonts.small);
    layer.text(&widget.title, x + 3, cy, w - 6, lh, 150, Align::Left);
    cy += lh;

    if widget.active && !widget.detail.is_empty() {
        for l in widget.detail.lines() {
            if cy + lh > y + h {
                break;
            }
            layer.text(l, x + 3, cy, w - 6, lh, 255, Align::Left);
            cy += lh;
        }
    }
    if let Some(name) = &widget.proc_name {
        if cy + lh <= y + h {
            layer.text(name, x + 3, cy, w - 6, lh, 200, Align::Left);
            cy += lh;
        }
        if let Some(v) = &widget.proc_value {
            if cy + lh <= y + h {
                layer.text(v, x + 3, cy, w - 6, lh, 255, Align::Left);
                cy += lh;
            }
        }
    }

    let wave_h = y + h - cy - 2;
    if wave_h > 4 {
        draw_wave(
            layer,
            x + 2,
            cy,
            w - 4,
            wave_h,
            &widget.series,
            widget.peak,
            true,
        );
    }
}

fn measure_height(fonts: &Fonts, lines: &[Line]) -> i32 {
    let mut y = 0;
    for line in lines {
        y += match line.kind {
            LineKind::Title => fonts.title_height + 6,
            LineKind::Buttons | LineKind::Buttons2 => fonts.line_height + 8 + 7,
            LineKind::Clock => fonts.clock_height + fonts.small_height + 2,
            LineKind::Section => fonts.small_height + 4,
            LineKind::Note => fonts.small_height,
            LineKind::Kv | LineKind::Bar | LineKind::Proc => fonts.line_height,
            LineKind::Wave => fonts.wave_height,
            LineKind::Channel => {
                // 名称 + 速率两行，再加辅助说明与常驻波形
                fonts.line_height * 2 + fonts.small_height + fonts.wave_height
            }
            LineKind::Disk => {
                let has_io = line.series.iter().rev().take(6).any(|v| *v > 0.0)
                    || line.series2.iter().rev().take(6).any(|v| *v > 0.0);
                fonts.line_height
                    + fonts.small_height
                    + if has_io { fonts.wave_height } else { 0 }
            }
            LineKind::Spacer => (fonts.line_height as f32 * 0.5) as i32,
        };
        if line.kind == LineKind::Section && y > 0 {
            y += (fonts.line_height as f32 * 0.55).round().max(4.0) as i32;
        }
    }
    y
}

