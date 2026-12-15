//! 桌面车间：把系统卡顿画成一条流水线。
//!
//! 任务是一箱箱货，从港口（网络）进来，经传送带（磁盘）、货架（内存），
//! 由工人（CPU）加工，最后交给画师（GPU）。哪一环堵了，货就堆在哪一环，
//! 那一环变红抖动；你正在用的程序是高亮的那一箱，它停在哪一环就是谁在拖慢你。
//!
//! 三层表达：
//! 1. 场景 —— 一眼看出哪里堵了；
//! 2. 原因挂牌 —— 每个环节上方的小格子，触发的具体原因点亮；
//! 3. 卡顿度底条 —— 以实测帧间隔为准的事实校验。
//!
//! 渲染复用音频特效那套分层窗口与预乘 ARGB 缓冲，全部用矩形图元，没有外部资源。

use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, HWND_BOTTOM, RegisterClassExW, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SetWindowPos, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use super::fx::Surface;
use super::power::wide_nul;

const CLASS: &str = "SysMonWorkshopWnd";
/// 车间层高度（像素）。
const HEIGHT: i32 = 200;
/// 流水线的环节数：港口 / 传送带 / 货架 / 工位 / 画师。
const STAGES: usize = 5;
/// 每个环节挂牌上的原因格子数。
const REASONS: usize = 5;

/// 环节编号。
const NET: usize = 0;
const DISK: usize = 1;
const MEM: usize = 2;
const CPU: usize = 3;
const GPU: usize = 4;

/// 正常 / 繁忙 / 拥堵 / 中性 / VIP 的配色。
const OK: (u8, u8, u8) = (90, 220, 200);
const BUSY: (u8, u8, u8) = (240, 200, 80);
const JAM: (u8, u8, u8) = (255, 90, 80);
const DIM: (u8, u8, u8) = (90, 110, 130);
const VIP: (u8, u8, u8) = (220, 255, 255);

/// 压力 → 颜色。
fn pressure_color(p: f32) -> (u8, u8, u8) {
    if p >= 0.66 {
        JAM
    } else if p >= 0.33 {
        BUSY
    } else {
        OK
    }
}

/// 线性映射到 0~1。
fn ramp(v: f64, lo: f64, hi: f64) -> f32 {
    if hi <= lo {
        return if v >= hi { 1.0 } else { 0.0 };
    }
    ((v - lo) / (hi - lo)).clamp(0.0, 1.0) as f32
}

/// 各环节的压力、点亮的原因与综合卡顿度。
#[derive(Debug, Clone, Copy, Default)]
pub struct Stall {
    /// 每个环节的压力（0~1）。
    pub pressure: [f32; STAGES],
    /// 每个环节被点亮的原因格子。
    pub reasons: [[bool; REASONS]; STAGES],
    /// 综合卡顿度（0~1）：指标压力与实测帧间隔取大。
    pub total: f32,
    /// 实测帧间隔带来的卡顿（0~1）。
    pub jitter: f32,
}

impl Stall {
    /// 最堵的环节；全部正常时返回 None。
    fn worst(&self) -> Option<usize> {
        let mut best = (0usize, 0.33f32);
        for (i, p) in self.pressure.iter().enumerate() {
            if *p > best.1 {
                best = (i, *p);
            }
        }
        (best.1 > 0.33).then_some(best.0)
    }
}

/// 从快照与实测帧间隔算出各环节压力。
pub fn evaluate(snap: &crate::Snapshot, frame_interval_ms: f64) -> Stall {
    let mut s = Stall::default();

    // ---- CPU：占用饱和 / 排队等核 / 单核打满 / 上下文切换 / 降频 / 驱动 DPC ----
    let usage = snap.cpu.usage_percent as f64;
    let cores = snap.cpu.logical_cores.max(1) as f64;
    let queue = snap.perf.processor_queue_length.unwrap_or(0) as f64;
    let dpc = snap.perf.dpc_time_percent.unwrap_or(0.0);
    let ctx = snap.perf.context_switches_per_sec.unwrap_or(0.0);
    let freq = snap.perf.cpu_percent_of_max_frequency.unwrap_or(100) as f64;
    s.reasons[CPU][0] = usage >= 90.0;
    s.reasons[CPU][1] = queue > cores;
    s.reasons[CPU][2] = snap
        .cpu
        .per_core_usage_percent
        .iter()
        .any(|u| *u as f64 >= 95.0);
    s.reasons[CPU][3] = ctx > 200_000.0;
    s.reasons[CPU][4] = freq < 70.0 || dpc >= 5.0;
    s.pressure[CPU] = ramp(usage, 70.0, 100.0)
        .max(ramp(queue - cores, 0.0, cores))
        .max(ramp(dpc, 3.0, 15.0))
        .max(ramp(100.0 - freq, 30.0, 60.0));

    // ---- 内存：占用过高 / 硬缺页 / 提交逼近上限 ----
    let load = snap.memory.load_percent as f64;
    let pages_in = snap.memory.pages_input_per_sec.unwrap_or(0.0);
    let commit = match (snap.memory.commit_total_bytes, snap.memory.commit_limit_bytes) {
        (Some(t), Some(l)) if l > 0 => t as f64 / l as f64,
        _ => 0.0,
    };
    s.reasons[MEM][0] = load >= 88.0;
    s.reasons[MEM][1] = pages_in >= 50.0;
    s.reasons[MEM][2] = commit >= 0.9;
    s.pressure[MEM] = ramp(load, 85.0, 99.0).max(ramp(pages_in, 50.0, 500.0));

    // ---- 磁盘：响应延迟 / 队列堆积 / 利用率满 / 空间不足 ----
    let mut latency = 0.0f64;
    let mut queue_len = 0.0f64;
    let mut busy = 0.0f64;
    for p in &snap.disks.physical {
        latency = latency.max(p.io.avg_transfer_ms.unwrap_or(0.0));
        queue_len = queue_len.max(p.io.avg_queue_length.unwrap_or(0.0));
        busy = busy.max(p.io.percent_busy.unwrap_or(0.0));
    }
    let free_ratio = snap
        .disks
        .volumes
        .iter()
        .filter(|v| v.total_bytes > 0)
        .map(|v| v.available_bytes as f64 / v.total_bytes as f64)
        .fold(1.0f64, f64::min);
    s.reasons[DISK][0] = latency >= 20.0;
    s.reasons[DISK][1] = queue_len >= 2.0;
    s.reasons[DISK][2] = busy >= 90.0;
    s.reasons[DISK][3] = free_ratio < 0.1;
    s.pressure[DISK] = ramp(latency, 5.0, 50.0)
        .max(ramp(queue_len, 1.0, 5.0))
        .max(ramp(busy, 80.0, 100.0));

    // ---- 网络：重传 / 延迟高 / Wi-Fi 差 / 带宽占满 ----
    let retrans = snap.perf.tcp_retransmit_ratio.unwrap_or(0.0);
    let net_ms = snap.net_quality.internet_latency_ms.unwrap_or(0.0);
    let wifi = snap.net_quality.wifi_signal_dbm.unwrap_or(-50.0);
    let throughput = snap.network.total_rx_bytes_per_sec + snap.network.total_tx_bytes_per_sec;
    s.reasons[NET][0] = retrans >= 0.02;
    s.reasons[NET][1] = net_ms >= 150.0;
    s.reasons[NET][2] = wifi <= -75.0;
    s.reasons[NET][3] = throughput >= 80.0 * 1024.0 * 1024.0;
    s.pressure[NET] = ramp(retrans, 0.01, 0.06)
        .max(ramp(net_ms, 100.0, 500.0))
        .max(ramp(-wifi, 75.0, 90.0));

    // ---- GPU：占用打满 / 显存不足 ----
    let mut gpu_usage = 0.0f64;
    let mut vram_ratio = 0.0f64;
    for g in &snap.gpus.devices {
        gpu_usage = gpu_usage.max(g.gpu_usage_percent.unwrap_or(0) as f64);
        if let (Some(used), Some(total)) = (g.vram_used_bytes, g.vram_total_bytes) {
            if total > 0 {
                vram_ratio = vram_ratio.max(used as f64 / total as f64);
            }
        }
    }
    s.reasons[GPU][0] = gpu_usage >= 95.0;
    s.reasons[GPU][1] = vram_ratio >= 0.9;
    s.pressure[GPU] = ramp(gpu_usage, 85.0, 100.0).max(ramp(vram_ratio, 0.85, 0.98));

    // ---- 证据优先：帧间隔真迟到了，指标再好看也算卡 ----
    s.jitter = ramp(frame_interval_ms, 60.0, 200.0);
    let worst = s.pressure.iter().copied().fold(0.0f32, f32::max);
    s.total = worst.max(s.jitter);
    s
}

/// 桌面车间控制器。
pub struct Workshop {
    surface: Option<Surface>,
    /// 时间相位（秒），驱动工人动作与货箱流动。
    phase: f32,
    /// VIP 工单在流水线上的位置（0~1）。
    vip: f32,
    /// 普通货箱的位置。
    boxes: Vec<f32>,
    /// 上一次的卡顿度（滞回，避免抖动）。
    total: f32,
    seed: u32,
}

fn next_rand(state: &mut u32) -> f32 {
    *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    (*state >> 8) as f32 / 16_777_216.0
}

impl Workshop {
    /// 在工作区底部正中创建车间层（窗口创建失败时返回空控制器）。
    /// `panel_x` / `panel_w` 是面板的位置与宽度：车间要让开面板，否则最右一环会被挡住。
    pub unsafe fn new(work: &RECT, panel_x: i32, panel_w: i32) -> Self {
        let class = wide_nul(CLASS);
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(DefWindowProcW);
        wc.hInstance = GetModuleHandleW(null());
        wc.lpszClassName = class.as_ptr();
        RegisterClassExW(&wc);

        let mut left = work.left;
        let mut right = work.right;
        if panel_x <= work.left + 8 {
            left = panel_x + panel_w + 8;
        } else if panel_x + panel_w >= work.right - 8 {
            right = panel_x - 8;
        }
        let full = (right - left).max(1);
        let w = ((full as f32) * 0.9) as i32;
        let w = w.clamp(480, 1600.min(full));
        let x = left + (full - w) / 2;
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
            phase: 0.0,
            vip: 0.0,
            boxes: (0..14).map(|i| i as f32 / 14.0).collect(),
            total: 0.0,
            seed: 0x2545_F491,
        }
    }

    pub unsafe fn hide(&mut self) {
        if let Some(s) = self.surface.as_mut() {
            s.hide();
        }
    }

    /// 每帧调用：按当前快照与实测帧间隔重绘车间。
    pub unsafe fn render(&mut self, snap: &crate::Snapshot, frame_interval_ms: f64, dt: f32) {
        let stall = evaluate(snap, frame_interval_ms);
        let Some(s) = self.surface.as_mut() else {
            return;
        };
        // 升档快、降档慢：卡顿度不会在临界点来回跳。
        let target = stall.total;
        self.total = if target > self.total {
            self.total + (target - self.total) * 0.5
        } else {
            self.total + (target - self.total) * 0.12
        };
        self.phase += dt;

        s.clear();
        let w = s.w;
        let seg = w / STAGES as i32;
        let worst = stall.worst();

        // ---- 卡顿度底条：五档，当前档高亮 ----
        let level = if self.total >= 0.85 {
            4
        } else if self.total >= 0.6 {
            3
        } else if self.total >= 0.35 {
            2
        } else if self.total >= 0.12 {
            1
        } else {
            0
        };
        let bar_w = (w - 8) / 5;
        for i in 0..5 {
            let on = i <= level;
            let color = match i {
                0 | 1 => OK,
                2 => BUSY,
                _ => JAM,
            };
            let a = if on { 0.6 + 0.3 * (i == level) as i32 as f32 } else { 0.12 };
            s.rect_raw(4 + i * bar_w, 6, bar_w - 3, 10, if on { color } else { DIM }, a);
        }

        // ---- 五个环节 ----
        for i in 0..STAGES {
            let p = stall.pressure[i];
            let hot = worst == Some(i);
            // 异常环节整体抖动，一眼可见。
            let shake = if hot {
                ((self.phase * 31.0).sin() * 2.0) as i32
            } else {
                0
            };
            let x0 = i as i32 * seg + shake;
            let color = pressure_color(p);

            // 原因挂牌：触发的原因点亮。
            for r in 0..REASONS {
                let lit = stall.reasons[i][r];
                s.rect_raw(
                    x0 + 12 + r as i32 * 17,
                    28,
                    13,
                    13,
                    if lit { JAM } else { DIM },
                    if lit { 0.95 } else { 0.28 },
                );
            }

            match i {
                NET => draw_port(s, x0, seg, color, p, self.phase),
                DISK => draw_belt(s, x0, seg, color, p, self.phase),
                MEM => draw_shelf(s, x0, seg, color, snap.memory.load_percent as f32 / 100.0),
                CPU => draw_workers(s, x0, seg, color, p, self.phase),
                _ => draw_painter(s, x0, seg, color, p, self.phase),
            }
        }

        // ---- 流水线与货箱 ----
        let track_y = HEIGHT - 34;
        s.rect_raw(4, track_y + 16, w - 8, 3, DIM, 0.5);
        // 流水线整体流速：最堵的环节决定速度，卡到极致就停。
        let flow = (1.0 - self.total).clamp(0.04, 1.0);
        let mut rng = self.seed;
        for b in self.boxes.iter_mut() {
            *b += dt * 0.22 * flow;
            if *b > 1.0 {
                *b -= 1.0;
            }
            let bx = 6 + (*b * (w - 30) as f32) as i32;
            s.rect_raw(bx, track_y, 14, 14, DIM, 0.65);
        }
        self.seed = rng;
        let _ = next_rand(&mut rng);
        // VIP 工单：卡在“最堵的环节”前面不动，并闪烁。
        let target = match worst {
            Some(stage) => (stage as f32 + 0.62) / STAGES as f32,
            None => 1.0,
        };
        let speed = if worst.is_some() { 0.02 } else { 0.3 };
        self.vip += (target - self.vip).clamp(-dt * speed, dt * speed);
        if self.vip >= 1.0 {
            self.vip = 0.0;
        }
        let vx = 6 + (self.vip * (w - 34) as f32) as i32;
        let blink = if worst.is_some() {
            0.6 + 0.4 * (self.phase * 9.0).sin().abs()
        } else {
            1.0
        };
        s.rect_raw(vx, track_y - 3, 20, 20, VIP, blink);

        s.present();
    }
}

/// 港口：船身 + 集装箱，船只密度随流量变化。
fn draw_port(s: &mut Surface, x0: i32, seg: i32, c: (u8, u8, u8), p: f32, phase: f32) {
    let y = 84;
    let bob = ((phase * 1.6).sin() * 2.0) as i32;
    // 船身：两段矩形拼出梯形
    s.rect_raw(x0 + 14, y + 34 + bob, seg - 34, 11, c, 0.7);
    s.rect_raw(x0 + 24, y + 45 + bob, seg - 54, 8, c, 0.5);
    // 集装箱
    for i in 0..4 {
        let h = if p > 0.6 { 19 } else { 14 };
        s.rect_raw(x0 + 28 + i * 19, y + 34 - h + bob, 15, h, c, 0.9);
    }
    // 水面
    let wave = (seg - 20) / 6;
    for i in 0..6 {
        let wx = x0 + 10 + i * wave;
        let wy = y + 58 + ((phase * 2.0 + i as f32).sin() * 2.0) as i32;
        s.rect_raw(wx, wy, wave - 5, 3, DIM, 0.55);
    }
}

/// 传送带：带面 + 滚轮；堵塞时带面出现停顿的亮块。
fn draw_belt(s: &mut Surface, x0: i32, seg: i32, c: (u8, u8, u8), p: f32, phase: f32) {
    let y = 108;
    let w = seg - 28;
    s.rect_raw(x0 + 14, y, w, 9, c, 0.65);
    let speed = (1.0 - p).clamp(0.05, 1.0);
    let step = 18;
    let offset = ((phase * 46.0 * speed) as i32) % step;
    let mut x = x0 + 14 + offset;
    while x < x0 + 14 + w - 6 {
        s.rect_raw(x, y + 2, 7, 5, VIP, 0.45 + 0.45 * speed);
        x += step;
    }
    for i in 0..4 {
        let rx = x0 + 18 + i * (w - 10) / 3;
        s.rect_raw(rx, y + 10, 9, 9, c, 0.75);
    }
}

/// 货架：格子阵列，按内存占用填充；越满越亮。
fn draw_shelf(s: &mut Surface, x0: i32, seg: i32, c: (u8, u8, u8), fill: f32) {
    let cols = 6;
    let rows = 4;
    let cell = 18;
    let total = (cols * rows) as f32;
    let filled = (fill.clamp(0.0, 1.0) * total).round() as usize;
    let x_start = x0 + (seg - cols as i32 * cell) / 2;
    for r in 0..rows {
        for col in 0..cols {
            let idx = (rows - 1 - r) * cols + col;
            let on = idx < filled;
            s.rect_raw(
                x_start + col as i32 * cell,
                66 + r as i32 * cell,
                cell - 4,
                cell - 4,
                if on { c } else { DIM },
                if on { 0.85 } else { 0.25 },
            );
        }
    }
}

/// 工位：一排工人，动作幅度随负载变化。
fn draw_workers(s: &mut Surface, x0: i32, seg: i32, c: (u8, u8, u8), p: f32, phase: f32) {
    let n = 5;
    let gap = (seg - 24) / n;
    for i in 0..n {
        let x = x0 + 14 + i * gap;
        let busy = (0.25 + 0.75 * p).clamp(0.0, 1.0);
        let swing = ((phase * (4.0 + 10.0 * busy) + i as f32 * 1.3).sin() * (1.5 + 5.0 * busy))
            as i32;
        // 头
        s.rect_raw(x, 72, 11, 11, c, 0.9);
        // 身体
        s.rect_raw(x + 1, 84, 9, 17, c, 0.75);
        // 手臂：摆动越快说明越忙
        s.rect_raw(x - 4 + swing, 86, 4, 10, c, 0.85);
        s.rect_raw(x + 11 - swing, 86, 4, 10, c, 0.85);
        // 腿
        s.rect_raw(x + 1, 102, 3, 9, c, 0.6);
        s.rect_raw(x + 7, 102, 3, 9, c, 0.6);
        // 工位台
        s.rect_raw(x - 3, 112, 17, 4, DIM, 0.65);
    }
}

/// 画师：小人 + 画板。
fn draw_painter(s: &mut Surface, x0: i32, seg: i32, c: (u8, u8, u8), p: f32, phase: f32) {
    let x = x0 + seg / 2 - 26;
    let swing = ((phase * (3.0 + 9.0 * p)).sin() * (1.5 + 4.0 * p)) as i32;
    s.rect_raw(x, 72, 11, 11, c, 0.9);
    s.rect_raw(x + 1, 84, 9, 17, c, 0.75);
    s.rect_raw(x + 10, 86 + swing, 11, 3, c, 0.9);
    s.rect_raw(x + 1, 102, 3, 9, c, 0.6);
    s.rect_raw(x + 7, 102, 3, 9, c, 0.6);
    // 画板
    s.rect_raw(x + 26, 68, 30, 36, c, 0.5);
    s.rect_raw(x + 30, 73, 22, 26, DIM, 0.55);
}
