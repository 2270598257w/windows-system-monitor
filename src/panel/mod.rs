#![allow(unsafe_op_in_unsafe_fn)]

//! 桌面监控面板：半透明贴桌面显示、左侧 1 像素音量能量条、屏幕底部电池条。
//!
//! - 面板窗口贴在桌面最底层（HWND_BOTTOM），不抢焦点，可滚轮/右键/双击交互；
//! - 音量条贴屏幕最左边缘，最顶层、点击穿透；鼠标移到那一像素上后命中区与可见宽度自动变大，
//!   左键或右键按点击位置调节音量，音量条的高亮段会随实时音频电平上下浮动；
//! - 电池条贴屏幕最底一行像素，最顶层、点击穿透；
//! - 采集在后台线程完成，UI 线程只负责渲染与交互。

pub mod audio;
pub mod brightness;
mod cleanup_ui;
mod cleanup_dialog;
pub use cleanup_ui::{
    current_session_id as cleanup_current_session_for_cli, scan_for_cli as cleanup_scan_for_cli,
    window_pids as cleanup_window_pids_for_cli,
};
pub mod config;
pub mod freeze;
pub mod fx;
pub mod glow;
pub mod lines;
pub mod netprobe;
pub mod peaks;
pub mod power;
pub mod render;
pub mod spectrum;
pub mod subtitle;

use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use windows_sys::Win32::Foundation::{
    CloseHandle, HWND, LPARAM, LRESULT, LocalFree, POINT, RECT, WPARAM,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
    TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::Graphics::Gdi::CreateSolidBrush;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_TERMINATE, TerminateProcess,
};
use windows_sys::Win32::UI::Controls::Dialogs::{
    CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW, GetOpenFileNameW, OFN_FILEMUSTEXIST,
    OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreatePopupMenu, CreateWindowExW, CS_DBLCLKS, DefWindowProcW,
    DestroyMenu, DispatchMessageW, EnumWindows, GWLP_USERDATA, GetClassNameW, GetCursorPos,
    GetMessageW, GetForegroundWindow, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, HC_ACTION, HHOOK, HWND_BOTTOM, HWND_TOP, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, IDI_APPLICATION, IDYES, IsIconic, IsWindowVisible, LoadCursorW, LoadIconW,
    MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_TOPMOST, MB_YESNO, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MSG, MSLLHOOKSTRUCT, PM_REMOVE, PeekMessageW, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA,
    SetLayeredWindowAttributes,
    SetWindowsHookExW, SystemParametersInfoW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SW_HIDE, SW_RESTORE, SW_SHOW, SetCursor, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, UnhookWindowsHookEx, WNDCLASSEXW, WH_MOUSE_LL, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETTINGCHANGE,
    WM_TIMER, WM_QUIT, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_POPUP, LWA_ALPHA,
};

use crate::Snapshot;
use crate::SysMon;
use audio::AudioControl;
use brightness::BrightnessControl;
use config::{PanelConfig, Side};
use lines::{Action, Extra, History, Line};
use netprobe::NetProbe;
use power::wide_nul;
use render::Layer;

const CLASS_NAME: &str = "SysMonPanelWnd";
const WM_DATA: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
/// 低级鼠标钩子转发过来的边条事件（w = 原始鼠标消息，l = 屏幕坐标）。
const WM_BAR: u32 = WM_APP + 3;
const TIMER_POLL: usize = 1;

/// 边条窗口宽度（像素）：可见核心只有 1~3 像素，其余留给荧光晕。
const VOL_WIN_W: i32 = 16;
/// 面板内侧窄条的宽度（像素）。
const STRIP_W: i32 = 64;
/// 音量条固定使用蓝色荧光。
const VOL_COLOR: (u8, u8, u8) = (0x4D, 0xA3, 0xFF);
/// 亮度条固定使用暖黄色荧光，和音量条一眼可辨。
const BRIGHT_COLOR: (u8, u8, u8) = (0xFF, 0xD2, 0x4D);
/// 边条的荧光晕强度（比面板文字更亮，保证有变化时一眼能看出来）。
const VOL_GLOW: f32 = 1.9;
/// 软件调光黑幕的最大不透明度（0~255）：最暗时也留一点亮度，不至于全黑。
const DIM_MAX_ALPHA: f32 = 205.0;

/// 鼠标钩子回调需要的 App 指针（只在界面线程上读写）。
static HOOK_APP: AtomicPtr<App> = AtomicPtr::new(null_mut());

const CMD_TOGGLE: usize = 100;
const CMD_FONT_UP: usize = 101;
const CMD_FONT_DOWN: usize = 102;
const CMD_OPACITY_UP: usize = 103;
const CMD_OPACITY_DOWN: usize = 104;
const CMD_COLOR_BLUE: usize = 110;
const CMD_COLOR_CYAN: usize = 111;
const CMD_COLOR_VIOLET: usize = 112;
const CMD_COLOR_WHITE: usize = 113;
const CMD_COLOR_PICK: usize = 114;
const CMD_SIDE_LEFT: usize = 120;
const CMD_SIDE_RIGHT: usize = 121;
const CMD_INTERVAL_1S: usize = 130;
const CMD_INTERVAL_2S: usize = 131;
const CMD_INTERVAL_5S: usize = 132;
const CMD_LHM: usize = 140;
const CMD_ELEVATE: usize = 150;
const CMD_FX: usize = 160;
const CMD_EXIT: usize = 199;

/// 启动参数。
pub struct RunOptions<'a> {
    pub log: Option<&'a str>,
    pub dump: Option<&'a str>,
    pub screenshot: Option<&'a str>,
    /// 每 N 帧把面板位图导出一次（验证数据是否在刷新）：(路径前缀, N)
    pub dump_every: Option<(&'a str, u32)>,
    /// 不自动提权
    pub no_elevate: bool,
    /// 已经是 SYSTEM 进程（由 SYSTEM 提权时带入，避免反复重启）
    pub system: bool,
    /// 不自动提升到 SYSTEM
    pub no_system: bool,
}

struct App {
    cfg: PanelConfig,
    screen_w: i32,
    screen_h: i32,
    /// 桌面工作区（不含任务栏）：两条边条与电池条都只落在这个范围里。
    work: RECT,
    /// 尺寸缩放系数（以 1440p 为基准，按屏幕高度算）
    scale: f32,
    panel: HWND,
    vol: HWND,
    bright: HWND,
    /// 软件调光用的全屏黑幕窗口（默认隐藏）。
    dim: HWND,
    bat: HWND,
    pop: HWND,
    strip: HWND,
    panel_layer: Layer,
    vol_layer: Layer,
    bright_layer: Layer,
    bat_layer: Layer,
    pop_layer: Layer,
    strip_layer: Layer,
    snapshot: Option<Snapshot>,
    lines: Vec<Line>,
    layout: render::Layout,
    hist: History,
    peaks: peaks::Peaks,
    /// 进程区滚动偏移（行）
    proc_scroll: usize,
    /// 窄条上次刷新的秒（每秒刷新一次）
    last_strip_second: i64,
    rx: Receiver<Snapshot>,
    audio: Option<AudioControl>,
    volume: f32,
    muted: bool,
    /// 实时音频峰值（0~1，已做衰减平滑）
    level: f32,
    /// 亮度控制器；`None` 表示显示器不支持亮度控制。
    brightness: Option<BrightnessControl>,
    /// 当前亮度（0~1）。
    bright_level: f32,
    /// 亮度是否已经写过一次启动日志。
    bright_logged: bool,
    /// 亮度下发结果是否已经记过日志（0 未记录，1 成功，2 失败）。
    bright_set_logged: u8,
    /// 提示框当前显示的文字与位置（文字没变时只挪窗口，不重画位图）。
    pop_text: String,
    pop_pos: (i32, i32),
    pop_shown: bool,
    battery: Option<u8>,
    /// 正在拖动哪条边条：0 = 没有，1 = 音量，2 = 亮度。
    drag_target: u8,
    /// 鼠标是否悬停在音量条 / 亮度条上。
    hover_vol: bool,
    hover_bright: bool,
    /// 低级鼠标钩子句柄（右键触发边条、左键穿透都靠它）。
    hook: HHOOK,
    interval: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
    probe: Arc<Mutex<NetProbe>>,
    elevated: bool,
    system: bool,
    /// 清理执行期间禁止再次进入清理，也避免嵌套消息循环重入。
    cleanup_running: bool,
    last_second: String,
    last_poll: Instant,
    /// 音量控制初始化失败后的下次重试时刻（音频端点可能晚于面板就绪）。
    audio_retry_at: Instant,
    /// 上一帧的时刻；用来实测这一帧实际隔了多久（目标 50ms）。
    last_frame_at: Option<Instant>,
    /// 最近一帧的实际间隔（毫秒，平滑值）。
    frame_interval_ms: f64,
    /// 最近一秒内出现过的最长帧间隔（毫秒）：系统真卡的时候它会明显超过 50。
    frame_interval_peak_ms: f64,
    /// 峰值统计的起始时刻（每秒清零一次）。
    frame_peak_since: Instant,
    /// 上一次拖动边条时重建界面的时刻（限制拖动时的重建频率）。
    last_drag_set: Instant,
    frames: u32,
    hits_logged: bool,
    /// 上一次左键按下的时刻与位置（面板自己判断双击，不依赖 WM_LBUTTONDBLCLK）。
    last_click: Option<(Instant, i32, i32)>,
    /// 上一次双击动作真正触发的时刻（防止系统补发的 DBLCLK 再触发一次）。
    last_dbl_trigger: Option<Instant>,
    /// 屏幕边缘光带（跟随音频电平呼吸）；创建失败时为 None。
    glow: Option<glow::Glow>,
    /// 音频频谱采集器：有声音时才启动采集线程。
    spectrum: spectrum::Spectrum,
    /// 桌面特效层（屏幕底部正中的频谱柱 / 曲线 / 粒子 / 脉冲环）。
    fx: fx::Fx,
    /// 一句话状态字幕：把"谁在占用什么、导致什么"自动拼成字幕显示在桌面上。
    subtitle: subtitle::Subtitle,
    /// 特效设置界面：独立窗口 + 位图 + 命中区。
    fx_win: HWND,
    fx_layer: Option<Layer>,
    fx_layout: render::Layout,
    fx_open: bool,
    /// 设置界面里「当前积木」（最后一次点过的方案），配色行改的就是它。
    fx_current: u32,
    log: Option<File>,
    dump: Option<String>,
    dumped: bool,
    dump_every: Option<(String, u32)>,
    screenshot: Option<String>,
    shot_done: bool,
}

fn log_line(app: &mut App, msg: &str) {
    if let Some(f) = app.log.as_mut() {
        let _ = writeln!(f, "{msg}");
        let _ = f.flush();
    }
}

unsafe fn create_window(ex: u32, x: i32, y: i32, w: i32, h: i32) -> HWND {
    let class = wide_nul(CLASS_NAME);
    let hinst = GetModuleHandleW(null());
    CreateWindowExW(
        ex,
        class.as_ptr(),
        null(),
        WS_POPUP,
        x,
        y,
        w,
        h,
        null_mut(),
        null_mut(),
        hinst,
        null(),
    )
}

/// 黑幕窗口：软件调光用。独立的窗口类（纯黑背景 + 默认窗口过程），
/// 不参与面板的消息处理，鼠标点击全部穿透到下面的窗口。
unsafe fn create_dim_window(w: i32, h: i32) -> HWND {
    let class = wide_nul("SysMonDimWnd");
    let hinst = GetModuleHandleW(null());
    let mut wc: WNDCLASSEXW = std::mem::zeroed();
    wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
    wc.lpfnWndProc = Some(DefWindowProcW);
    wc.hInstance = hinst;
    wc.hbrBackground = CreateSolidBrush(0);
    wc.lpszClassName = class.as_ptr();
    RegisterClassExW(&wc);
    CreateWindowExW(
        WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
        class.as_ptr(),
        null(),
        WS_POPUP,
        0,
        0,
        w,
        h,
        null_mut(),
        null_mut(),
        hinst,
        null(),
    )
}

/// 关闭已经在运行的面板实例，避免两个实例叠在一起显示旧数据。
unsafe fn close_other_instances() {
    unsafe extern "system" fn cb(hwnd: HWND, _l: LPARAM) -> windows_sys::core::BOOL {
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if n > 0 {
            let name = String::from_utf16_lossy(&buf[..n as usize]);
            if name == CLASS_NAME {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        1
    }
    EnumWindows(Some(cb), 0);
}

/// 边条可见核心宽度（像素），随屏幕高度自适应；悬停 / 拖动时变宽。
unsafe fn bar_core_width(app: &App, _active: bool) -> i32 {
    // 不再随悬停 / 拖动变粗：用户反馈"鼠标移过去自动变粗"很干扰。
    ((app.cfg.vol_strip_width as f32 * app.scale).round() as i32).max(1)
}

unsafe fn vol_core_width(app: &App) -> i32 {
    bar_core_width(app, false)
}

unsafe fn bright_core_width(app: &App) -> i32 {
    bar_core_width(app, false)
}

/// 边条命中区宽度（像素），随屏幕高度自适应。
/// 命中区必须盖住整条荧光晕（窗口宽度）再外扩一点：只按核心宽度算的话，
/// 看着像条的地方会点不动。
unsafe fn vol_hit_width(app: &App) -> i32 {
    let k = app.scale;
    ((app.cfg.vol_hit_width as f32 * k).round() as i32)
        .max((VOL_WIN_W as f32 * k).round() as i32 + 4)
        .max(18)
}

/// 命中哪条边条：1 = 音量（左边缘），2 = 亮度（右边缘），0 = 都不在。
/// 两条边条都只占工作区高度，不会压到任务栏（右下角是"显示桌面"按钮）。
unsafe fn bar_at(app: &App, pt: POINT) -> u8 {
    if pt.y < app.work.top || pt.y >= app.work.bottom {
        return 0;
    }
    let hw = vol_hit_width(app);
    if pt.x >= app.work.left && pt.x < app.work.left + hw {
        return 1;
    }
    if pt.x < app.work.right && pt.x >= app.work.right - hw {
        return 2;
    }
    0
}

/// 屏幕纵坐标换算成边条的值（0~1）：越靠上越大。
unsafe fn bar_value_at(app: &App, y: i32) -> f32 {
    let span = (app.work.bottom - app.work.top).max(1) as f32;
    (1.0 - (y - app.work.top) as f32 / span).clamp(0.0, 1.0)
}

/// 桌面工作区（不含任务栏）。任务栏自动隐藏时与屏幕等大。
/// 底部电池条必须落在工作区底边之上，否则会被任务栏盖住。
unsafe fn work_area() -> RECT {
    let mut rc: RECT = std::mem::zeroed();
    if SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rc as *mut RECT as *mut _, 0) == 0
        || rc.right <= rc.left
        || rc.bottom <= rc.top
    {
        rc.left = 0;
        rc.top = 0;
        rc.right = GetSystemMetrics(SM_CXSCREEN).max(1);
        rc.bottom = GetSystemMetrics(SM_CYSCREEN).max(1);
    }
    rc
}

unsafe fn layout(app: &mut App) {
    app.screen_w = GetSystemMetrics(SM_CXSCREEN).max(1);
    app.screen_h = GetSystemMetrics(SM_CYSCREEN).max(1);
    // 尺寸都按屏幕高度缩放（以 1440p 为基准），换电脑不用改配置
    app.scale = (app.screen_h as f32 / 1440.0).clamp(0.6, 3.0);
    // 任务栏的位置与大小随时会变：边条和电池条都以工作区为准，不写死任何尺寸。
    let work = work_area();
    app.work = work;
    let bar_h = (work.bottom - work.top).max(1);

    let panel_w = ((app.screen_w as f32) * app.cfg.width_fraction).round().max(60.0) as i32;
    let panel_x = match app.cfg.side {
        Side::Left => 0,
        Side::Right => app.screen_w - panel_w,
    };

    SetWindowPos(
        app.panel,
        HWND_BOTTOM,
        panel_x,
        0,
        panel_w,
        app.screen_h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    app.panel_layer.resize(panel_x, 0, panel_w, app.screen_h);
    // 分辨率 / 任务栏变化时字幕窗口也要跟着重新贴底，否则会跑到屏幕外面"消失"。
    app.subtitle.relayout(&work, panel_x, panel_w);

    let k = app.scale;
    let bar_win_w = ((VOL_WIN_W as f32 * k).round() as i32).max(10);
    // 左边缘：音量条；右边缘：亮度条。两条都只占工作区高度，底边在任务栏上沿之上。
    SetWindowPos(
        app.vol,
        HWND_TOPMOST,
        work.left,
        work.top,
        bar_win_w,
        bar_h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    app.vol_layer.resize(work.left, work.top, bar_win_w, bar_h);
    let bright_x = (work.right - bar_win_w).max(work.left);
    SetWindowPos(
        app.bright,
        HWND_TOPMOST,
        bright_x,
        work.top,
        bar_win_w,
        bar_h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    app.bright_layer
        .resize(bright_x, work.top, bar_win_w, bar_h);

    // 电池条贴在工作区底边（任务栏上沿）之上，不再落到屏幕最底一行被任务栏挡住。
    let th = ((app.cfg.battery_thickness as f32 * k).round() as i32).max(2);
    let bat_x = work.left;
    let bat_w = (work.right - work.left).max(1);
    let bat_y = (work.bottom - th).max(work.top);
    SetWindowPos(
        app.bat,
        HWND_TOPMOST,
        bat_x,
        bat_y,
        bat_w,
        th,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    app.bat_layer.resize(bat_x, bat_y, bat_w, th);

    // 内侧窄条：贴在面板朝向屏幕中心的那一侧；上下只占工作区，底边不会钻到任务栏下面。
    let strip_w = ((STRIP_W as f32 * k).round() as i32).max(48);
    let strip_x = match app.cfg.side {
        Side::Right => (panel_x - strip_w).max(0),
        Side::Left => panel_x + panel_w,
    };
    SetWindowPos(
        app.strip,
        HWND_BOTTOM,
        strip_x,
        work.top,
        strip_w,
        bar_h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    app.strip_layer.resize(strip_x, work.top, strip_w, bar_h);

    render_bars(app);
    render_all(app);
}

/// 渲染内侧窄条（网速 / CPU / 内存 / 显存 / GPU / 磁盘，各标注占用最高的程序）。
unsafe fn render_strip(app: &mut App) {
    if !app.cfg.visible {
        ShowWindow(app.strip, SW_HIDE);
        return;
    }
    ShowWindow(app.strip, SW_SHOW);
    let Some(snap) = app.snapshot.take() else {
        return;
    };
    let cells = lines::build_strip(&snap, &app.hist, &mut app.peaks);
    app.snapshot = Some(snap);
    let opacity = (app.cfg.opacity + 0.05).clamp(0.2, 1.0);
    let rgb = app.cfg.rgb();
    let bar = app.cfg.bar_rgb();
    render::draw_strip(&mut app.strip_layer, &cells, opacity, rgb, bar);
}

/// 重画两条边条（悬停 / 拖动时可见宽度会变大）。
unsafe fn render_bars(app: &mut App) {
    render_vol(app);
    render_bright(app);
}

unsafe fn render_all(app: &mut App) {
    render_panel(app);
    render_vol(app);
    render_bright(app);
    render_bat(app);
    render_strip(app);
}

unsafe fn render_panel(app: &mut App) {
    if !app.cfg.visible || app.lines.is_empty() {
        return;
    }
    let opacity = app.cfg.opacity;
    let bg = app.cfg.background_alpha;
    let rgb = app.cfg.rgb();
    let bar = app.cfg.bar_rgb();
    let pt = app.cfg.font_size;
    let auto_fit = app.cfg.auto_fit;
    // 借出 lines 画一帧，画完再放回去：每帧深拷贝整份行数据没有意义。
    let lines = std::mem::take(&mut app.lines);
    let outer_right = matches!(app.cfg.side, Side::Right);
    let layout = render::draw_panel(
        &mut app.panel_layer,
        &lines,
        opacity,
        bg,
        rgb,
        bar,
        pt,
        auto_fit,
        outer_right,
    );
    app.lines = lines;
    if !app.hits_logged && app.log.is_some() && layout.hits.len() > 4 {
        app.hits_logged = true;
        for h in &layout.hits {
            log_line(
                app,
                &format!(
                    "可点击区域 {:?} ({},{}) {}x{}",
                    h.action, h.x, h.y, h.w, h.h
                ),
            );
        }
        if let Some((x, y, w, h)) = layout.proc_area {
            log_line(app, &format!("进程区 ({x},{y}) {w}x{h}"));
        }
    }
    app.layout = layout;
}

unsafe fn render_vol(app: &mut App) {
    let h = app.vol_layer.h;
    let core = vol_core_width(app).min(app.vol_layer.w);
    app.vol_layer.clear();
    // 轨道
    app.vol_layer.rect_bar(0, 0, core, h, 36);
    let filled = ((h as f32) * app.volume).round().clamp(0.0, h as f32) as i32;
    if filled > 0 {
        let gray = if app.muted { 90 } else { 185 };
        app.vol_layer.rect_bar(0, h - filled, core, filled, gray);
        // 实时电平：自底向上的高亮段，随声音上下浮动
        if !app.muted {
            let lv = ((filled as f32) * app.level).round().clamp(0.0, filled as f32) as i32;
            if lv > 0 {
                app.vol_layer.rect_bar(0, h - lv, core, lv, 255);
            }
        }
    }
    // 电平条：正常绿色、音量过高（≥85%）或静音时整条变红。
    app.vol_layer.zone_bar(
        0,
        h - filled,
        core,
        filled,
        1.0,
        if app.muted || app.volume >= 0.85 { 3 } else { 1 },
    );
    let opacity = (app.cfg.opacity + 0.15).clamp(0.3, 1.0);
    app.vol_layer
        .present(opacity, 0.0, VOL_COLOR, VOL_COLOR, render::BAR2_RGB, VOL_GLOW);
}

/// 亮度条：贴在工作区右边缘，风格与音量条一致（1 像素核心 + 荧光晕）。
unsafe fn render_bright(app: &mut App) {
    let supported = app
        .brightness
        .as_ref()
        .map(|b| b.value().is_some())
        .unwrap_or(false);
    if !supported {
        ShowWindow(app.bright, SW_HIDE);
        return;
    }
    ShowWindow(app.bright, SW_SHOW);
    let w = app.bright_layer.w;
    let h = app.bright_layer.h;
    let core = bright_core_width(app).min(w);
    // 核心贴屏幕右边缘：窗口里左边那部分留给荧光晕。
    let x = w - core;
    app.bright_layer.clear();
    app.bright_layer.rect_bar(x, 0, core, h, 36);
    let filled = ((h as f32) * app.bright_level).round().clamp(0.0, h as f32) as i32;
    if filled > 0 {
        app.bright_layer.rect_bar(x, h - filled, core, filled, 235);
    }
    app.bright_layer
        .zone_bar(x, h - filled, core, filled, 1.0, 2);
    let opacity = (app.cfg.opacity + 0.15).clamp(0.3, 1.0);
    app.bright_layer.present(
        opacity,
        0.0,
        BRIGHT_COLOR,
        BRIGHT_COLOR,
        render::BAR2_RGB,
        VOL_GLOW,
    );
}

unsafe fn render_bat(app: &mut App) {
    let Some(level) = app.battery else {
        ShowWindow(app.bat, SW_HIDE);
        return;
    };
    ShowWindow(app.bat, SW_SHOW);
    let w = app.bat_layer.w;
    let h = app.bat_layer.h;
    app.bat_layer.clear();
    app.bat_layer.rect_bar(0, 0, w, h, 22);
    let len = ((w as f32) * (level as f32 / 100.0)).round().clamp(1.0, w as f32) as i32;
    let x = if app.cfg.battery_anchor_right { w - len } else { 0 };
    app.bat_layer.rect_bar(x, 0, len, h, 255);
    // 电量条：低电量（≤20%）整条变红，平时保持绿色。
    let alert = level <= 20;
    app.bat_layer.zone_bar(x, 0, len, h, 1.0, if alert { 3 } else { 1 });
    let rgb = app.cfg.rgb();
    let bar = app.cfg.bar_rgb();
    let opacity = (app.cfg.opacity + 0.1).clamp(0.2, 1.0);
    app.bat_layer.present(opacity, 0.0, rgb, bar, render::BAR2_RGB, render::GLOW);
}

unsafe fn show_popup(app: &mut App, text: &str, x: i32, y: i32, color: (u8, u8, u8)) {
    let w = 132;
    let h = 30;
    let px = (x + 14).min(app.screen_w - w - 4).max(0);
    let py = (y + 14).min(app.work.bottom - h - 4).max(0);
    // 文字没变就只挪窗口、不重画位图：鼠标在边条上移动时每个移动事件都重画一遍，
    // 既卡又闪——这正是"挪上去卡顿闪烁"的根因。
    if app.pop_shown && app.pop_text == text {
        if (px - app.pop_pos.0).abs() >= 2 || (py - app.pop_pos.1).abs() >= 2 {
            SetWindowPos(
                app.pop,
                HWND_TOPMOST,
                px,
                py,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            app.pop_layer.x = px;
            app.pop_layer.y = py;
            app.pop_pos = (px, py);
        }
        return;
    }
    SetWindowPos(
        app.pop,
        HWND_TOPMOST,
        px,
        py,
        w,
        h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    app.pop_layer.resize(px, py, w, h);
    let fonts = render::Fonts::new(11.0, app.pop_layer.dpi());
    app.pop_layer.clear();
    app.pop_layer.select_font(fonts.normal);
    app.pop_layer
        .text(text, 8, 0, w - 16, h, 255, render::Align::Center);
    app.pop_layer
        .present(1.0, 0.75, color, color, render::BAR2_RGB, VOL_GLOW);
    app.pop_text = text.to_string();
    app.pop_pos = (px, py);
    app.pop_shown = true;
}

unsafe fn hide_popup(app: &mut App) {
    if app.pop_shown {
        ShowWindow(app.pop, SW_HIDE);
        app.pop_shown = false;
    }
}

/// 音量控制初始化失败时每 3 秒重试一次：刚开机或音频设备热插拔时端点可能还没就绪。
unsafe fn ensure_audio(app: &mut App) -> bool {
    if app.audio.is_some() {
        return false;
    }
    if app.audio_retry_at.elapsed() < Duration::from_secs(3) {
        return false;
    }
    app.audio_retry_at = Instant::now();
    match AudioControl::new() {
        Ok(a) => {
            let (v, m) = a.get();
            app.volume = v;
            app.muted = m;
            let has_meter = a.has_meter();
            app.audio = Some(a);
            log_line(
                app,
                &format!("音量控制已就绪（重试成功，电平表: {has_meter}）"),
            );
            true
        }
        Err(_) => false,
    }
}

unsafe fn poll_devices(app: &mut App) -> bool {
    let mut changed = false;
    if let Some(audio) = app.audio.as_ref() {
        let (v, m) = audio.get();
        if (v - app.volume).abs() > 0.001 || m != app.muted {
            app.volume = v;
            app.muted = m;
            changed = true;
        }
    }

    let mut sps: SYSTEM_POWER_STATUS = std::mem::zeroed();
    let mut battery = None;
    if GetSystemPowerStatus(&mut sps) != 0 && sps.BatteryFlag & 128 == 0 {
        if sps.BatteryLifePercent != 255 {
            battery = Some(sps.BatteryLifePercent);
        }
    }
    if battery != app.battery {
        app.battery = battery;
        changed = true;
    }

    // 亮度由后台线程异步读取；拖动过程中以用户给的值为准，不被回读覆盖。
    let ready = app
        .brightness
        .as_ref()
        .and_then(|b| b.value().map(|v| (v, b.kind())));
    let set_ok = app.brightness.as_ref().and_then(|b| b.last_set_ok());
    if let Some((v, kind)) = ready {
        if !app.bright_logged {
            app.bright_logged = true;
            log_line(
                app,
                &format!("亮度控制已就绪（当前 {:.0}% · {kind}）", v * 100.0),
            );
        }
        if app.drag_target != 2 && (v - app.bright_level).abs() > 0.005 {
            app.bright_level = v;
            changed = true;
        }
    }
    // 下发结果只记一次：条动了但屏幕没变时，一眼就能看出是显示器拒绝了还是根本没发出去。
    if let Some(ok) = set_ok {
        let code = if ok { 1 } else { 2 };
        if app.bright_set_logged != code {
            app.bright_set_logged = code;
            log_line(
                app,
                if ok {
                    "亮度下发成功"
                } else {
                    "亮度下发失败：显示器拒绝了这次设置"
                },
            );
        }
    }
    changed
}

unsafe fn rebuild_lines(app: &mut App) {
    let Some(snap) = app.snapshot.take() else {
        return;
    };
    let probe = app
        .probe
        .lock()
        .ok()
        .map(|p| p.clone())
        .unwrap_or_default();
    // 面板自身的资源占用（用来确认没有超过 5%）
    let self_pid = std::process::id();
    let me = snap
        .usage
        .dynamic
        .all_processes
        .iter()
        .find(|p| p.pid == self_pid);
    let (net_dn_now, net_up_now) = app.hist.net_current();
    let (disk_r_now, disk_w_now) = app.hist.disk_current();
    app.peaks.observe("net", net_dn_now, net_up_now);
    app.peaks.observe("disk", disk_r_now, disk_w_now);
    for v in &snap.disks.volumes {
        let key = format!(
            "vol:{}",
            v.mount_point.trim_end_matches('\\').to_ascii_uppercase()
        );
        app.peaks.observe(
            &key,
            v.io.read_bytes_per_sec.unwrap_or(0.0),
            v.io.write_bytes_per_sec.unwrap_or(0.0),
        );
    }
    app.peaks.tick();

    let mut extra = Extra {
        volume: app.audio.as_ref().map(|_| app.volume),
        muted: app.muted,
        battery: app.battery,
        public_ip: probe.public_ip,
        wifi: probe.wifi,
        baidu_ms: probe.baidu_ms,
        baidu_error: probe.baidu_error,
        elevated: app.elevated,
        system: app.system,
        proc_scroll: app.proc_scroll,
        self_cpu: me.map(|p| p.cpu_percent_total),
        self_memory: me.map(|p| p.memory_bytes),
        top_memory_bytes: snap
            .usage
            .dynamic
            .all_processes
            .iter()
            .map(|p| p.memory_bytes)
            .max()
            .unwrap_or(0),
        peaks: &mut app.peaks,
    };
    app.lines = lines::build(&snap, &mut extra, &app.hist);
    app.snapshot = Some(snap);
}

unsafe fn set_volume(app: &mut App, v: f32) {
    let v = v.clamp(0.0, 1.0);
    let mute = v <= 0.005;
    if let Some(audio) = app.audio.as_ref() {
        audio.set(v, mute);
    }
    app.volume = v;
    app.muted = mute;
    log_line(app, &format!("设置音量 {:.0}%（静音 {mute}）", v * 100.0));
    render_vol(app);
    rebuild_lines(app);
    render_panel(app);
}

/// 亮度只在后台线程下发（笔记本 WMI 很慢），这里只更新界面与目标值。
unsafe fn set_brightness(app: &mut App, v: f32) {
    let v = v.clamp(0.0, 1.0);
    app.bright_level = v;
    let overlay = app
        .brightness
        .as_ref()
        .map(|b| b.is_overlay())
        .unwrap_or(false);
    if overlay {
        // 黑幕要窗口句柄，界面线程直接调：拖动时亮度是跟手的。
        let ok = set_dim(app, v);
        if let Some(b) = app.brightness.as_ref() {
            b.note_applied(v, ok);
        }
    } else if let Some(b) = app.brightness.as_ref() {
        b.set(v);
    }
    log_line(app, &format!("设置亮度 {:.0}%", v * 100.0));
    render_bright(app);
}

/// 软件调光：按亮度调整全屏黑幕的透明度，100% 时直接隐藏黑幕。
unsafe fn set_dim(app: &mut App, v: f32) -> bool {
    if app.dim.is_null() {
        return false;
    }
    let alpha = ((1.0 - v.clamp(0.0, 1.0)) * DIM_MAX_ALPHA).round() as u8;
    if alpha == 0 {
        ShowWindow(app.dim, SW_HIDE);
        return true;
    }
    SetLayeredWindowAttributes(app.dim, 0, alpha, LWA_ALPHA);
    SetWindowPos(
        app.dim,
        HWND_TOPMOST,
        0,
        0,
        app.screen_w,
        app.screen_h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    true
}

/// 按屏幕纵坐标设置某条边条的值：1 = 音量，2 = 亮度。
unsafe fn apply_bar(app: &mut App, target: u8, y: i32) {
    let v = bar_value_at(app, y);
    if target == 1 {
        set_volume(app, v);
    } else if target == 2 {
        set_brightness(app, v);
    }
}

unsafe fn confirm_box(title: &str, text: &str) -> bool {
    let t = wide_nul(title);
    let x = wide_nul(text);
    MessageBoxW(
        null_mut(),
        x.as_ptr(),
        t.as_ptr(),
        MB_YESNO | MB_ICONWARNING | MB_TOPMOST,
    ) == IDYES
}

unsafe fn info_box(title: &str, text: &str) {
    let t = wide_nul(title);
    let x = wide_nul(text);
    MessageBoxW(
        null_mut(),
        x.as_ptr(),
        t.as_ptr(),
        MB_OK | MB_ICONINFORMATION | MB_TOPMOST,
    );
}

fn hit_test(app: &App, x: i32, y: i32) -> Option<Action> {
    app.layout
        .hits
        .iter()
        .find(|h| h.contains(x, y))
        .map(|h| h.action.clone())
}

/// 动作的短名字：写进日志，排查"点了没反应"时一眼能看出命中了什么。
fn action_name(a: Option<&Action>) -> &'static str {
    match a {
        None => "无",
        Some(Action::Shutdown) => "关机",
        Some(Action::Sleep) => "睡眠",
        Some(Action::MonitorOff) => "关屏",
        Some(Action::Cleanup) => "清理",
        Some(Action::ToggleFreezeAll) => "整机冻结/解冻",
        Some(Action::ToggleFreezeProc { .. }) => "冻结/解冻程序",
        Some(Action::OpenDisk(_)) => "打开磁盘",
        Some(Action::OpenProcManager { .. }) => "打开资源管理器",
        Some(Action::ForceKill { .. }) => "强制关闭",
        Some(Action::Elevate) => "提权",
        Some(Action::PowerPlan) => "电源计划",
        Some(Action::FxSelect(_)) => "特效方案",
        Some(Action::FxIntensity) => "特效强度",
        Some(Action::FxSpeed) => "特效速度",
        Some(Action::FxOpen) => "打开特效设置",
        Some(Action::FxClose) => "关闭特效设置",
        Some(Action::FxPalette) => "积木配色",
        Some(Action::FxPlace) => "积木位置",
        Some(Action::FxSize) => "积木尺寸",
    }
}

/// 找到 Argus 的主窗口。Argus 关闭到托盘时窗口可能只是隐藏（仍保留正常尺寸），
/// 因此不能只按“可见 + 标题包含 Argus”查找；优先在 Argus 进程中找面积足够大的顶层窗口。
unsafe fn find_argus_window() -> Option<HWND> {
    struct Search {
        pids: HashSet<u32>,
        visible: Option<(HWND, i64)>,
        hidden: Option<(HWND, i64)>,
    }

    unsafe extern "system" fn cb(hwnd: HWND, l: LPARAM) -> windows_sys::core::BOOL {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let search = &mut *(l as *mut Search);
        if !search.pids.contains(&pid) {
            return 1;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return 1;
        }
        let w = (rect.right - rect.left) as i64;
        let h = (rect.bottom - rect.top) as i64;
        // 跳过 IME、0x0 消息窗和 16x16 辅助窗，只认正常内容窗口。
        if w < 400 || h < 300 {
            return 1;
        }
        let area = w * h;
        let slot = if IsWindowVisible(hwnd) != 0 {
            &mut search.visible
        } else {
            &mut search.hidden
        };
        if slot.map(|(_, old)| area > old).unwrap_or(true) {
            *slot = Some((hwnd, area));
        }
        1
    }

    let mut pids = HashSet::new();
    let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if !snap.is_null() {
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let len = entry
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.eq_ignore_ascii_case("argus.exe") || name.eq_ignore_ascii_case("taskmgr.exe") {
                pids.insert(entry.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
    }

    let mut search = Search {
        pids,
        visible: None,
        hidden: None,
    };
    if !search.pids.is_empty() {
        EnumWindows(Some(cb), &mut search as *mut Search as isize);
    }
    search.visible.map(|(h, _)| h).or_else(|| search.hidden.map(|(h, _)| h))
}

/// 打开外部资源管理器并置前；不改变用户设置的窗口尺寸或最大化状态。
///
/// 接收裸指针而不是 `&mut App`：函数内部会等待窗口出现并可能弹模态框，
/// 模态循环会重新进入 `wnd_proc`，那时不能再持有第二个 `&mut App`。
unsafe fn open_proc_manager(app: *mut App, pid: u32, name: &str) {
    let argus = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("Argus.exe")))
        .filter(|p| p.exists());

    let mut hwnd = find_argus_window();
    if hwnd.is_none() {
        let result = match &argus {
            // 带定位参数：补丁版 Argus 会直接跳到这个进程（未打补丁的版本会忽略它）。
            Some(path) => {
                power::launch_program_args(&path.to_string_lossy(), &format!("--reveal-pid {pid}"))
            }
            None => power::launch_program("taskmgr.exe"),
        };
        if let Err(e) = result {
            log_line(&mut *app, &e);
            info_box("打开资源管理器失败", &e);
            return;
        }
        // 等它的窗口出现
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(100));
            hwnd = find_argus_window();
            if hwnd.is_some() {
                break;
            }
        }
    }

    let Some(h) = hwnd else {
        log_line(&mut *app, "资源管理器窗口未出现");
        return;
    };
    // 最小化时恢复；关闭到托盘导致的隐藏窗口直接显示。
    // 普通/最大化窗口保持原尺寸与位置，绝不改成窄条。
    if IsIconic(h) != 0 {
        ShowWindow(h, SW_RESTORE);
    } else if IsWindowVisible(h) == 0 {
        ShowWindow(h, SW_SHOW);
    }
    SetWindowPos(
        h,
        HWND_TOP,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
    );
    SetForegroundWindow(h);
    let mut rect = RECT::default();
    let size = if GetWindowRect(h, &mut rect) != 0 {
        format!(
            "{}x{} @({},{})",
            rect.right - rect.left,
            rect.bottom - rect.top,
            rect.left,
            rect.top
        )
    } else {
        "尺寸未知".to_string()
    };
    log_line(
        &mut *app,
        &format!("已打开资源管理器并置前（{name}，PID {pid}，{size}）"),
    );
}

/// 一键提权：当前进程退出，改用更高权限重新拉起自己。
///
/// - 普通用户：ShellExecute `runas` 弹 UAC，用户用鼠标点"是"后新进程以管理员启动，
///   新进程启动时按既有逻辑自动继续升到 SYSTEM；
/// - 已是管理员：直接复制交互会话 winlogon 的 SYSTEM 令牌，失败则退到计划任务方案。
///
/// 提权完成后，鼠标钩子、键盘与进程管理等所有操作都跑在系统最高权限下。
unsafe fn elevate_self(app: *mut App) {
    if (*app).system {
        info_box("权限", "面板已经以 SYSTEM（系统最高权限）运行。");
        return;
    }
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    args.retain(|a| a != "--no-elevate" && a != "--no-system" && a != "--system");
    let result = if (*app).elevated {
        args.push("--system".to_string());
        match power::relaunch_as_system(&args) {
            Ok(()) => Ok(()),
            Err(e) => {
                log_line(&mut *app, &format!("令牌提权失败，改用计划任务：{e}"));
                power::relaunch_as_system_task(&args)
            }
        }
    } else {
        power::relaunch_elevated(&args)
    };
    match result {
        Ok(()) => {
            log_line(&mut *app, "已请求提权：正在以更高权限重新启动面板");
            // 新实例启动后会结束旧实例；这里主动退出，避免两个面板并存。
            PostQuitMessage(0);
        }
        Err(e) => {
            log_line(&mut *app, &format!("提权失败：{e}"));
            info_box("提权失败", &e);
        }
    }
}

/// 一个电源方案（GUID + 友好名 + 是否当前生效）。
struct PowerScheme {
    guid: windows_sys::core::GUID,
    name: String,
    active: bool,
}

fn guid_eq(a: &windows_sys::core::GUID, b: &windows_sys::core::GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

/// 枚举本机所有电源方案。走 powrprof API 而不是 `powercfg /list`：
/// 后者输出是控制台代码页（中文系统是 GBK），解析中文名会乱码。
/// 出错时把错误码带出来，方便定位。
fn list_power_schemes() -> Result<Vec<PowerScheme>, String> {
    use windows_sys::Win32::System::Power::{ACCESS_SCHEME, PowerEnumerate, PowerGetActiveScheme};
    let mut out = Vec::new();
    unsafe {
        let mut active: *mut windows_sys::core::GUID = null_mut();
        let active_err = PowerGetActiveScheme(null_mut(), &mut active);
        let active_guid = if active_err == 0 && !active.is_null() {
            let g = *active;
            LocalFree(active as _);
            Some(g)
        } else {
            None
        };
        let mut index = 0u32;
        loop {
            let mut guid: windows_sys::core::GUID = std::mem::zeroed();
            let mut size = size_of::<windows_sys::core::GUID>() as u32;
            let err = PowerEnumerate(
                null_mut(),
                null(),
                null(),
                ACCESS_SCHEME,
                index,
                &mut guid as *mut _ as *mut u8,
                &mut size,
            );
            // ERROR_NO_MORE_ITEMS(259) 是正常的结束标志；其它错误要报出来。
            if err != 0 {
                if err != 259 {
                    return Err(format!(
                        "PowerEnumerate 第 {index} 项失败，错误码 {err}（当前方案错误码 {active_err}）"
                    ));
                }
                break;
            }
            index += 1;
            let name = read_scheme_name(&guid);
            let active = active_guid.as_ref().map(|a| guid_eq(a, &guid)).unwrap_or(false);
            out.push(PowerScheme { guid, name, active });
        }
    }
    Ok(out)
}

/// 读方案的中文友好名（UTF-16）。
fn read_scheme_name(guid: &windows_sys::core::GUID) -> String {
    use windows_sys::Win32::System::Power::PowerReadFriendlyName;
    unsafe {
        let mut size = 0u32;
        PowerReadFriendlyName(null_mut(), guid, null(), null(), null_mut(), &mut size);
        if size == 0 {
            return String::new();
        }
        let mut buf = vec![0u8; size as usize];
        if PowerReadFriendlyName(null_mut(), guid, null(), null(), buf.as_mut_ptr(), &mut size)
            != 0
        {
            return String::new();
        }
        let u16s: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let end = u16s.iter().position(|c| *c == 0).unwrap_or(u16s.len());
        String::from_utf16_lossy(&u16s[..end])
    }
}

fn set_active_scheme(guid: &windows_sys::core::GUID) -> Result<(), String> {
    use windows_sys::Win32::System::Power::PowerSetActiveScheme;
    let err = unsafe { PowerSetActiveScheme(null_mut(), guid) };
    if err != 0 {
        return Err(format!("PowerSetActiveScheme 失败，错误码 {err}"));
    }
    Ok(())
}

/// 复制出 Windows 内置隐藏的「卓越性能」方案。
fn duplicate_ultimate_scheme() -> Result<(), String> {
    use windows_sys::Win32::System::Power::PowerDuplicateScheme;
    let src = windows_sys::core::GUID {
        data1: 0xe9a4_2b02,
        data2: 0xd5df,
        data3: 0x448d,
        data4: [0xaa, 0x00, 0x03, 0xf1, 0x47, 0x49, 0xeb, 0x61],
    };
    let mut dst: *mut windows_sys::core::GUID = null_mut();
    let err = unsafe { PowerDuplicateScheme(null_mut(), &src, &mut dst) };
    if err != 0 {
        return Err(format!("创建方案失败，错误码 {err}"));
    }
    if !dst.is_null() {
        unsafe { LocalFree(dst as _) };
    }
    Ok(())
}

/// 电源计划行：弹出方案列表，点哪项就切到哪项。
unsafe fn show_power_menu(app: *mut App, owner: HWND) {
    let schemes = match list_power_schemes() {
        Ok(list) if !list.is_empty() => list,
        Ok(_) => {
            log_line(&mut *app, "电源计划枚举结果为空");
            info_box("电源计划", "没有读到任何电源方案。");
            return;
        }
        Err(e) => {
            log_line(&mut *app, &format!("电源计划枚举失败：{e}"));
            info_box("电源计划", &e);
            return;
        }
    };
    let menu = CreatePopupMenu();
    for (i, s) in schemes.iter().enumerate() {
        let text = wide_nul(&s.name);
        let flags = if s.active {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        AppendMenuW(menu, flags, 1000 + i, text.as_ptr());
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    let extra = wide_nul("添加「卓越性能」方案");
    AppendMenuW(menu, MF_STRING, 2000, extra.as_ptr());

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(owner);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        owner,
        null(),
    );
    DestroyMenu(menu);

    if cmd >= 1000 && cmd < 1000 + schemes.len() as i32 {
        let s = &schemes[(cmd - 1000) as usize];
        match set_active_scheme(&s.guid) {
            Ok(()) => log_line(&mut *app, &format!("已切换电源计划：{}", s.name)),
            Err(e) => {
                log_line(&mut *app, &format!("切换电源计划失败：{e}"));
                info_box("切换电源计划失败", &e);
            }
        }
    } else if cmd == 2000 {
        match duplicate_ultimate_scheme() {
            Ok(()) => {
                log_line(&mut *app, "已添加「卓越性能」电源方案");
                info_box("电源计划", "已添加「卓越性能」方案，再点一次电源计划即可选择。");
            }
            Err(e) => info_box("添加方案失败", &e),
        }
    }
    // 方案名由采集线程读注册表，下一次刷新自动更新；这里先重画一次。
    render_panel(&mut *app);
}

/// 特效设置界面：方案列表 + 强度 / 速度档位，复用面板的绘制与命中逻辑。
unsafe fn render_fx_settings(app: &mut App) {
    let Some(layer) = app.fx_layer.as_mut() else {
        return;
    };
    const NAMES: [&str; 10] = [
        "极光光带",
        "频谱柱",
        "声波曲线",
        "粒子流",
        "脉冲环",
        "星空闪烁",
        "液态波纹",
        "极光幕布",
        "律动方阵",
        "关闭",
    ];
    const LEVELS: [&str; 3] = ["弱", "中", "强"];
    const SPEEDS: [&str; 3] = ["慢", "中", "快"];
    let mut lines: Vec<Line> = Vec::with_capacity(16);
    lines.push(Line::section("音频特效 · 方案（可多选叠加）"));
    for (i, name) in NAMES.iter().enumerate() {
        let mark = if i == 9 {
            if app.cfg.fx_mask == 0 { "✓ 当前" } else { "" }
        } else if app.cfg.fx_mask & (1 << i) != 0 {
            "✓ 启用"
        } else {
            ""
        };
        lines.push(Line::fx_row(*name, mark, Action::FxSelect(i as u32)));
    }
    lines.push(Line::section("当前积木（点上面的方案切换）"));
    const PALETTES: [&str; 5] = ["极光", "暖色", "冰蓝", "彩虹", "霓虹"];
    let cur = app.fx_current.min(8) as usize;
    let pal = app.cfg.fx_palette.get(cur).copied().unwrap_or(0).min(4) as usize;
    lines.push(Line::fx_row(
        format!("{} · 配色", NAMES[cur]),
        PALETTES[pal],
        Action::FxPalette,
    ));
    const PLACES: [&str; 3] = ["底部", "居中", "顶部"];
    const SIZES: [&str; 3] = ["小", "中", "大"];
    let place = app.cfg.fx_place.get(cur).copied().unwrap_or(0).min(2) as usize;
    let size = app.cfg.fx_size.get(cur).copied().unwrap_or(1).min(2) as usize;
    lines.push(Line::fx_row("位置", PLACES[place], Action::FxPlace));
    lines.push(Line::fx_row("尺寸", SIZES[size], Action::FxSize));
    lines.push(Line::section("参数"));
    lines.push(Line::fx_row(
        "强度",
        LEVELS[app.cfg.fx_intensity.min(2) as usize],
        Action::FxIntensity,
    ));
    lines.push(Line::fx_row(
        "速度",
        SPEEDS[app.cfg.fx_speed.min(2) as usize],
        Action::FxSpeed,
    ));
    lines.push(Line::fx_row("关闭设置", "", Action::FxClose));
    let layout = render::draw_panel(
        layer,
        &lines,
        0.94,
        0.55,
        app.cfg.rgb(),
        app.cfg.bar_rgb(),
        app.cfg.font_size,
        false,
        false,
    );
    app.fx_layout = layout;
}

/// 打开 / 关闭特效设置界面（独立窗口，居中、置顶）。
unsafe fn toggle_fx_settings(app: *mut App) {
    let app = &mut *app;
    if app.fx_win.is_null() || app.fx_layer.is_none() {
        return;
    }
    if app.fx_open {
        ShowWindow(app.fx_win, SW_HIDE);
        app.fx_open = false;
        return;
    }
    let w = 360;
    let h = 580;
    let x = ((app.screen_w - w) / 2).max(0);
    let y = ((app.screen_h - h) / 3).max(0);
    if let Some(layer) = app.fx_layer.as_mut() {
        layer.resize(x, y, w, h);
    }
    SetWindowPos(
        app.fx_win,
        HWND_TOPMOST,
        x,
        y,
        w,
        h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    render_fx_settings(app);
    app.fx_open = true;
}

unsafe fn handle_action(app: *mut App, action: Action) {
    match action {
        Action::Shutdown => {
            if confirm_box("关机", "确定要关机吗？\n未保存的工作将会丢失。") {
                match power::shutdown() {
                    Ok(()) => log_line(&mut *app, "已发送关机指令"),
                    Err(e) => {
                        log_line(&mut *app, &e);
                        info_box("关机失败", &e);
                    }
                }
            }
        }
        Action::Sleep => match power::sleep() {
            Ok(()) => log_line(&mut *app, "已发送睡眠指令"),
            Err(e) => {
                log_line(&mut *app, &e);
                info_box("睡眠失败", &e);
            }
        },
        Action::MonitorOff => match power::monitor_off() {
            Ok(()) => log_line(&mut *app, "已发送关屏指令"),
            Err(e) => {
                log_line(&mut *app, &e);
                info_box("关闭屏幕失败", &e);
            }
        },
        Action::OpenDisk(path) => match power::open_path(&path) {
            Ok(()) => log_line(&mut *app, &format!("已打开 {path}")),
            Err(e) => {
                log_line(&mut *app, &e);
                info_box("打开磁盘失败", &e);
            }
        },
        Action::OpenProcManager { pid, name } => open_proc_manager(app, pid, &name),
        Action::Elevate => elevate_self(app),
        Action::PowerPlan => show_power_menu(app, (*app).panel),
        Action::FxOpen => toggle_fx_settings(app),
        Action::FxClose => {
            if (*app).fx_open {
                ShowWindow((*app).fx_win, SW_HIDE);
                (*app).fx_open = false;
            }
        }
        Action::FxSelect(kind) => {
            // 9 = 全部关闭；其余为开关切换（可多选叠加）。
            if kind >= 9 {
                (*app).cfg.fx_mask = 0;
                (*app).cfg.fx_kind = 9;
            } else {
                (*app).cfg.fx_mask ^= 1 << kind;
                (*app).cfg.fx_kind = if (*app).cfg.fx_mask == 0 { 9 } else { kind };
            }
            (*app).cfg.sanitize();
            (*app).cfg.save();
            if kind < 9 {
                (*app).fx_current = kind;
            }
            log_line(&mut *app, &format!("特效开关位图 = {:010b}", (*app).cfg.fx_mask));
            render_fx_settings(&mut *app);
        }
        Action::FxPalette => {
            let app = &mut *app;
            let cur = app.fx_current.min(8) as usize;
            if cur < app.cfg.fx_palette.len() {
                let next = (app.cfg.fx_palette[cur] + 1) % 5;
                app.cfg.fx_palette[cur] = next;
            }
            app.cfg.sanitize();
            app.cfg.save();
            render_fx_settings(app);
        }
        Action::FxPlace => {
            let app = &mut *app;
            let cur = app.fx_current.min(8) as usize;
            if cur < app.cfg.fx_place.len() {
                let next = (app.cfg.fx_place[cur] + 1) % 3;
                app.cfg.fx_place[cur] = next;
            }
            app.cfg.sanitize();
            app.cfg.save();
            render_fx_settings(app);
        }
        Action::FxSize => {
            let app = &mut *app;
            let cur = app.fx_current.min(8) as usize;
            if cur < app.cfg.fx_size.len() {
                let next = (app.cfg.fx_size[cur] + 1) % 3;
                app.cfg.fx_size[cur] = next;
            }
            app.cfg.sanitize();
            app.cfg.save();
            render_fx_settings(app);
        }
        Action::FxIntensity => {
            (*app).cfg.fx_intensity = ((*app).cfg.fx_intensity + 1) % 3;
            (*app).cfg.save();
            render_fx_settings(&mut *app);
        }
        Action::FxSpeed => {
            (*app).cfg.fx_speed = ((*app).cfg.fx_speed + 1) % 3;
            (*app).cfg.save();
            render_fx_settings(&mut *app);
        }
        Action::ForceKill {
            pid,
            name,
            path,
            start_time_unix,
        } => force_kill_process(app, pid, &name, path.as_deref(), start_time_unix),
        Action::Cleanup => run_cleanup(app),
        Action::ToggleFreezeAll => {
            let was = freeze::global_frozen();
            let (ok, errs) = if was {
                freeze::unfreeze_all()
            } else {
                freeze::freeze_all()
            };
            let verb = if was {
                "已解冻全部程序"
            } else {
                "已冻结整台电脑的其它程序"
            };
            let suffix = if errs.is_empty() {
                String::new()
            } else {
                format!("；部分失败：{errs}")
            };
            log_line(&mut *app, &format!("{verb}（{ok} 个进程{suffix}）"));
            (*app).subtitle.redraw();
            rebuild_lines(&mut *app);
            render_panel(&mut *app);
        }
        Action::ToggleFreezeProc { pid, name } => {
            let was = freeze::is_frozen(pid);
            let (ok, errs) = if was {
                freeze::unfreeze_pids(&[pid])
            } else {
                freeze::freeze_pids(&[pid])
            };
            let verb = if was { "已解冻" } else { "已冻结" };
            let suffix = if errs.is_empty() {
                String::new()
            } else {
                format!("；{errs}")
            };
            log_line(
                &mut *app,
                &format!("{verb} {name}（PID {pid}，{ok} 个{suffix}）"),
            );
            (*app).subtitle.redraw();
            rebuild_lines(&mut *app);
            render_panel(&mut *app);
        }
    }
}

/// 进程行右侧的强制关闭：二次确认 → 身份核验 → 以面板当前权限结束 → 审计。
unsafe fn force_kill_process(
    app: *mut App,
    pid: u32,
    name: &str,
    path: Option<&str>,
    start_time_unix: u64,
) {
    let who = if (*app).system {
        "SYSTEM"
    } else if (*app).elevated {
        "管理员"
    } else {
        "当前用户"
    };
    let text = format!(
        "确定要强制结束 {name}（PID {pid}）吗？\n未保存的数据会丢失，且无法恢复。\n\n该操作以 {who} 权限执行。"
    );
    if !confirm_box("强制关闭", &text) {
        log_line(&mut *app, &format!("已取消强制关闭 {name}（PID {pid}）"));
        return;
    }
    match cleanup_ui::force_kill(pid, name, path, start_time_unix) {
        Ok(()) => {
            cleanup_ui::append_force_kill_audit(pid, name, true, "");
            log_line(&mut *app, &format!("已强制结束 {name}（PID {pid}）"));
        }
        Err(e) => {
            cleanup_ui::append_force_kill_audit(pid, name, false, &e);
            log_line(&mut *app, &format!("强制结束 {name}（PID {pid}）失败: {e}"));
            info_box("强制关闭失败", &e);
        }
    }
    // 立刻重排一次，让被结束的进程从列表里消失（下一帧快照会给出最终状态）。
    rebuild_lines(&mut *app);
    render_panel(&mut *app);
}

/// 清理入口：先用标志锁住整个扫描 + 对话框 + 执行过程，禁止重入。
unsafe fn run_cleanup(app: *mut App) {
    if (*app).cleanup_running {
        return;
    }
    (*app).cleanup_running = true;
    run_cleanup_inner(app);
    (*app).cleanup_running = false;
}

/// 清理：扫描当前进程快照，显示摘要，二次确认后只执行默认安全的后台项。
unsafe fn run_cleanup_inner(app: *mut App) {
    let plan = {
        let Some(snap) = (*app).snapshot.as_ref() else {
            info_box("一键清理", "进程数据尚未就绪，请稍后再试。");
            return;
        };
        let foreground = unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
            pid
        };
        let protected = crate::cleanup::related_work_pids(
            &snap.usage.dynamic.all_processes,
            &[foreground, unsafe { GetCurrentProcessId() }],
        );
        let session = cleanup_ui::current_session_id();
        let services = cleanup_ui::service_pids();
        cleanup_ui::plan_from_processes(
            &snap.usage.dynamic.all_processes,
            GetCurrentProcessId(),
            &protected,
            session,
            &services,
        )
    };
    if plan.suggested_count == 0 {
        // 没有可执行的建议项时直接给摘要，避免弹出只含“需确认·不执行”的清单死胡同。
        info_box(
            "一键清理",
            &format!(
                "没有可自动结束的建议项。\n需确认 {} 项 · 已保护 {} 项。\n\n浏览器、IDE、通讯、安全软件、远程控制和系统组件不会被自动结束。",
                plan.confirm_count, plan.protected_count
            ),
        );
        cleanup_ui::append_audit(&plan, &Default::default(), "dry-run");
        return;
    }
    let (selected, cancelled) = match cleanup_dialog::show_modal(&plan) {
        cleanup_dialog::ModalOutcome::Confirmed(selected) => (selected, None),
        cleanup_dialog::ModalOutcome::Cancelled(checked) => (HashSet::new(), Some(checked)),
    };
    if let Some(checked) = cancelled {
        let mut report = crate::cleanup::CleanupReport::default();
        report.cancelled = checked.into_iter().collect();
        cleanup_ui::append_audit(&plan, &report, "cancelled");
        log_line(&mut *app, "用户取消清理");
        return;
    }
    if selected.is_empty() {
        let mut report = crate::cleanup::CleanupReport::default();
        report.cancelled = plan
            .items
            .iter()
            .filter(|i| i.class == crate::cleanup::CleanupClass::Suggested)
            .map(|i| i.pid)
            .collect();
        cleanup_ui::append_audit(&plan, &report, "cancelled");
        log_line(&mut *app, "未选择清理项");
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let report = cleanup_ui::execute(&plan, &selected, false);
        cleanup_ui::append_audit(&plan, &report, "confirmed");
        let _ = tx.send(report);
    });
    // 执行通常 <1 秒；窗口程序最多等待数秒。期间不阻塞消息循环与实时绘制。
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut quit_received = false;
    loop {
        while let Ok(snap) = (*app).rx.try_recv() {
            (*app).hist.push(&snap);
            (*app).snapshot = Some(snap);
        }
        rebuild_lines(&mut *app);
        render_panel(&mut *app);
        if let Ok(report) = rx.try_recv() {
            let freed = report.estimated_memory_bytes as f64 / 1_048_576.0;
            let skipped = report
                .skipped
                .iter()
                .filter(|(_, reason)| reason != "未选中")
                .count();
            let msg = format!(
                "已结束 {} 个进程 · 失败 {} 个 · 跳过 {} 个\n估算释放 {:.0} MB\n\n日志：{}",
                report.closed.len(),
                report.failed.len(),
                skipped,
                freed,
                cleanup_ui::audit_path().display()
            );
            log_line(&mut *app, &msg.replace('\n', " | "));
            info_box("清理完成", &msg);
            break;
        }
        if Instant::now() >= deadline {
            info_box("清理仍在进行", "清理在后台继续，结果会写入 cleanup.log。");
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            if msg.message == WM_QUIT {
                quit_received = true;
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if quit_received {
            // 取到退出消息立即结束等待，不再拖到 45 秒超时。
            break;
        }
    }
    // 标志由 run_cleanup 统一复位；这里只处理被内层循环取走的退出消息。
    if quit_received {
        // WM_QUIT 已被内层循环取出，必须重新投递，否则主消息循环无法退出。
        PostQuitMessage(0);
    }
}

unsafe fn show_menu(app: *mut App, owner: HWND) {
    let menu = CreatePopupMenu();
    let items: [(usize, &str); 23] = [
        (CMD_TOGGLE, if (*app).cfg.visible { "隐藏面板" } else { "显示面板" }),
        (0, ""),
        (CMD_FONT_UP, "字体放大"),
        (CMD_FONT_DOWN, "字体缩小"),
        (CMD_OPACITY_UP, "透明度 +"),
        (CMD_OPACITY_DOWN, "透明度 −"),
        (0, ""),
        (CMD_COLOR_BLUE, "颜色：蓝"),
        (CMD_COLOR_CYAN, "颜色：青"),
        (CMD_COLOR_VIOLET, "颜色：紫"),
        (CMD_COLOR_WHITE, "颜色：白"),
        (CMD_COLOR_PICK, "颜色：自定义…"),
        (0, ""),
        (CMD_SIDE_LEFT, "位置：左侧"),
        (CMD_SIDE_RIGHT, "位置：右侧"),
        (0, ""),
        (CMD_INTERVAL_1S, "刷新间隔：1 秒"),
        (CMD_INTERVAL_2S, "刷新间隔：2 秒"),
        (CMD_INTERVAL_5S, "刷新间隔：5 秒"),
        (CMD_LHM, "传感器：选择 LibreHardwareMonitor…"),
        (CMD_ELEVATE, "权限：一键提权到 SYSTEM"),
        (CMD_FX, "音频特效设置…"),
        (CMD_EXIT, "退出"),
    ];
    for (id, text) in items {
        if id == 0 {
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
        } else {
            let w = wide_nul(text);
            AppendMenuW(menu, MF_STRING, id, w.as_ptr());
        }
    }

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(owner);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        owner,
        null(),
    );
    DestroyMenu(menu);
    if cmd > 0 {
        handle_command(app, cmd as usize);
    }
}

unsafe fn handle_command(app: *mut App, cmd: usize) {
    match cmd {
        CMD_TOGGLE => {
            (*app).cfg.visible = !(*app).cfg.visible;
            if (*app).cfg.visible {
                ShowWindow((*app).panel, SW_SHOW);
                render_panel(&mut *app);
            } else {
                ShowWindow((*app).panel, SW_HIDE);
            }
        }
        CMD_FONT_UP => (*app).cfg.font_size += 1.0,
        CMD_FONT_DOWN => (*app).cfg.font_size -= 1.0,
        CMD_OPACITY_UP => (*app).cfg.opacity += 0.05,
        CMD_OPACITY_DOWN => (*app).cfg.opacity -= 0.05,
        CMD_COLOR_BLUE => (*app).cfg.set_rgb(0x4D, 0xA3, 0xFF),
        CMD_COLOR_CYAN => (*app).cfg.set_rgb(0x39, 0xD0, 0xFF),
        CMD_COLOR_VIOLET => (*app).cfg.set_rgb(0xB4, 0x8C, 0xFF),
        CMD_COLOR_WHITE => (*app).cfg.set_rgb(0xF0, 0xF6, 0xFF),
        CMD_COLOR_PICK => {
            let mut custom = [0u32; 16];
            let mut cc: CHOOSECOLORW = std::mem::zeroed();
            cc.lStructSize = size_of::<CHOOSECOLORW>() as u32;
            cc.hwndOwner = (*app).panel;
            cc.rgbResult = (*app).cfg.colorref();
            cc.lpCustColors = custom.as_mut_ptr();
            cc.Flags = CC_RGBINIT | CC_FULLOPEN;
            if ChooseColorW(&mut cc) != 0 {
                (*app).cfg.set_from_colorref(cc.rgbResult);
            }
        }
        CMD_SIDE_LEFT => (*app).cfg.side = Side::Left,
        CMD_SIDE_RIGHT => (*app).cfg.side = Side::Right,
        CMD_INTERVAL_1S => {
            (*app).cfg.interval_ms = 1000;
            (*app).interval.store(1000, Ordering::Relaxed);
        }
        CMD_INTERVAL_2S => {
            (*app).cfg.interval_ms = 2000;
            (*app).interval.store(2000, Ordering::Relaxed);
        }
        CMD_INTERVAL_5S => {
            (*app).cfg.interval_ms = 5000;
            (*app).interval.store(5000, Ordering::Relaxed);
        }
        CMD_LHM => {
            let mut file = vec![0u16; 1024];
            let filter: Vec<u16> = "LibreHardwareMonitor.exe\0LibreHardwareMonitor.exe\0程序 (*.exe)\0*.exe\0\0"
                .encode_utf16()
                .collect();
            let title = power::wide_nul("选择 Program Files 中已签名的 LibreHardwareMonitor.exe");
            let mut ofn: OPENFILENAMEW = std::mem::zeroed();
            ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
            ofn.hwndOwner = (*app).panel;
            ofn.lpstrFilter = filter.as_ptr();
            ofn.lpstrFile = file.as_mut_ptr();
            ofn.nMaxFile = file.len() as u32;
            ofn.lpstrTitle = title.as_ptr();
            ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
            if GetOpenFileNameW(&mut ofn) != 0 {
                let len = file.iter().position(|c| *c == 0).unwrap_or(file.len());
                let path = String::from_utf16_lossy(&file[..len]);
                let p = std::path::Path::new(&path);
                match crate::lhm::launch(p) {
                    Ok(()) => {
                        (*app).cfg.lhm_path = Some(path);
                        info_box("传感器", "LibreHardwareMonitor 已启动；稍候温度/电压/功耗会自动出现。");
                    }
                    Err(e) => info_box("传感器启动失败", &e),
                }
            }
        }
        CMD_ELEVATE => {
            elevate_self(app);
            return;
        }
        CMD_FX => {
            toggle_fx_settings(app);
            return;
        }
        CMD_EXIT => {
            PostQuitMessage(0);
            return;
        }
        _ => return,
    }

    (*app).cfg.sanitize();
    (*app).cfg.save();
    layout(&mut *app);
}

/// 低级鼠标钩子：边条改成"右键触发、左键穿透"后，边条窗口本身必须完全穿透，
/// 只能靠钩子在系统层面截获右键；左键一律不拦截，交给下面的窗口正常处理。
unsafe extern "system" fn mouse_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let app_ptr = HOOK_APP.load(Ordering::Relaxed);
        if !app_ptr.is_null() {
            let ms = &*(l as *const MSLLHOOKSTRUCT);
            let msg = w as u32;
            if bar_event_for(app_ptr, msg, ms.pt) {
                let packed = ((ms.pt.x & 0xFFFF) | ((ms.pt.y & 0xFFFF) << 16)) as isize;
                PostMessageW((*app_ptr).panel, WM_BAR, w, packed);
                // 只有右键需要吞掉（否则桌面菜单会弹出来）。移动事件必须放行：
                // 吞掉之后鼠标悬在边条上时下面的窗口收不到移动消息，鼠标就像被吸住。
                if msg == WM_RBUTTONDOWN || msg == WM_RBUTTONUP {
                    return 1;
                }
            }
        }
    }
    CallNextHookEx(null_mut(), code, w, l)
}

/// 这次鼠标事件是否与边条有关（落在命中区里，或正在拖动）。
unsafe fn bar_event_for(app: *const App, msg: u32, pt: POINT) -> bool {
    let a = &*app;
    match msg {
        WM_RBUTTONDOWN | WM_RBUTTONUP => a.drag_target != 0 || bar_at(a, pt) != 0,
        // 移动事件只在"进出命中区"或"拖动中"时才需要处理，避免每个移动都发消息。
        WM_MOUSEMOVE => a.drag_target != 0 || bar_at(a, pt) != 0 || a.hover_vol || a.hover_bright,
        _ => false,
    }
}

/// 处理钩子转发过来的边条事件（右键按下 / 拖动 / 松开）。
unsafe fn handle_bar_event(app: *mut App, msg: u32, l: LPARAM) {
    let x = (l & 0xFFFF) as i16 as i32;
    let y = ((l >> 16) & 0xFFFF) as i16 as i32;
    let which = bar_at(&*app, POINT { x, y });
    match msg {
        WM_RBUTTONDOWN => {
            if which == 0 {
                return;
            }
            if which == 1 && (*app).audio.is_none() {
                return;
            }
            if which == 2
                && (*app)
                    .brightness
                    .as_ref()
                    .and_then(|b| b.value())
                    .is_none()
            {
                return;
            }
            (*app).drag_target = which;
            (*app).last_drag_set = Instant::now();
            apply_bar(&mut *app, which, y);
            show_bar_popup(app, which, x, y);
        }
        WM_MOUSEMOVE => {
            let drag = (*app).drag_target;
            if drag != 0 {
                if (*app).last_drag_set.elapsed() >= Duration::from_millis(33) {
                    // 拖动时鼠标消息很密集：限制到约 30 次/秒，避免每个消息都全屏重排。
                    (*app).last_drag_set = Instant::now();
                    apply_bar(&mut *app, drag, y);
                    show_bar_popup(app, drag, x, y);
                }
                return;
            }
            let hv = which == 1;
            let hb = which == 2;
            if hv != (*app).hover_vol || hb != (*app).hover_bright {
                // 边条不再随悬停变粗，所以这里不用重画，只在离开时收起提示框。
                (*app).hover_vol = hv;
                (*app).hover_bright = hb;
                if !hv && !hb {
                    hide_popup(&mut *app);
                }
            }
            if hv || hb {
                show_bar_popup(app, which, x, y);
            }
        }
        WM_RBUTTONUP => {
            let drag = (*app).drag_target;
            if drag == 0 {
                return;
            }
            // 松手时按最终位置再设一次，保证拖动被节流后数值仍然准确。
            apply_bar(&mut *app, drag, y);
            (*app).drag_target = 0;
            (*app).hover_vol = which == 1;
            (*app).hover_bright = which == 2;
            if which != 0 {
                show_bar_popup(app, which, x, y);
            } else {
                hide_popup(&mut *app);
            }
        }
        _ => {}
    }
}

unsafe fn show_bar_popup(app: *mut App, which: u8, x: i32, y: i32) {
    if which == 1 {
        show_popup(
            &mut *app,
            &format!("音量 {:.0}%", (*app).volume * 100.0),
            x,
            y,
            VOL_COLOR,
        );
    } else {
        show_popup(
            &mut *app,
            &format!("亮度 {:.0}%", (*app).bright_level * 100.0),
            x,
            y,
            BRIGHT_COLOR,
        );
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let app_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
    if app_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let app = &mut *app_ptr;

    match msg {
        WM_DATA => {
            // 后台线程有新的快照
            if hwnd == app.panel {
                let mut got = false;
                while let Ok(snap) = app.rx.try_recv() {
                    app.hist.push(&snap);
                    app.snapshot = Some(snap);
                    got = true;
                }
                if got {
                    app.frames = app.frames.wrapping_add(1);
                    // 字幕：每次新快照到达时重新评估该说哪一句。
                    if app.cfg.subtitle {
                        if let Some(snap) = app.snapshot.as_ref() {
                            let interval = app.frame_interval_ms;
                            let line = app.subtitle.observe(snap, interval);
                            if let Some(plain) = line {
                                log_line(app, &format!("字幕：{plain}"));
                            }
                        }
                    }
                    rebuild_lines(app);
                    render_panel(app);
                    // 窄条里的数值每秒刷新一次，避免 0.3 秒一跳看不清
                    let sec = chrono::Local::now().timestamp();
                    if sec != app.last_strip_second {
                        app.last_strip_second = sec;
                        render_strip(app);
                    }
                    if let Some(snap) = app.snapshot.as_ref() {
                        let gpu = snap
                            .gpus
                            .devices
                            .first()
                            .and_then(|g| g.gpu_usage_percent)
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "-".into());
                        let summary = format!(
                            "第 {} 帧 {} | CPU {:.1}% | 内存 {:.0}% | GPU {}% | 网络 ↓{:.0} ↑{:.0} B/s | 采集 {:.0} ms | 帧间隔 {:.1} ms（峰值 {:.0}）| {}",
                            app.frames,
                            snap.collected_at,
                            snap.cpu.usage_percent,
                            snap.memory.load_percent,
                            gpu,
                            snap.network.total_rx_bytes_per_sec,
                            snap.network.total_tx_bytes_per_sec,
                            snap.collect_duration_ms,
                            app.frame_interval_ms,
                            app.frame_interval_peak_ms,
                            snap.section_ms
                                .iter()
                                .map(|s| format!("{} {:.0}", s.name, s.ms))
                                .collect::<Vec<_>>()
                                .join(" ")
                        );
                        log_line(app, &summary);
                    }
                    if !app.dumped {
                        if let Some(path) = app.dump.clone() {
                            app.dumped = true;
                            match render::dump_bmp(&app.panel_layer, &path) {
                                Ok(()) => log_line(app, &format!("已导出面板位图: {path}")),
                                Err(e) => log_line(app, &format!("导出面板位图失败: {e}")),
                            }
                        }
                    }
                    if let Some((prefix, every)) = app.dump_every.clone() {
                        if every > 0 && app.frames % every == 0 {
                            let path = format!("{prefix}.{:04}.bmp", app.frames);
                            match render::dump_bmp(&app.panel_layer, &path) {
                                Ok(()) => log_line(app, &format!("已导出第 {} 帧: {path}", app.frames)),
                                Err(e) => log_line(app, &format!("导出面板位图失败: {e}")),
                            }
                        }
                    }
                    if !app.shot_done {
                        if let Some(path) = app.screenshot.clone() {
                            app.shot_done = true;
                            match render::dump_screen_bmp(&path) {
                                Ok(()) => log_line(app, &format!("已导出屏幕截图: {path}")),
                                Err(e) => log_line(app, &format!("导出屏幕截图失败: {e}")),
                            }
                        }
                    }
                }
            }
            0
        }
        WM_TIMER => {
            let mut panel_dirty = false;

            // 实测帧间隔：定时器目标是 50ms，系统一卡它就迟到。
            // 这是"到底卡不卡"最诚实的证据——指标再好看，只要这个值飙高就是真卡。
            let now = Instant::now();
            if let Some(prev) = app.last_frame_at {
                let dt = now.duration_since(prev).as_secs_f64() * 1000.0;
                app.frame_interval_ms = app.frame_interval_ms * 0.8 + dt * 0.2;
                app.frame_interval_peak_ms = app.frame_interval_peak_ms.max(dt);
            }
            app.last_frame_at = Some(now);
            if app.frame_peak_since.elapsed() >= Duration::from_secs(1) {
                app.frame_peak_since = now;
                app.frame_interval_peak_ms = 0.0;
            }

            // 音频设备晚于面板就绪时（开机 / 热插拔）持续重试，成功后音量条与电平表恢复。
            if app.audio.is_none() && ensure_audio(app) {
                render_bars(app);
                panel_dirty = true;
            }

            // 音量 / 电池每 200ms 轮询一次
            if app.last_poll.elapsed() >= Duration::from_millis(200) {
                app.last_poll = Instant::now();
                if poll_devices(app) {
                    render_bat(app);
                    render_bars(app);
                    panel_dirty = true;
                }
            }

            // 实时音频电平：快起慢落
            let peak = app.audio.as_ref().map(|a| a.peak()).unwrap_or(0.0);
            let level = peak.max(app.level * 0.72);
            if (level - app.level).abs() > 0.004 {
                app.level = level;
                render_vol(app);
            }
            // 光带 + 频谱：有声音才开采集线程，静音 3 秒后停掉（空闲零开销）。
            if level > 0.02 {
                app.spectrum.start();
            }
            app.spectrum.stop_if_idle(level);
            let bands = app.spectrum.bands();
            let bands_ref = bands.as_ref().map(|b| &b[..]);
            // 特效方案：位图 bit i = 方案 i 启用，可多选叠加；bit 0 是边缘极光光带。
            app.fx.mask = app.cfg.fx_mask;
            app.fx.intensity = app.cfg.fx_intensity;
            app.fx.speed = app.cfg.fx_speed;
            for (i, p) in app.cfg.fx_palette.iter().take(9).enumerate() {
                app.fx.palettes[i] = *p;
            }
            for (i, p) in app.cfg.fx_place.iter().take(9).enumerate() {
                app.fx.places[i] = *p;
            }
            for (i, p) in app.cfg.fx_size.iter().take(9).enumerate() {
                app.fx.sizes[i] = *p;
            }
            app.fx.render(app.level, bands_ref, 0.05);
            // 一句话状态字幕：内容由程序按规则自动拼接，不需要任何模型。
            app.subtitle.tick(0.05);
            if !app.cfg.subtitle {
                app.subtitle.mute();
            }
            // 字幕上的行内按钮：双击"强制关闭 / 打开目录"后在这里执行
            for action in app.subtitle.take_actions() {
                match action {
                    subtitle::SubtitleAction::KillApp { label, pids } => {
                        let (ok, errs) = power::force_kill_pids(&pids);
                        if errs.is_empty() {
                            log_line(app, &format!("字幕：已强制关闭「{label}」（{ok} 个进程）"));
                        } else {
                            log_line(
                                app,
                                &format!("字幕：强制关闭「{label}」成功 {ok} 个，失败 {errs}"),
                            );
                        }
                    }
                    subtitle::SubtitleAction::OpenFolder { path } => match power::open_path(&path)
                    {
                        Ok(()) => log_line(app, &format!("字幕：已打开目录 {path}")),
                        Err(e) => log_line(app, &format!("字幕：打开目录失败 {path}：{e}")),
                    },
                    subtitle::SubtitleAction::ToggleFreezeApp { label, pids } => {
                        let was = freeze::all_frozen(&pids);
                        let (ok, errs) = if was {
                            freeze::unfreeze_pids(&pids)
                        } else {
                            freeze::freeze_pids(&pids)
                        };
                        let verb = if was { "已解冻" } else { "已冻结" };
                        let suffix = if errs.is_empty() {
                            String::new()
                        } else {
                            format!("；{errs}")
                        };
                        log_line(
                            app,
                            &format!("字幕：{verb}「{label}」（{ok} 个进程{suffix}）"),
                        );
                        app.subtitle.redraw();
                        rebuild_lines(app);
                        render_panel(app);
                    }
                }
            }
            if let Some(glow) = app.glow.as_mut() {
                if app.cfg.fx_mask & 1 != 0 {
                    glow.update(app.level, bands_ref);
                } else {
                    glow.hide();
                }
            }

            // 时钟：秒变化时重排整屏
            let sec = chrono::Local::now().format("%H:%M:%S").to_string();
            if sec != app.last_second {
                app.last_second = sec;
                panel_dirty = true;
                // 任务栏图标会随打开/关闭程序移动：每秒重算一次空档，字幕自适应被挤到哪。
                let work = app.work;
                let px = app.panel_layer.x;
                let pw = app.panel_layer.w;
                app.subtitle.relayout(&work, px, pw);
                // 窄条里的数值每秒刷新一次
                let now_sec = chrono::Local::now().timestamp();
                if now_sec != app.last_strip_second {
                    app.last_strip_second = now_sec;
                    render_strip(app);
                }
            }

            if panel_dirty {
                rebuild_lines(app);
                render_panel(app);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((w >> 16) & 0xFFFF) as i16;
            let up = delta > 0;
            if hwnd == app.panel {
                // 滚轮坐标是屏幕坐标，换算成面板客户区坐标
                let sx = (l & 0xFFFF) as i16 as i32;
                let sy = ((l >> 16) & 0xFFFF) as i16 as i32;
                let cx = sx - app.panel_layer.x;
                let in_proc = app
                    .layout
                    .proc_area
                    .map(|(x, y, w, h)| cx >= x && cx < x + w && sy >= y && sy < y + h)
                    .unwrap_or(false);
                if in_proc {
                    // 进程区：滚轮像拨码盘一样翻看其余进程
                    if up {
                        app.proc_scroll = app.proc_scroll.saturating_sub(1);
                    } else {
                        app.proc_scroll += 1;
                    }
                    if let Some(snap) = app.snapshot.as_ref() {
                        let max = lines::process_total(snap).saturating_sub(lines::PROC_VISIBLE);
                        app.proc_scroll = app.proc_scroll.min(max);
                    }
                    rebuild_lines(app);
                    render_panel(app);
                } else {
                    let ctrl = (GetKeyState(VK_CONTROL as i32) as i32 & 0x8000) != 0;
                    if ctrl {
                        app.cfg.opacity += if up { 0.05 } else { -0.05 };
                    } else {
                        app.cfg.font_size += if up { 0.5 } else { -0.5 };
                    }
                    app.cfg.sanitize();
                    app.cfg.save();
                    render_panel(app);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            // 特效设置界面是独立窗口，命中区用它自己的布局。
            if hwnd == app.fx_win && !app.fx_win.is_null() {
                let x = (l & 0xFFFF) as i16 as i32;
                let y = ((l >> 16) & 0xFFFF) as i16 as i32;
                if let Some(action) = app
                    .fx_layout
                    .hits
                    .iter()
                    .find(|h| h.contains(x, y))
                    .map(|h| h.action.clone())
                {
                    handle_action(app_ptr, action);
                }
                return 0;
            }
            if hwnd == app.panel {
                let x = (l & 0xFFFF) as i16 as i32;
                let y = ((l >> 16) & 0xFFFF) as i16 as i32;
                let hit = hit_test(app, x, y);
                log_line(app, &format!("左键按下 ({x},{y}) → {}", action_name(hit.as_ref())));
                match hit {
                    // 打开磁盘 / 资源管理器是双击动作：自己按"时间 + 位置"判断双击，
                    // 不依赖 WM_LBUTTONDBLCLK —— 分层 + NOACTIVATE 窗口下它不一定送达。
                    Some(Action::OpenDisk(_)) | Some(Action::OpenProcManager { .. }) => {
                        let now = Instant::now();
                        let double = app.last_click.is_some_and(|(t, lx, ly)| {
                            now.duration_since(t) <= Duration::from_millis(500)
                                && (x - lx).abs() <= 4
                                && (y - ly).abs() <= 4
                        });
                        if double {
                            app.last_click = None;
                            app.last_dbl_trigger = Some(now);
                            if let Some(action) = hit {
                                handle_action(app_ptr, action);
                            }
                        } else {
                            app.last_click = Some((now, x, y));
                        }
                    }
                    None => {}
                    // 单击动作（电源、清理、强制关闭、权限、电源计划）立即执行。
                    Some(other) => {
                        app.last_click = None;
                        handle_action(app_ptr, other);
                    }
                }
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            if hwnd == app.panel {
                let x = (l & 0xFFFF) as i16 as i32;
                let y = ((l >> 16) & 0xFFFF) as i16 as i32;
                let hit = hit_test(app, x, y);
                log_line(app, &format!("系统双击 ({x},{y}) → {}", action_name(hit.as_ref())));
                // 面板自己已经判过双击并触发过的话，这里不再重复触发。
                let now = Instant::now();
                let recent = app
                    .last_dbl_trigger
                    .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(600));
                if !recent {
                    match hit {
                        Some(Action::OpenDisk(path)) => {
                            app.last_dbl_trigger = Some(now);
                            handle_action(app_ptr, Action::OpenDisk(path));
                        }
                        Some(Action::OpenProcManager { pid, name }) => {
                            app.last_dbl_trigger = Some(now);
                            open_proc_manager(app_ptr, pid, &name);
                        }
                        _ => {}
                    }
                }
            }
            0
        }
        // 边条的右键 / 拖动 / 悬停都由低级鼠标钩子转发过来（边条窗口本身完全穿透）。
        WM_BAR => {
            handle_bar_event(app_ptr, w as u32, l);
            0
        }
        WM_RBUTTONUP => {
            if hwnd == app.panel {
                let x = (l & 0xFFFF) as i16 as i32;
                let y = ((l >> 16) & 0xFFFF) as i16 as i32;
                // 权限行右键 = 一键提权；其余位置照旧弹右键菜单。
                if let Some(Action::Elevate) = hit_test(app, x, y) {
                    handle_action(app_ptr, Action::Elevate);
                } else {
                    show_menu(app_ptr, hwnd);
                }
            }
            0
        }
        WM_SETCURSOR => {
            // 只有移到真正可点的按钮 / 链接上才变成小手；其余位置（包括进程行空白）
            // 一律明确设回普通箭头，避免小手"粘住"不还原。
            if hwnd == app.panel {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                let cx = pt.x - app.panel_layer.x;
                let cy = pt.y - app.panel_layer.y;
                let over = hit_test(app, cx, cy)
                    .is_some_and(|a| !matches!(a, Action::OpenProcManager { .. }));
                let cur = LoadCursorW(
                    null_mut(),
                    if over { IDC_HAND } else { IDC_ARROW },
                );
                SetCursor(cur);
                return 1;
            }
            0
        }
        WM_TRAY => {
            let event = l as u32;
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                show_menu(app_ptr, hwnd);
            }
            0
        }
        WM_COMMAND => {
            handle_command(app_ptr, (w & 0xFFFF) as usize);
            0
        }
        WM_DISPLAYCHANGE => {
            layout(app);
            0
        }
        // 任务栏位置 / 大小变化会改变工作区，电池条要跟着重新贴边。
        WM_SETTINGCHANGE => {
            layout(app);
            0
        }
        // 缩放比例变化后 DPI 与工作区都会变，整屏重排并重新取 DPI。
        WM_DPICHANGED => {
            layout(app);
            0
        }
        WM_DESTROY => {
            log_line(app, "收到 WM_DESTROY，面板即将退出");
            app.cfg.save();
            app.running.store(false, Ordering::Relaxed);
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = app.panel;
            nid.uID = 1;
            Shell_NotifyIconW(NIM_DELETE, &nid);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// 启动面板（阻塞直到退出）。
/// 以 SYSTEM / 管理员身份运行时，顺手结束掉其它会话里残留的旧面板进程
/// （窗口消息跨会话发不过去，只能按进程名结束）。
unsafe fn kill_other_processes() {
    if !crate::util::is_elevated() {
        return;
    }
    // 结束 SYSTEM 进程需要调试特权
    power::enable_privilege("SeDebugPrivilege");
    let our = GetCurrentProcessId();
    let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if snap.is_null() {
        return;
    }
    let mut entry: PROCESSENTRY32W = std::mem::zeroed();
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut ok = Process32FirstW(snap, &mut entry);
    while ok != 0 {
        let len = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        if name.to_ascii_lowercase().starts_with("sysmon-panel")
            && entry.th32ProcessID != our
        {
            let h = OpenProcess(PROCESS_TERMINATE, 0, entry.th32ProcessID);
            if !h.is_null() {
                TerminateProcess(h, 0);
                CloseHandle(h);
            }
        }
        ok = Process32NextW(snap, &mut entry);
    }
    CloseHandle(snap);
}

/// 同一会话是否已有另一个面板进程。用于提权被拒绝时复用已在运行的
/// SYSTEM/管理员实例，避免普通权限第二实例无法跨权限关闭旧窗口而重叠。
unsafe fn another_panel_in_session() -> bool {
    let our = GetCurrentProcessId();
    let mut our_session = 0u32;
    if windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(our, &mut our_session) == 0 {
        return false;
    }
    let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if snap.is_null() {
        return false;
    }
    let mut entry: PROCESSENTRY32W = std::mem::zeroed();
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut found = false;
    let mut ok = Process32FirstW(snap, &mut entry);
    while ok != 0 && !found {
        let len = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        if entry.th32ProcessID != our
            && name.eq_ignore_ascii_case("sysmon-panel.exe")
        {
            let mut sid = 0u32;
            if windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(
                entry.th32ProcessID,
                &mut sid,
            ) != 0
                && sid == our_session
            {
                found = true;
            }
        }
        ok = Process32NextW(snap, &mut entry);
    }
    CloseHandle(snap);
    found
}

pub fn run(mut cfg: PanelConfig, opts: RunOptions<'_>) -> Result<()> {
    cfg.sanitize();
    // 仅当用户显式配置或把 LHM 放到面板目录时启动；失败不影响主监控。
    if let Some(path) = crate::lhm::candidate(cfg.lhm_path.as_deref()) {
        if let Err(e) = crate::lhm::launch(&path) {
            eprintln!("[lhm] {e}");
        }
    }
    let mut pending: Vec<String> = Vec::new();

    // 面板是 GUI 子系统程序，panic 不会有任何输出：统一写到日志文件便于定位
    {
        let log_path = opts
            .log
            .map(|p| p.to_string())
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join("sysmon-panel-panic.log")
                    .to_string_lossy()
                    .to_string()
            });
        std::panic::set_hook(Box::new(move |info| {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                let _ = writeln!(f, "PANIC: {info}");
            }
        }));
    }

    // 默认请求最高可用权限；`--no-elevate` 仅用于明确的故障排查。
    if !crate::util::is_elevated() && !opts.no_elevate {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        args.retain(|a| a != "--no-elevate" && a != "--no-system" && a != "--system");
        args.push("--no-elevate".to_string());
        match power::relaunch_elevated(&args) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if unsafe { another_panel_in_session() } {
                    return Ok(());
                }
                pending.push(format!("自动提权失败，继续以当前权限运行: {e}"));
            }
        }
    }

    // 管理员后再提升到 SYSTEM；失败只记录一次并继续，不循环拉起。
    // 用户可写目录中的 EXE 不允许进入 SYSTEM，避免“替换程序即高权限执行”。
    if !opts.system && !opts.no_system && crate::util::is_elevated() {
        let exe_protected = std::env::current_exe()
            .ok()
            .is_some_and(|p| crate::lhm::is_protected_program_path(&p));
        if !exe_protected {
            pending.push(
                "SYSTEM 提权仅对 Program Files 等受保护目录中的安装启用；当前以管理员权限运行"
                    .to_string(),
            );
        } else {
            let mut args: Vec<String> = std::env::args().skip(1).collect();
            args.retain(|a| a != "--no-elevate" && a != "--no-system" && a != "--system");
            args.push("--system".to_string());
            match power::relaunch_as_system(&args) {
                Ok(()) => return Ok(()),
                Err(e) => pending.push(format!("SYSTEM 提权失败，继续以管理员权限运行: {e}")),
            }
        }
    }

    unsafe {
        close_other_instances();
        kill_other_processes();

        let class = wide_nul(CLASS_NAME);
        let hinst = GetModuleHandleW(null());
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.style = CS_DBLCLKS;
        wc.lpfnWndProc = Some(wnd_proc);
        wc.hInstance = hinst;
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.lpszClassName = class.as_ptr();
        if RegisterClassExW(&wc) == 0 {
            return Err(anyhow!("注册窗口类失败"));
        }

        let screen_w = GetSystemMetrics(SM_CXSCREEN).max(1);
        let screen_h = GetSystemMetrics(SM_CYSCREEN).max(1);
        let panel_w = ((screen_w as f32) * cfg.width_fraction).round().max(60.0) as i32;
        let panel_x = match cfg.side {
            Side::Left => 0,
            Side::Right => screen_w - panel_w,
        };
        let th = cfg.battery_thickness.max(1);
        let work = work_area();
        let bar_h = (work.bottom - work.top).max(1);
        let bat_x = work.left;
        let bat_w = (work.right - work.left).max(1);
        let bat_y = (work.bottom - th).max(work.top);

        let panel = create_window(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            panel_x,
            0,
            panel_w,
            screen_h,
        );
        // 两条边条都完全穿透：左键永远落到下面的窗口，右键由低级鼠标钩子截获。
        let vol = create_window(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            work.left,
            work.top,
            VOL_WIN_W,
            bar_h,
        );
        let bright = create_window(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            (work.right - VOL_WIN_W).max(work.left),
            work.top,
            VOL_WIN_W,
            bar_h,
        );
        let bat = create_window(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            bat_x,
            bat_y,
            bat_w,
            th,
        );
        let pop = create_window(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            0,
            0,
            132,
            30,
        );
        let strip = create_window(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            0,
            0,
            STRIP_W,
            screen_h,
        );
        // 屏幕边缘光带：先于黑幕创建，调光时黑幕盖在它上面，光带跟着屏幕一起变暗。
        let glow = Some(glow::Glow::new(&work, cfg.bar_rgb()));
        // 桌面特效层（底部正中）与它的设置界面。
        let fx = fx::Fx::new(&work, cfg.fx_mask, cfg.fx_intensity, cfg.fx_speed);
        let subtitle = subtitle::Subtitle::new(&work, panel_x, panel_w);
        let fx_win = create_window(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            0,
            0,
            360,
            580,
        );
        let fx_layer = if fx_win.is_null() {
            None
        } else {
            Layer::new(fx_win, 0, 0, 360, 580)
        };
        // 软件调光用的全屏黑幕：创建后默认隐藏，亮度低于 100% 时才显示。
        let dim = create_dim_window(screen_w, screen_h);
        if panel.is_null()
            || vol.is_null()
            || bright.is_null()
            || bat.is_null()
            || pop.is_null()
            || strip.is_null()
        {
            return Err(anyhow!("创建窗口失败"));
        }

        let panel_layer = Layer::new(panel, panel_x, 0, panel_w, screen_h)
            .ok_or_else(|| anyhow!("创建面板位图失败"))?;
        let vol_layer = Layer::new(vol, work.left, work.top, VOL_WIN_W, bar_h)
            .ok_or_else(|| anyhow!("创建音量条位图失败"))?;
        let bright_layer = Layer::new(
            bright,
            (work.right - VOL_WIN_W).max(work.left),
            work.top,
            VOL_WIN_W,
            bar_h,
        )
        .ok_or_else(|| anyhow!("创建亮度条位图失败"))?;
        let bat_layer = Layer::new(bat, bat_x, bat_y, bat_w, th)
            .ok_or_else(|| anyhow!("创建电池条位图失败"))?;
        let pop_layer =
            Layer::new(pop, 0, 0, 132, 30).ok_or_else(|| anyhow!("创建提示位图失败"))?;
        let strip_layer = Layer::new(strip, 0, 0, STRIP_W, screen_h)
            .ok_or_else(|| anyhow!("创建窄条位图失败"))?;

        let interval = Arc::new(AtomicU32::new(cfg.interval_ms));
        let running = Arc::new(AtomicBool::new(true));
        let probe = Arc::new(Mutex::new(NetProbe::default()));
        let log = opts.log.and_then(|p| File::create(p).ok());
        let elevated = crate::util::is_elevated();
        let system = crate::util::is_system();

        let (tx, rx) = channel::<Snapshot>();
        let (audio, audio_error) = match AudioControl::new() {
            Ok(a) => (Some(a), None),
            Err(e) => (None, Some(e)),
        };

        let mut app = Box::new(App {
            cfg: cfg.clone(),
            screen_w,
            screen_h,
            work,
            scale: 1.0,
            panel,
            vol,
            bright,
            dim,
            bat,
            pop,
            strip,
            panel_layer,
            vol_layer,
            bright_layer,
            bat_layer,
            pop_layer,
            strip_layer,
            snapshot: None,
            lines: Vec::new(),
            layout: render::Layout::default(),
            hist: History::new(),
            peaks: peaks::Peaks::load(),
            proc_scroll: 0,
            last_strip_second: 0,
            rx,
            audio,
            volume: 0.0,
            muted: false,
            level: 0.0,
            brightness: Some(BrightnessControl::new()),
            bright_level: 0.0,
            bright_logged: false,
            bright_set_logged: 0,
            pop_text: String::new(),
            pop_pos: (0, 0),
            pop_shown: false,
            battery: None,
            drag_target: 0,
            hover_vol: false,
            hover_bright: false,
            hook: null_mut(),
            interval: Arc::clone(&interval),
            running: Arc::clone(&running),
            probe: Arc::clone(&probe),
            elevated,
            system,
            cleanup_running: false,
            last_second: String::new(),
            last_poll: Instant::now(),
            audio_retry_at: Instant::now(),
            last_frame_at: None,
            frame_interval_ms: 50.0,
            frame_interval_peak_ms: 50.0,
            frame_peak_since: Instant::now(),
            last_drag_set: Instant::now(),
            frames: 0,
            hits_logged: false,
            last_click: None,
            last_dbl_trigger: None,
            glow,
            spectrum: spectrum::Spectrum::new(),
            fx,
            subtitle,
            fx_win,
            fx_layer,
            fx_layout: render::Layout::default(),
            fx_open: false,
            fx_current: 1,
            log,
            dump: opts.dump.map(|p| p.to_string()),
            dumped: false,
            dump_every: opts.dump_every.map(|(p, n)| (p.to_string(), n)),
            screenshot: opts.screenshot.map(|p| p.to_string()),
            shot_done: false,
        });

        let app_ptr: *mut App = &mut *app;
        for h in [panel, vol, bright, bat, pop, strip] {
            SetWindowLongPtrW(h, GWLP_USERDATA, app_ptr as isize);
        }

        log_line(&mut app, "面板已启动");
        for msg in pending {
            log_line(&mut app, &msg);
        }
        log_line(
            &mut app,
            &format!(
                "权限: {}",
                if system {
                    "SYSTEM"
                } else if elevated {
                    "管理员"
                } else {
                    "普通用户"
                }
            ),
        );
        if let Some(e) = audio_error {
            log_line(&mut app, &format!("音量控制不可用: {e}"));
        } else {
            let has_meter = app.audio.as_ref().map(|a| a.has_meter()).unwrap_or(false);
            log_line(
                &mut app,
                &format!("音量控制已就绪（电平表: {has_meter}）"),
            );
        }
        poll_devices(&mut app);
        let state = format!(
            "屏幕 {}x{}，工作区 {}x{}，音量 {:.0}%（静音 {}），电池 {:?}",
            app.screen_w,
            app.screen_h,
            app.work.right - app.work.left,
            app.work.bottom - app.work.top,
            app.volume * 100.0,
            app.muted,
            app.battery
        );
        log_line(&mut app, &state);
        // 先画一帧占位内容，让用户在采集线程完成首轮查询前就看到面板
        app.lines = lines::startup_lines();
        layout(&mut app);

        // ---- 低级鼠标钩子：边条右键触发、左键穿透 ----
        let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), hinst, 0);
        if hook.is_null() {
            log_line(&mut app, "鼠标钩子安装失败：边条无法响应右键");
        } else {
            app.hook = hook;
            HOOK_APP.store(app_ptr, Ordering::Release);
        }

        // ---- 网络探测线程（公网 IP / 无线信号 / 百度延时） ----
        netprobe::spawn(Arc::clone(&probe), Arc::clone(&running));

        // ---- 后台采集线程 ----
        {
            let interval = Arc::clone(&interval);
            let running = Arc::clone(&running);
            let hwnd = panel as usize;
            std::thread::spawn(move || {
                let Ok(mon) = SysMon::new_with_background_static(true) else {
                    return;
                };
                let mut mon = mon.with_static_ttl(300).with_full_interval(300);
                while running.load(Ordering::Relaxed) {
                    // 采集里任何一个 WMI 查询 panic 都不应该让面板停止刷新
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        mon.snapshot_fast()
                    }));
                    let snap = match result {
                        Ok(s) => s,
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(500));
                            continue;
                        }
                    };
                    if tx.send(snap).is_err() {
                        break;
                    }
                    PostMessageW(hwnd as HWND, WM_DATA, 0, 0);
                    let mut slept = 0u32;
                    while slept < interval.load(Ordering::Relaxed) {
                        if !running.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                        slept += 100;
                    }
                }
            });
        }

        // ---- 托盘图标 ----
        if app.cfg.show_tray {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = panel;
            nid.uID = 1;
            nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            nid.uCallbackMessage = WM_TRAY;
            nid.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
            let tip = wide_nul("千问4 系统监控面板（右键菜单）");
            let n = tip.len().min(nid.szTip.len());
            nid.szTip[..n].copy_from_slice(&tip[..n]);
            Shell_NotifyIconW(NIM_ADD, &nid);
        }

        SetTimer(panel, TIMER_POLL, 47, None);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // 退出前必须摘掉钩子，否则系统会把鼠标事件发给已经消失的进程。
        HOOK_APP.store(null_mut(), Ordering::Release);
        if !app.hook.is_null() {
            UnhookWindowsHookEx(app.hook);
            app.hook = null_mut();
        }
        if let Some(b) = app.brightness.as_ref() {
            b.shutdown();
        }
        app.cfg.save();
        app.running.store(false, Ordering::Relaxed);
        log_line(&mut app, "面板已退出");
    }

    Ok(())
}

