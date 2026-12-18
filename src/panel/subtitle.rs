//! 一句话状态字幕：把系统正在发生的事，自动拼成一句人话贴在桌面底部。
//!
//! 不依赖任何模型：全部由规则完成——先聚合同名进程、给每个资源维度找出"元凶"，
//! 再按严重度挑选最值得说的一条，用模板拼出「谁（哪个程序、哪个路径、是不是系统程序）
//! 占用了什么资源、导致了什么后果」的一句话，最后渲染成电影字幕那样的两行：
//!
//! ```text
//! 【CPU】「Chrome 浏览器」占用 78% CPU（12 个进程），是当前最吃 CPU 的程序
//! 用户程序（chrome.exe，12 个进程，PID 1234） · C:\Program Files\Google\Chrome\Application\chrome.exe
//! ```
//!
//! 渲染复用音频特效那套分层窗口与 32bpp 预乘缓冲；文字一次画进三通道灰度遮罩
//! （红=正文 / 绿=程序名 / 蓝=指标数值），一次合成出三种颜色，只有内容变化才重绘。

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC,
    CreateDIBSection, CreateFontIndirectW, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
    GetTextExtentPoint32W, HBITMAP, HDC, HFONT, HGDIOBJ, LOGFONTW, ReleaseDC, ScreenToClient,
    SelectObject, SetBkMode, SetTextColor, TextOutW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, EnumChildWindows, FindWindowW, GetClassNameW,
    GetCursorPos, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, HTCLIENT,
    HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IsWindowVisible, LoadCursorW,
    MA_NOACTIVATE, RegisterClassExW, SWP_NOACTIVATE, SetCursor, SetWindowPos, WNDCLASSEXW,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_SETCURSOR, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::freeze;
use super::fx::Surface;
use super::power::wide_nul;
use super::render::screen_dpi;
use crate::Snapshot;

const CLASS: &str = "SysMonSubtitleWnd";
const TRANSPARENT: i32 = 1;
const FW_NORMAL: i32 = 400;
const FW_BOLD: i32 = 700;
const DEFAULT_CHARSET: u8 = 1;
const OUT_DEFAULT_PRECIS: u8 = 0;
const CLIP_DEFAULT_PRECIS: u8 = 0;
const DEFAULT_PITCH: u8 = 0;
const FF_SWISS: u8 = 32;
const FACE: &str = "Microsoft YaHei UI";

// ---- 阈值：超过就认为该项"成问题" ----
const CPU_WARN: f32 = 75.0;
const CPU_CRIT: f32 = 92.0;
const MEM_WARN: f32 = 85.0;
const MEM_CRIT: f32 = 93.0;
/// SSD 的响应延迟门槛（毫秒）：正常只有零点几毫秒，超过 20 ms 已明显变慢。
const SSD_LAT_WARN: f64 = 20.0;
const SSD_LAT_CRIT: f64 = 50.0;
/// 机械硬盘的响应延迟门槛（毫秒）：寻道本身就慢，正常写入十几毫秒很常见，
/// 所以门槛比 SSD 高，并且要队列真的排起来才算"卡"。
const HDD_LAT_WARN: f64 = 40.0;
const HDD_LAT_CRIT: f64 = 90.0;
/// 判断 TCP 重传是否算数的最小流量（B/s）与最小重传报文数（个/秒）：
/// 重传率是"重传段 / 总发送段"，流量小时分母太小，几个报文就能算出百分之几。
const NET_RETRANS_MIN_TRAFFIC: f64 = 512.0 * 1024.0;
const NET_RETRANS_MIN_PPS: f64 = 10.0;
const GPU_WARN: f32 = 90.0;
const GPU_CRIT: f32 = 97.0;
const VRAM_WARN: f32 = 0.97;
const VRAM_CRIT: f32 = 0.99;
/// 存量提醒：显存用到 90% 就提醒（本地模型/游戏常驻很常见），97% 升级为告警；
/// 即使不影响性能也要说出来，别让字幕一直只说"一切正常"。
const VRAM_FULL_WARN: f32 = 0.90;
const VRAM_FULL_CRIT: f32 = 0.97;
/// 磁盘分区用到 90% 才提醒空间偏紧，95% 升级为告警；
/// 硬盘很大时 80% 仍有上百 GB 余量，不算问题，只在细节行里显示占用率。
const VOLUME_USAGE_WARN: f64 = 90.0;
const VOLUME_USAGE_CRIT: f64 = 95.0;
const NET_RETRANS_WARN: f64 = 0.02;
const NET_RETRANS_CRIT: f64 = 0.05;
const NET_LAT_WARN: f64 = 150.0;
const NET_LAT_CRIT: f64 = 400.0;
const WIFI_WARN: f64 = -75.0;
const WIFI_CRIT: f64 = -85.0;
const DPC_WARN: f64 = 5.0;
const DPC_CRIT: f64 = 12.0;
const HANDLES_WARN: u32 = 60_000;
const HANDLES_CRIT: u32 = 120_000;
const JITTER_WARN: f64 = 72.0;
const JITTER_CRIT: f64 = 110.0;
/// 正常的帧间隔（定时器目标值，毫秒），用于字幕里的对照。
const JITTER_NORMAL: f64 = 50.0;

/// 字幕里文字的三种颜色通道与粗细层级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// 正文（白）
    Main,
    /// 程序名（青）
    Program,
    /// 指标数值与标签（按严重度变色：绿 / 黄 / 红）
    Metric,
    /// 第二行细节（浅灰）
    Detail,
    /// 行内按钮：强制关闭
    ButtonKill,
    /// 行内按钮：打开目录
    ButtonOpen,
    /// 行内按钮：冻结 / 解冻
    ButtonFreeze,
}

/// 行内按钮占位符：渲染时替换成真正的按钮，不会出现在日志/文本里。
const MARK_KILL: char = '\u{1}';
const MARK_OPEN: char = '\u{2}';
const MARK_FREEZE: char = '\u{3}';
const BTN_KILL_TEXT: &str = "强制关闭";
const BTN_OPEN_TEXT: &str = "打开目录";
const BTN_FREEZE_TEXT: &str = "冻结";
const BTN_UNFREEZE_TEXT: &str = "解冻";

/// 字幕句子里"主角"程序：用来在字幕上挂"冻结 / 强制关闭 / 打开目录"按钮。
#[derive(Debug, Clone)]
pub struct Target {
    pub label: String,
    pub exe: Option<String>,
    pub pids: Vec<u32>,
    pub killable: bool,
    pub freezable: bool,
}

/// 字幕上双击按钮后要执行的动作（由面板主线程取走并执行）。
#[derive(Debug, Clone)]
pub enum SubtitleAction {
    KillApp { label: String, pids: Vec<u32> },
    OpenFolder { path: String },
    ToggleFreezeApp { label: String, pids: Vec<u32> },
}

#[derive(Clone)]
struct HitButton {
    rect: RECT,
    action: SubtitleAction,
}

struct HitState {
    buttons: Vec<HitButton>,
    pending: Vec<SubtitleAction>,
    /// 上一次左键按下的时间与客户区坐标（分层 + NOACTIVATE 窗口下系统双击消息
    /// 不一定送达，和面板一样自己按"时间 + 位置"判双击）。
    last_down: Option<(Instant, i32, i32)>,
}

/// 字幕窗口收到鼠标事件时查按钮位置、把双击动作排进队列。
static HIT: Mutex<HitState> = Mutex::new(HitState {
    buttons: Vec::new(),
    pending: Vec::new(),
    last_down: None,
});

/// 系统关键进程不允许从字幕强行关闭，避免误点把系统弄崩。
fn kill_protected(key: &str) -> bool {
    matches!(
        key,
        "system"
            | "registry"
            | "memory compression"
            | "secure system"
            | "system idle process"
            | "smss.exe"
            | "csrss.exe"
            | "wininit.exe"
            | "services.exe"
            | "lsass.exe"
            | "winlogon.exe"
            | "dwm.exe"
            | "fontdrvhost.exe"
            | "audiodg.exe"
            | "explorer.exe"
    )
}

/// 单程序冻结的保护范围：比"强制关闭"更宽（允许冻结安全软件），只挡系统关键进程。
fn freeze_protected(key: &str) -> bool {
    freeze::protected_name(key)
}

#[derive(Debug, Clone)]
pub struct Run {
    pub text: String,
    pub style: Style,
}

fn r_main(s: impl Into<String>) -> Run {
    Run { text: s.into(), style: Style::Main }
}
fn r_prog(s: impl Into<String>) -> Run {
    Run { text: s.into(), style: Style::Program }
}
fn r_metric(s: impl Into<String>) -> Run {
    Run { text: s.into(), style: Style::Metric }
}

/// 一句完整的字幕。
#[derive(Debug, Clone)]
pub struct Caption {
    /// 标签，如 "CPU"、"内存"、"卡顿"
    pub tag: &'static str,
    /// 0 = 正常，1 = 注意，2 = 告警
    pub severity: u8,
    /// 优先级，越高越先显示
    pub priority: u32,
    /// 句子的"身份"（不含会持续变化的数字）：用来判断是不是同一句话，避免数字跳动导致整句刷新
    pub key: String,
    /// 正文（已含标签前缀）
    pub main: Vec<Run>,
    /// 第二行细节：类型 · 路径 · 进程数 · PID 等
    pub detail: Vec<Run>,
    /// 纯文本版本（日志用）
    pub plain: String,
    /// 这句话的主角程序（可挂"强制关闭 / 打开目录"按钮）
    pub target: Option<Target>,
}

fn plain_of(runs: &[Run]) -> String {
    runs.iter()
        .flat_map(|r| r.text.chars())
        .filter(|c| *c != MARK_KILL && *c != MARK_OPEN && *c != MARK_FREEZE)
        .collect()
}

fn build_caption(
    tag: &'static str,
    severity: u8,
    priority: u32,
    key: String,
    body: Vec<Run>,
    detail: Vec<Run>,
) -> Caption {
    let mut main = Vec::with_capacity(body.len() + 1);
    main.push(r_metric(format!("【{tag}】")));
    main.extend(body);
    let detail_text = plain_of(&detail);
    let body_text = plain_of(&main);
    let plain = if detail_text.is_empty() {
        body_text
    } else {
        format!("{body_text}  ——  {detail_text}")
    };
    Caption {
        tag,
        severity,
        priority,
        key,
        main,
        detail,
        plain,
        target: None,
    }
}

fn mk_target(a: &AppAgg) -> Target {
    Target {
        label: prog_label(a),
        exe: a.exe.clone(),
        pids: a.pids.clone(),
        killable: !a.system && !kill_protected(&a.key),
        freezable: !a.pids.is_empty() && !freeze_protected(&a.key),
    }
}

/// 给一句话挂上主角程序（链式调用，放在 build_caption 后面）。
fn with_target(mut cap: Caption, t: Option<Target>) -> Caption {
    cap.target = t;
    cap
}

fn join_runs(parts: Vec<Vec<Run>>, sep: &str) -> Vec<Run> {
    let mut out = Vec::new();
    for (i, mut p) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push(r_main(sep));
        }
        out.append(&mut p);
    }
    out
}

// ======================= 数字与文本格式化 =======================

/// 百分比：大数不带小数，小数保留一位。
fn pct(v: f32) -> String {
    let v = v.max(0.0);
    if v >= 10.0 {
        format!("{v:.0}%")
    } else {
        format!("{v:.1}%")
    }
}

fn fmt_ram(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let gb = bytes as f64 / GB;
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{:.0} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn fmt_rate(bps: f64) -> String {
    if bps >= 1024.0 * 1024.0 {
        format!("{:.1} MB/s", bps / (1024.0 * 1024.0))
    } else if bps >= 1024.0 {
        format!("{:.0} KB/s", bps / 1024.0)
    } else {
        format!("{:.0} B/s", bps.max(0.0))
    }
}

/// 千分位：145320 → "145,320"。
fn fmt_handles(n: u32) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::new();
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

/// 去掉末尾的 .exe（保留原始大小写）。
fn strip_exe(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".exe") {
        name[..name.len() - 4].to_string()
    } else {
        name.to_string()
    }
}

/// 路径太长时保留头尾、中间省略，尽量保住"哪个目录里的哪个程序"。
fn ellipsis_mid(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars || max_chars < 8 {
        return s.to_string();
    }
    let head = (max_chars - 1) * 3 / 5;
    let tail = max_chars - 1 - head;
    let mut out = String::new();
    out.extend(&chars[..head]);
    out.push('…');
    out.extend(&chars[chars.len() - tail..]);
    out
}

/// 常见程序的中文友好名；认不出来就返回 None（用去掉 .exe 的原名）。
fn friendly(key: &str) -> Option<&'static str> {
    Some(match key {
        // ---- 浏览器 ----
        "chrome.exe" => "Chrome 浏览器",
        "msedge.exe" => "Edge 浏览器",
        "firefox.exe" => "Firefox 浏览器",
        "opera.exe" => "Opera 浏览器",
        "brave.exe" => "Brave 浏览器",
        "360se.exe" => "360 安全浏览器",
        "360chrome.exe" => "360 极速浏览器",
        "qqbrowser.exe" => "QQ 浏览器",
        "sogouexplorer.exe" => "搜狗浏览器",
        "quark.exe" => "夸克",
        "ucbrowser.exe" => "UC 浏览器",
        // ---- 开发工具 ----
        "code.exe" => "VS Code",
        "cursor.exe" => "Cursor",
        "windsurf.exe" => "Windsurf",
        "idea64.exe" => "IntelliJ IDEA",
        "pycharm64.exe" => "PyCharm",
        "webstorm64.exe" => "WebStorm",
        "goland64.exe" => "GoLand",
        "clion64.exe" => "CLion",
        "rustrover64.exe" => "RustRover",
        "devenv.exe" => "Visual Studio",
        "studio64.exe" => "Android Studio",
        "sublime_text.exe" => "Sublime Text",
        "notepad++.exe" => "Notepad++",
        "trae cn.exe" => "Trae",
        "trae.exe" => "Trae",
        "docker desktop.exe" => "Docker Desktop",
        "postman.exe" => "Postman",
        "powershell.exe" | "pwsh.exe" => "PowerShell",
        "cmd.exe" => "命令提示符",
        "windowsterminal.exe" => "Windows 终端",
        "mintty.exe" => "Git Bash",
        "git-bash.exe" => "Git Bash",
        // ---- 即时通讯 / 办公 ----
        "wechat.exe" | "weixin.exe" => "微信",
        "wechatappex.exe" => "微信小程序",
        "wecom.exe" | "wxwork.exe" => "企业微信",
        "dingtalk.exe" => "钉钉",
        "feishu.exe" | "lark.exe" => "飞书",
        "qq.exe" => "QQ",
        "tim.exe" => "TIM",
        "doubao.exe" => "豆包",
        "telegram.exe" => "Telegram",
        "discord.exe" => "Discord",
        "ms-teams.exe" | "teams.exe" => "Teams",
        "outlook.exe" => "Outlook",
        "foxmail.exe" => "Foxmail",
        "winword.exe" => "Word",
        "excel.exe" => "Excel",
        "powerpnt.exe" => "PowerPoint",
        "onenote.exe" => "OneNote",
        "wps.exe" | "et.exe" | "wpp.exe" => "WPS",
        "notepad.exe" => "记事本",
        // ---- 媒体 / 游戏 ----
        "potplayermini64.exe" | "potplayer.exe" => "PotPlayer",
        "vlc.exe" => "VLC",
        "mpv.exe" => "mpv",
        "cloudmusic.exe" => "网易云音乐",
        "qqmusic.exe" => "QQ 音乐",
        "kugou.exe" => "酷狗音乐",
        "bilibili.exe" => "哔哩哔哩",
        "iqiyi.exe" => "爱奇艺",
        "youku.exe" => "优酷",
        "obs64.exe" | "obs32.exe" => "OBS",
        "steam.exe" => "Steam",
        "steamwebhelper.exe" => "Steam 网页助手",
        "wegame.exe" => "WeGame",
        "epicgameslauncher.exe" => "Epic Games",
        "leagueclient.exe" => "英雄联盟客户端",
        "league of legends.exe" => "英雄联盟",
        "valorant-win64-shipping.exe" => "无畏契约",
        "cs2.exe" => "CS2",
        "dota2.exe" => "Dota 2",
        "yuanshen.exe" => "原神",
        "starrail.exe" => "崩坏：星穹铁道",
        "zenlesszonezero.exe" => "绝区零",
        "tslgame.exe" => "绝地求生",
        // ---- 下载 / 网盘 / 工具 ----
        "onedrive.exe" => "OneDrive",
        "baidunetdisk.exe" => "百度网盘",
        "aliyundrive.exe" | "adrive.exe" => "阿里云盘",
        "nutstore.exe" => "坚果云",
        "dropbox.exe" => "Dropbox",
        "thunder.exe" => "迅雷",
        "idman.exe" => "IDM",
        "qbittorrent.exe" => "qBittorrent",
        "motrix.exe" => "Motrix",
        "7zfm.exe" | "7zg.exe" => "7-Zip",
        "winrar.exe" => "WinRAR",
        "bandizip.exe" => "Bandizip",
        "everything.exe" => "Everything",
        "snipaste.exe" => "Snipaste",
        "pixpin.exe" => "PixPin",
        "teamviewer.exe" => "TeamViewer",
        "sunloginclient.exe" => "向日葵远程控制",
        "todesk.exe" => "ToDesk",
        "anydesk.exe" => "AnyDesk",
        "msiexec.exe" => "Windows 安装程序",
        // ---- 安全软件 ----
        "hipsdaemon.exe" => "火绒安全服务",
        "hipstray.exe" => "火绒安全",
        "360tray.exe" | "360safe.exe" => "360 安全卫士",
        "zhudongfangyu.exe" => "360 主动防御",
        "qqpcmgr.exe" => "腾讯电脑管家",
        // ---- 系统进程 ----
        "explorer.exe" => "资源管理器",
        "dwm.exe" => "桌面窗口管理器",
        "system" => "系统内核",
        "registry" => "注册表",
        "memory compression" => "内存压缩",
        "lsass.exe" => "本地安全机构",
        "csrss.exe" => "客户端服务",
        "svchost.exe" => "系统服务宿主",
        "taskmgr.exe" => "任务管理器",
        "msmpeng.exe" => "Windows Defender",
        "mpdefendercoreservice.exe" => "Windows Defender 核心服务",
        "nissrv.exe" => "Windows Defender 网络检查",
        "securityhealthservice.exe" => "Windows 安全中心",
        "tiworker.exe" => "Windows 更新安装器",
        "trustedinstaller.exe" => "Windows 更新服务",
        "wuauclt.exe" | "usoclient.exe" => "Windows 更新",
        "searchindexer.exe" => "Windows 搜索索引",
        "searchhost.exe" | "searchapp.exe" => "Windows 搜索",
        "runtimebroker.exe" => "系统权限代理",
        "sihost.exe" => "系统外壳宿主",
        "startmenuexperiencehost.exe" => "开始菜单",
        "shellexperiencehost.exe" => "系统外壳界面",
        "applicationframehost.exe" => "应用框架",
        "textinputhost.exe" => "输入法",
        "ctfmon.exe" => "输入法",
        "audiodg.exe" => "音频引擎",
        "dllhost.exe" => "组件宿主",
        "spoolsv.exe" => "打印服务",
        "taskhostw.exe" => "任务宿主",
        "fontdrvhost.exe" => "字体驱动宿主",
        "nvidia container" | "nvcontainer.exe" => "NVIDIA 服务",
        "armourycrate.exe" => "奥创中心",
        "lghub.exe" => "罗技 G HUB",
        "msedgewebview2.exe" => "WebView2",
        "updater.exe" => "更新程序",
        _ => return None,
    })
}

/// 某些程序在占用资源时，能直接说"它在干什么"的场景化措辞。
fn activity(key: &str) -> Option<&'static str> {
    Some(match key {
        "msmpeng.exe" | "mpdefendercoreservice.exe" | "nissrv.exe" => "正在扫描文件",
        "tiworker.exe" | "trustedinstaller.exe" | "wuauclt.exe" | "usoclient.exe" => {
            "正在安装系统更新"
        }
        "searchindexer.exe" => "正在建立搜索索引",
        "memory compression" => "正在压缩内存",
        "system" => "正在处理内核任务",
        "explorer.exe" => "正在刷新桌面与文件列表",
        "wechatappex.exe" => "是微信的小程序进程",
        "steamwebhelper.exe" => "正在渲染 Steam 页面",
        "runtimebroker.exe" => "正在转发应用权限请求",
        "svchost.exe" => "正在承载系统服务",
        "wslservice.exe" | "vmmemwsl.exe" => "正在运行 WSL 虚拟机",
        "docker desktop.exe" => "正在运行容器环境",
        "code.exe" => "正在索引代码或装扩展",
        "chrome.exe" | "msedge.exe" | "firefox.exe" => "正在渲染网页",
        _ => return None,
    })
}

fn prog_label(a: &AppAgg) -> String {
    match friendly(&a.key) {
        Some(f) => f.to_string(),
        None => strip_exe(&a.name),
    }
}

// ======================= 进程聚合与归因 =======================

/// 同名进程聚合后的占用（Chrome 十几个进程、豆包好几个进程，单独列一个没有意义）。
#[derive(Clone, Default)]
struct AppAgg {
    key: String,
    name: String,
    exe: Option<String>,
    count: u32,
    pid: u32,
    cpu: f32,
    mem: u64,
    gpu: f32,
    gpu_mem: u64,
    disk: f64,
    net: f64,
    handles: u32,
    system: bool,
    top_cpu: f32,
    /// 这个聚合项包含的所有进程 PID（强制关闭时全关掉）
    pids: Vec<u32>,
}

fn is_system_proc(key: &str, exe: Option<&str>, session_id: Option<u32>) -> bool {
    // 会话 0 是系统服务会话，里面的都是系统/服务程序。
    if session_id == Some(0) {
        return true;
    }
    if let Some(exe) = exe {
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        return exe
            .to_ascii_lowercase()
            .starts_with(&sysroot.to_ascii_lowercase());
    }
    // 拿不到可执行路径时，只有内核对象才算系统程序；普通用户程序
    // 偶尔会读不到路径（例如受保护进程），不能因此被误判成系统程序。
    matches!(
        key,
        "system"
            | "registry"
            | "memory compression"
            | "secure system"
            | "system idle process"
            | "smss.exe"
            | "csrss.exe"
            | "wininit.exe"
            | "services.exe"
            | "lsass.exe"
    )
}

fn aggregate(snap: &Snapshot) -> Vec<AppAgg> {
    let mut map: HashMap<String, AppAgg> = HashMap::new();
    for p in &snap.usage.dynamic.all_processes {
        let key = p.name.to_ascii_lowercase();
        let e = map.entry(key.clone()).or_insert_with(|| {
            let system = is_system_proc(&key, p.exe.as_deref(), p.session_id);
            AppAgg {
                key,
                name: p.name.clone(),
                system,
                ..Default::default()
            }
        });
        e.count += 1;
        e.pids.push(p.pid);
        if e.pid == 0 {
            e.pid = p.pid;
        }
        let cpu = p.cpu_percent_total.max(0.0);
        e.cpu += cpu;
        if cpu > e.top_cpu {
            e.top_cpu = cpu;
            e.pid = p.pid;
        }
        e.mem += p.memory_bytes;
        e.gpu = e.gpu.max(p.gpu_usage_percent.unwrap_or(0.0));
        e.gpu_mem += p.gpu_memory_bytes.unwrap_or(0);
        e.disk += p.disk_read_bytes_per_sec.max(0.0) + p.disk_write_bytes_per_sec.max(0.0);
        e.net += p.net_rx_bytes_per_sec.max(0.0) + p.net_tx_bytes_per_sec.max(0.0);
        let h = p.handle_count.unwrap_or(0);
        if h > e.handles {
            e.handles = h;
        }
        if e.exe.is_none() {
            e.exe = p.exe.clone();
        }
    }
    map.into_values().collect()
}

fn foreground_pid() -> Option<u32> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        (pid != 0).then_some(pid)
    }
}

fn foreground_app_index(snap: &Snapshot, apps: &[AppAgg]) -> Option<usize> {
    let pid = foreground_pid()?;
    let p = snap
        .usage
        .dynamic
        .all_processes
        .iter()
        .find(|p| p.pid == pid)?;
    let key = p.name.to_ascii_lowercase();
    apps.iter().position(|a| a.key == key)
}

fn sorted_idx<F: Fn(&AppAgg) -> f64>(apps: &[AppAgg], score: F) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..apps.len()).collect();
    idx.sort_by(|&a, &b| {
        score(&apps[b])
            .partial_cmp(&score(&apps[a]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    idx
}

/// 从排序好的列表里挑出 1~2 个主要"元凶"：第一名要达到 `min1`，
/// 第二名要同时达到 `min2` 且不少于第一名的 `ratio`。
fn pick_culprits<F: Fn(&AppAgg) -> f64>(
    apps: &[AppAgg],
    sorted: &[usize],
    score: F,
    min1: f64,
    min2: f64,
    ratio: f64,
) -> Vec<usize> {
    let mut out: Vec<usize> = Vec::new();
    for &i in sorted {
        let v = score(&apps[i]);
        if out.is_empty() {
            if v < min1 {
                break;
            }
            out.push(i);
            continue;
        }
        let first = score(&apps[out[0]]);
        if out.len() >= 2 || v < min2 || v < first * ratio {
            break;
        }
        out.push(i);
    }
    out
}

fn kind_label(a: &AppAgg) -> &'static str {
    if a.system {
        "系统程序"
    } else {
        "用户程序"
    }
}

/// 第二行细节：类型 · 路径 · 进程数 · PID。
fn culprit_detail(apps: &[AppAgg], culprits: &[usize], fg_idx: Option<usize>) -> Vec<Run> {
    let mut s = String::new();
    if culprits.len() == 1 {
        let a = &apps[culprits[0]];
        s.push_str(&format!("{}（{}", kind_label(a), a.name));
        if a.count > 1 {
            s.push_str(&format!("，{} 个进程", a.count));
        }
        s.push_str(&format!("，PID {}", a.pid));
        if fg_idx == Some(culprits[0]) {
            s.push_str("，当前前台");
        }
        s.push('）');
        if let Some(exe) = a.exe.as_deref() {
            s.push_str(" · ");
            s.push_str(&ellipsis_mid(exe, 76));
            s.push('\u{2}');
        }
    } else if !culprits.is_empty() {
        let parts: Vec<String> = culprits
            .iter()
            .map(|&i| {
                let a = &apps[i];
                format!("{}（{}）", prog_label(a), kind_label(a))
            })
            .collect();
        s.push_str(&parts.join(" + "));
        // 两个程序时把各自的路径都带上（各自缩短一些），方便定位到底是哪两个；
        // 目录按钮只挂在第一（最主要）个程序的路径后面。
        for (k, &i) in culprits.iter().enumerate() {
            if let Some(exe) = apps[i].exe.as_deref() {
                s.push_str(" · ");
                s.push_str(&ellipsis_mid(exe, 44));
                if k == 0 {
                    s.push('\u{2}');
                }
            }
        }
    }
    if s.is_empty() {
        Vec::new()
    } else {
        vec![Run { text: s, style: Style::Detail }]
    }
}

fn append_detail(culprit: &[Run], extra: &str) -> Vec<Run> {
    let mut out = culprit.to_vec();
    if !extra.is_empty() {
        if out.is_empty() {
            out.push(Run { text: extra.to_string(), style: Style::Detail });
        } else if let Some(last) = out.last_mut() {
            last.text.push_str(" · ");
            last.text.push_str(extra);
        }
    }
    out
}

fn detail_text(text: String) -> Vec<Run> {
    vec![Run { text, style: Style::Detail }]
}

// ======================= 自动拼接句子 =======================

/// 占用率最高的固定磁盘分区。
#[derive(Debug, Clone)]
struct VolumeStock {
    mount: String,
    pct: f64,
    avail: u64,
}

/// "C:\\" → "C 盘"；其它挂载点原样返回。
fn drive_label(mount: &str) -> String {
    let mut chars = mount.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => format!("{} 盘", c.to_ascii_uppercase()),
        _ => mount.trim_end_matches(['\\', '/']).to_string(),
    }
}

struct Ctx<'a> {
    snap: &'a Snapshot,
    apps: Vec<AppAgg>,
    fg_idx: Option<usize>,
    cpu: f32,
    mem: f32,
    mem_total: u64,
    disk_lat: f64,
    disk_q: f64,
    disk_busy: f64,
    gpu: f32,
    vram: f32,
    vram_total: u64,
    /// 占用最多空间的固定磁盘分区（用于存量提醒与正常态展示）
    vol: Option<VolumeStock>,
    retrans: f64,
    /// 流量够大且重传率达到阈值才算数（几乎没流量时重传率没有意义，容易误报）
    retrans_active: bool,
    net_lat: f64,
    wifi: Option<f64>,
    dpc: f64,
    irq: f64,
    jitter: f64,
}

/// 把当前快照拼成"最值得说"的一句话。
pub fn compose(snap: &Snapshot, frame_interval_ms: f64) -> Caption {
    let apps = aggregate(snap);
    let fg_idx = foreground_app_index(snap, &apps);

    let cpu = snap.cpu.usage_percent.max(0.0);
    let mem = snap.memory.load_percent as f32;
    // 逐块物理盘按介质类型（HDD / SSD）分别判定，取最严重的那块盘的数据来讲。
    let mut disk_lat = 0.0f64;
    let mut disk_q = 0.0f64;
    let mut disk_busy = 0.0f64;
    let mut disk_level = 0u8;
    for p in &snap.disks.physical {
        let lat = p.io.avg_transfer_ms.unwrap_or(0.0);
        let q = p.io.avg_queue_length.unwrap_or(0.0);
        let busy = p.io.percent_busy.unwrap_or(0.0);
        let hdd = p
            .media_type
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("HDD"));
        let (warn, crit) = if hdd {
            (
                lat >= HDD_LAT_WARN || (q >= 3.0 && lat >= 20.0),
                lat >= HDD_LAT_CRIT || (q >= 8.0 && lat >= 40.0),
            )
        } else {
            (
                lat >= SSD_LAT_WARN || (q >= 4.0 && lat >= 10.0) || (busy >= 95.0 && lat >= 10.0),
                lat >= SSD_LAT_CRIT || (q >= 8.0 && lat >= 20.0),
            )
        };
        let level = if crit {
            2
        } else if warn {
            1
        } else {
            0
        };
        if level > disk_level || (level == disk_level && lat > disk_lat) {
            disk_level = level;
            disk_lat = lat;
            disk_q = q;
            disk_busy = busy;
        }
    }
    let mut gpu = 0.0f32;
    let mut vram = 0.0f32;
    let mut vram_total = 0u64;
    for g in &snap.gpus.devices {
        gpu = gpu.max(g.gpu_usage_percent.unwrap_or(0) as f32);
        if let (Some(used), Some(total)) = (g.vram_used_bytes, g.vram_total_bytes) {
            if total > 0 {
                let ratio = (used as f64 / total as f64) as f32;
                if ratio > vram {
                    vram = ratio;
                    vram_total = total;
                }
            }
        }
    }
    // 占用率最高的固定分区（至少 1 GB，排除可移动盘）
    let mut vol: Option<VolumeStock> = None;
    for v in &snap.disks.volumes {
        if v.is_removable || v.total_bytes < 1024 * 1024 * 1024 {
            continue;
        }
        let better = vol.as_ref().is_none_or(|cur| v.usage_percent > cur.pct);
        if better {
            vol = Some(VolumeStock {
                mount: v.mount_point.clone(),
                pct: v.usage_percent,
                avail: v.available_bytes,
            });
        }
    }
    let retrans = snap.perf.tcp_retransmit_ratio.unwrap_or(0.0);
    let net_total = snap.network.total_rx_bytes_per_sec + snap.network.total_tx_bytes_per_sec;
    let retrans_pps = snap.perf.tcp_retransmits_per_sec.unwrap_or(0.0);
    // 重传率要有足够流量、且每秒真的丢了不少报文才算数；否则只是统计噪声。
    let retrans_active = retrans >= NET_RETRANS_WARN
        && net_total >= NET_RETRANS_MIN_TRAFFIC
        && retrans_pps >= NET_RETRANS_MIN_PPS;
    let net_lat = snap.net_quality.internet_latency_ms.unwrap_or(0.0);
    let wifi = snap.net_quality.wifi_signal_dbm;
    let dpc = snap.perf.dpc_time_percent.unwrap_or(0.0);
    let irq = snap.perf.interrupt_time_percent.unwrap_or(0.0);

    let ctx = Ctx {
        snap,
        apps,
        fg_idx,
        cpu,
        mem,
        mem_total: snap.memory.total_bytes,
        disk_lat,
        disk_q,
        disk_busy,
        gpu,
        vram,
        vram_total,
        vol,
        retrans,
        retrans_active,
        net_lat,
        wifi,
        dpc,
        irq,
        jitter: frame_interval_ms,
    };

    let cpu_crit = cpu >= CPU_CRIT;
    let cpu_warn = cpu >= CPU_WARN;
    let mem_crit = mem >= MEM_CRIT;
    let mem_warn = mem >= MEM_WARN;
    // 磁盘是否真"卡"看响应延迟：SSD 高忙但延迟几毫秒其实无感；
    // 队列长、利用率高只有在延迟也被抬高时才算数。
    let disk_crit = disk_level >= 2;
    let disk_warn = disk_level >= 1;
    let gpu_crit = gpu >= GPU_CRIT || (vram >= VRAM_CRIT && gpu >= 60.0);
    let gpu_warn = gpu >= GPU_WARN || (vram >= VRAM_WARN && gpu >= 30.0);
    let net_crit = (retrans_active && retrans >= NET_RETRANS_CRIT)
        || net_lat >= NET_LAT_CRIT
        || wifi.is_some_and(|w| w <= WIFI_CRIT);
    let net_warn = retrans_active
        || net_lat >= NET_LAT_WARN
        || wifi.is_some_and(|w| w <= WIFI_WARN);
    let dpc_crit = dpc >= DPC_CRIT;
    let dpc_warn = dpc >= DPC_WARN;
    let jitter_crit = frame_interval_ms >= JITTER_CRIT;
    let jitter_warn = frame_interval_ms >= JITTER_WARN;

    // 各维度的元凶
    let cpu_sorted = sorted_idx(&ctx.apps, |a| a.cpu as f64);
    let cpu_culprits =
        pick_culprits(&ctx.apps, &cpu_sorted, |a| a.cpu as f64, 4.0, 5.0, 0.40);
    let mem_sorted = sorted_idx(&ctx.apps, |a| a.mem as f64);
    let mem_culprits = pick_culprits(
        &ctx.apps,
        &mem_sorted,
        |a| a.mem as f64,
        (400 * 1024 * 1024) as f64,
        (500 * 1024 * 1024) as f64,
        0.35,
    );
    let disk_sorted = sorted_idx(&ctx.apps, |a| a.disk);
    let disk_culprits = pick_culprits(
        &ctx.apps,
        &disk_sorted,
        |a| a.disk,
        (1024.0 * 1024.0) as f64,
        (1500.0 * 1024.0) as f64,
        0.40,
    );
    let net_sorted = sorted_idx(&ctx.apps, |a| a.net);
    let net_culprits = pick_culprits(
        &ctx.apps,
        &net_sorted,
        |a| a.net,
        (150.0 * 1024.0) as f64,
        (200.0 * 1024.0) as f64,
        0.40,
    );
    let gpu_sorted = sorted_idx(&ctx.apps, |a| a.gpu as f64);
    let gpu_culprits =
        pick_culprits(&ctx.apps, &gpu_sorted, |a| a.gpu as f64, 20.0, 25.0, 0.40);
    let handle_sorted = sorted_idx(&ctx.apps, |a| a.handles as f64);

    let mut cands: Vec<Caption> = Vec::new();

    // 主因（供"卡顿"那句引用）：优先级最高的那个资源维度
    let mut cause: Option<(u32, &'static str, Vec<usize>)> = None;
    let mut consider_cause = |prio: u32, kind: &'static str, culprits: &[usize]| {
        if prio > 0 && cause.as_ref().is_none_or(|c| prio > c.0) {
            cause = Some((prio, kind, culprits.to_vec()));
        }
    };

    if cpu_warn {
        let prio = if cpu_crit { 90 } else { 60 };
        cands.push(cpu_caption(&ctx, &cpu_culprits, cpu_crit, prio));
        consider_cause(prio, "cpu", &cpu_culprits);
    }
    if mem_warn {
        let prio = if mem_crit { 88 } else { 58 };
        cands.push(mem_caption(&ctx, &mem_culprits, mem_crit, prio));
        consider_cause(prio, "mem", &mem_culprits);
    }
    if cpu_warn && mem_warn {
        let crit = cpu_crit || mem_crit;
        let prio = if crit { 95 } else { 65 };
        cands.push(cpu_mem_caption(&ctx, &cpu_culprits, &mem_culprits, crit, prio));
    }
    if disk_warn {
        let prio = if disk_crit { 86 } else { 56 };
        cands.push(disk_caption(&ctx, &disk_culprits, disk_crit, prio));
        consider_cause(prio, "disk", &disk_culprits);
    }
    if gpu_warn {
        let prio = if gpu_crit { 84 } else { 54 };
        cands.push(gpu_caption(&ctx, &gpu_culprits, gpu_crit, prio));
        consider_cause(prio, "gpu", &gpu_culprits);
    }
    if net_warn {
        let prio = if net_crit { 82 } else { 52 };
        cands.push(net_caption(&ctx, &net_culprits, net_crit, prio));
        consider_cause(prio, "net", &net_culprits);
    }
    if dpc_warn {
        let prio = if dpc_crit { 80 } else { 50 };
        cands.push(dpc_caption(&ctx, dpc_crit, prio));
        consider_cause(prio, "dpc", &[]);
    }

    // 句柄泄漏（独立于资源占用，属于"隐性拖慢"）
    if let Some(&top) = handle_sorted.first() {
        let h = ctx.apps[top].handles;
        if h >= HANDLES_WARN {
            let crit = h >= HANDLES_CRIT;
            cands.push(handle_caption(&ctx, top, crit));
        }
    }

    // 证据优先：实测帧间隔迟到了，就一定要说"系统正在卡顿"，并给出主因。
    if jitter_warn {
        let any_cause = cause.is_some();
        let crit = jitter_crit || cands.iter().any(|c| c.severity == 2);
        cands.push(jitter_caption(&ctx, &cause, crit, any_cause));
    }

    cands.push(normal_caption(&ctx, &cpu_sorted));
    cands.sort_by(|a, b| b.priority.cmp(&a.priority));
    cands.remove(0)
}

fn cpu_caption(ctx: &Ctx, culprits: &[usize], crit: bool, prio: u32) -> Caption {
    let sev = if crit { 2 } else { 1 };
    let tag = "CPU";
    let mut body: Vec<Run> = Vec::new();
    let key_names: Vec<String> = culprits.iter().map(|&i| prog_label(&ctx.apps[i])).collect();
    let culprit_sum: f32 = culprits.iter().map(|&i| ctx.apps[i].cpu).sum();
    // 前两名加起来还不到总占用的三成：说明是很多程序一起分摊的，
    // 不能把整台机器的高占用说成是一两个程序造成的。
    let dispersed = !culprits.is_empty() && culprit_sum < ctx.cpu * 0.35;
    if culprits.is_empty() {
        body.push(r_main("CPU 占用偏高（"));
        body.push(r_metric(pct(ctx.cpu)));
        body.push(r_main("），正在确认是哪个程序"));
    } else if dispersed {
        body.push(r_main("CPU 占用 "));
        body.push(r_metric(pct(ctx.cpu)));
        body.push(r_main(" 偏高："));
        for (k, &i) in culprits.iter().enumerate() {
            if k > 0 {
                body.push(r_main("、"));
            }
            let a = &ctx.apps[i];
            body.push(r_prog(format!("「{}」", prog_label(a))));
            body.push(r_main("占 "));
            body.push(r_metric(pct(a.cpu)));
        }
        body.push(r_main("，其余 "));
        body.push(r_metric(pct((ctx.cpu - culprit_sum).max(0.0))));
        body.push(r_main(" 分散在多个程序里"));
    } else if culprits.len() == 1 {
        let a = &ctx.apps[culprits[0]];
        let fg = ctx.fg_idx == Some(culprits[0]);
        if fg {
            body.push(r_main("你正在使用的"));
        } else if a.system {
            body.push(r_main("系统程序"));
        }
        body.push(r_prog(format!("「{}」", prog_label(a))));
        body.push(r_main("占用 "));
        body.push(r_metric(pct(a.cpu)));
        body.push(r_main(" CPU"));
        if a.count > 1 {
            body.push(r_main(format!("（{} 个进程）", a.count)));
        }
        if let Some(act) = activity(&a.key) {
            body.push(r_main("，"));
            body.push(r_main(act));
        }
        body.push(r_main("，是当前最吃 CPU 的程序"));
    } else {
        let a = &ctx.apps[culprits[0]];
        let b = &ctx.apps[culprits[1]];
        let fg_in = ctx.fg_idx.is_some_and(|f| culprits.contains(&f));
        if fg_in {
            body.push(r_main("你正在使用的"));
        }
        body.push(r_prog(format!("「{}」", prog_label(a))));
        body.push(r_main(if fg_in { "与" } else { "和" }));
        body.push(r_prog(format!("「{}」", prog_label(b))));
        body.push(r_main("合计占用 "));
        body.push(r_metric(pct(a.cpu + b.cpu)));
        body.push(r_main(" CPU，是当前最吃 CPU 的程序"));
    }
    let key = format!("cpu::{}", key_names.join("+"));
    let detail = append_detail(
        &culprit_detail(&ctx.apps, culprits, ctx.fg_idx),
        &format!("总占用 {}", pct(ctx.cpu)),
    );
    with_target(
        build_caption(tag, sev, prio, key, body, detail),
        culprits.first().map(|&i| mk_target(&ctx.apps[i])),
    )
}

fn mem_caption(ctx: &Ctx, culprits: &[usize], crit: bool, prio: u32) -> Caption {
    let sev = if crit { 2 } else { 1 };
    let tag = "内存";
    let mut body: Vec<Run> = Vec::new();
    let key_names: Vec<String> = culprits.iter().map(|&i| prog_label(&ctx.apps[i])).collect();
    let used_bytes = (ctx.mem_total as f64 * ctx.mem as f64 / 100.0).max(0.0);
    let culprit_sum: u64 = culprits.iter().map(|&i| ctx.apps[i].mem).sum();
    // 同样：前两名加起来不到已用内存的三成，说明内存分散在很多程序里。
    let dispersed = !culprits.is_empty() && (culprit_sum as f64) < used_bytes * 0.35;
    if culprits.is_empty() {
        body.push(r_main("内存使用率已达 "));
        body.push(r_metric(pct(ctx.mem)));
        body.push(r_main("，正在确认是哪个程序"));
    } else if dispersed {
        body.push(r_main("内存使用率已达 "));
        body.push(r_metric(pct(ctx.mem)));
        body.push(r_main("："));
        for (k, &i) in culprits.iter().enumerate() {
            if k > 0 {
                body.push(r_main("、"));
            }
            let a = &ctx.apps[i];
            body.push(r_prog(format!("「{}」", prog_label(a))));
            body.push(r_main("占 "));
            body.push(r_metric(fmt_ram(a.mem)));
        }
        body.push(r_main("，其余 "));
        body.push(r_metric(fmt_ram((used_bytes - culprit_sum as f64).max(0.0) as u64)));
        body.push(r_main(" 分散在多个程序里"));
    } else if culprits.len() == 1 {
        let a = &ctx.apps[culprits[0]];
        if ctx.fg_idx == Some(culprits[0]) {
            body.push(r_main("你正在使用的"));
        }
        body.push(r_prog(format!("「{}」", prog_label(a))));
        body.push(r_main("占用 "));
        body.push(r_metric(fmt_ram(a.mem)));
        body.push(r_main(" 内存"));
        if ctx.mem_total > 0 {
            body.push(r_main("（占总内存 "));
            let share = (a.mem as f64 / ctx.mem_total as f64 * 100.0) as f32;
            body.push(r_metric(pct(share)));
            body.push(r_main("）"));
        }
        if let Some(act) = activity(&a.key) {
            body.push(r_main("，"));
            body.push(r_main(act));
        }
        body.push(r_main("，内存使用率已达 "));
        body.push(r_metric(pct(ctx.mem)));
    } else {
        let a = &ctx.apps[culprits[0]];
        let b = &ctx.apps[culprits[1]];
        body.push(r_prog(format!("「{}」", prog_label(a))));
        body.push(r_main("和"));
        body.push(r_prog(format!("「{}」", prog_label(b))));
        body.push(r_main("合计占用 "));
        body.push(r_metric(fmt_ram(a.mem + b.mem)));
        body.push(r_main(" 内存，内存使用率已达 "));
        body.push(r_metric(pct(ctx.mem)));
    }
    let key = format!("mem::{}", key_names.join("+"));
    let detail = append_detail(
        &culprit_detail(&ctx.apps, culprits, ctx.fg_idx),
        &format!("内存 {}", pct(ctx.mem)),
    );
    with_target(
        build_caption(tag, sev, prio, key, body, detail),
        culprits.first().map(|&i| mk_target(&ctx.apps[i])),
    )
}

fn cpu_mem_caption(
    ctx: &Ctx,
    cpu_culprits: &[usize],
    mem_culprits: &[usize],
    crit: bool,
    prio: u32,
) -> Caption {
    let sev = if crit { 2 } else { 1 };
    // 合并两边元凶，至多两个、去重
    let mut merged: Vec<usize> = Vec::new();
    for &i in cpu_culprits.iter().chain(mem_culprits.iter()) {
        if !merged.contains(&i) && merged.len() < 2 {
            merged.push(i);
        }
    }
    let names: Vec<String> = merged.iter().map(|&i| prog_label(&ctx.apps[i])).collect();
    let mut body: Vec<Run> = Vec::new();
    if merged.is_empty() {
        body.push(r_main("CPU 和内存同时吃紧：CPU "));
        body.push(r_metric(pct(ctx.cpu)));
        body.push(r_main("、内存 "));
        body.push(r_metric(pct(ctx.mem)));
    } else if merged.len() == 1 {
        let a = &ctx.apps[merged[0]];
        if ctx.fg_idx == Some(merged[0]) {
            body.push(r_main("你正在使用的"));
        }
        body.push(r_prog(format!("「{}」", prog_label(a))));
        body.push(r_main("让 CPU 和内存同时吃紧：CPU "));
        body.push(r_metric(pct(ctx.cpu)));
        body.push(r_main("、内存 "));
        body.push(r_metric(pct(ctx.mem)));
    } else {
        let a = &ctx.apps[merged[0]];
        let b = &ctx.apps[merged[1]];
        body.push(r_prog(format!("「{}」", prog_label(a))));
        body.push(r_main("和"));
        body.push(r_prog(format!("「{}」", prog_label(b))));
        body.push(r_main("让 CPU 和内存同时吃紧：CPU "));
        body.push(r_metric(pct(ctx.cpu)));
        body.push(r_main("、内存 "));
        body.push(r_metric(pct(ctx.mem)));
    }
    let key = format!("cpumem::{}", names.join("+"));
    let detail = culprit_detail(&ctx.apps, &merged, ctx.fg_idx);
    with_target(
        build_caption("CPU + 内存", sev, prio, key, body, detail),
        merged.first().map(|&i| mk_target(&ctx.apps[i])),
    )
}

fn disk_caption(ctx: &Ctx, culprits: &[usize], crit: bool, prio: u32) -> Caption {
    let sev = if crit { 2 } else { 1 };
    let mut cond_parts: Vec<String> = Vec::new();
    if ctx.disk_lat >= 1.0 {
        cond_parts.push(format!("响应 {:.0} ms", ctx.disk_lat));
    }
    if ctx.disk_q >= 0.5 {
        cond_parts.push(format!("队列 {:.1}", ctx.disk_q));
    }
    if ctx.disk_busy >= 50.0 {
        cond_parts.push(format!("忙 {}", pct(ctx.disk_busy as f32)));
    }
    if cond_parts.is_empty() {
        cond_parts.push(format!("响应 {:.1} ms", ctx.disk_lat));
    }
    let cond = cond_parts.join("、");
    let mut body: Vec<Run> = Vec::new();
    let mut key_names: Vec<String> = Vec::new();
    if let Some(&i) = culprits.first() {
        let a = &ctx.apps[i];
        key_names.push(prog_label(a));
        body.push(r_prog(format!("「{}」", prog_label(a))));
        // 只有达到 10 MB/s 才称得上"大量读写"，几 MB/s 的普通写入别夸大。
        if a.disk >= 10.0 * 1024.0 * 1024.0 {
            body.push(r_main("正在大量读写磁盘（"));
        } else {
            body.push(r_main("正在读写磁盘（"));
        }
        body.push(r_metric(fmt_rate(a.disk)));
        body.push(r_main("）"));
        if let Some(act) = activity(&a.key) {
            body.push(r_main("，"));
            body.push(r_main(act));
        }
        body.push(r_main("，"));
        body.push(r_main(cond.clone()));
        body.push(r_main("，打开文件会变慢"));
    } else {
        body.push(r_main("磁盘"));
        body.push(r_main(cond.clone()));
        body.push(r_main("，打开文件会变慢"));
    }
    let key = format!("disk::{}", key_names.join("+"));
    let detail = append_detail(&culprit_detail(&ctx.apps, culprits, ctx.fg_idx), &cond);
    with_target(
        build_caption("磁盘", sev, prio, key, body, detail),
        culprits.first().map(|&i| mk_target(&ctx.apps[i])),
    )
}

fn gpu_caption(ctx: &Ctx, culprits: &[usize], crit: bool, prio: u32) -> Caption {
    let sev = if crit { 2 } else { 1 };
    let mut body: Vec<Run> = Vec::new();
    let mut key_names: Vec<String> = Vec::new();
    // 触发原因分两种：GPU 算力吃满（掉帧）与显存快用满（新开程序卡顿），措辞要区分开。
    let gpu_busy = ctx.gpu >= GPU_WARN;
    if let Some(&i) = culprits.first() {
        let a = &ctx.apps[i];
        key_names.push(prog_label(a));
        body.push(r_prog(format!("「{}」", prog_label(a))));
        if gpu_busy {
            body.push(r_main("占用显卡 "));
            body.push(r_metric(pct(ctx.gpu)));
            if ctx.vram >= 0.5 {
                body.push(r_main("（显存 "));
                body.push(r_metric(pct(ctx.vram * 100.0)));
                body.push(r_main("）"));
            }
            body.push(r_main("，画面会掉帧"));
        } else {
            body.push(r_main("占用了 "));
            body.push(r_metric(pct(ctx.vram * 100.0)));
            body.push(r_main(" 显存（GPU "));
            body.push(r_metric(pct(ctx.gpu)));
            body.push(r_main("），显存快满了，新开程序可能卡顿"));
        }
    } else if gpu_busy {
        body.push(r_main("显卡占用 "));
        body.push(r_metric(pct(ctx.gpu)));
        body.push(r_main("，画面可能掉帧"));
    } else {
        body.push(r_main("显存占用已达 "));
        body.push(r_metric(pct(ctx.vram * 100.0)));
        body.push(r_main("（GPU "));
        body.push(r_metric(pct(ctx.gpu)));
        body.push(r_main("），显存快满了，新开程序可能卡顿"));
    }
    let key = format!("gpu::{}", key_names.join("+"));
    let detail = append_detail(
        &culprit_detail(&ctx.apps, culprits, ctx.fg_idx),
        &format!("GPU {} · 显存 {}", pct(ctx.gpu), pct(ctx.vram * 100.0)),
    );
    with_target(
        build_caption("显卡", sev, prio, key, body, detail),
        culprits.first().map(|&i| mk_target(&ctx.apps[i])),
    )
}

fn net_caption(ctx: &Ctx, culprits: &[usize], crit: bool, prio: u32) -> Caption {
    let sev = if crit { 2 } else { 1 };
    let mut issues: Vec<Vec<Run>> = Vec::new();
    if ctx.retrans_active {
        issues.push(vec![
            r_main("TCP 重传率 "),
            r_metric(pct((ctx.retrans * 100.0) as f32)),
        ]);
    }
    if ctx.net_lat >= NET_LAT_WARN {
        issues.push(vec![r_main("外网延迟 "), r_metric(format!("{:.0} ms", ctx.net_lat))]);
    }
    if let Some(w) = ctx.wifi {
        if w <= WIFI_WARN {
            issues.push(vec![
                r_main("Wi-Fi 信号 "),
                r_metric(format!("{w:.0} dBm")),
            ]);
        }
    }
    let mut key_parts: Vec<String> = Vec::new();
    if ctx.retrans_active {
        key_parts.push("retrans".into());
    }
    if ctx.net_lat >= NET_LAT_WARN {
        key_parts.push("lat".into());
    }
    if ctx.wifi.is_some_and(|w| w <= WIFI_WARN) {
        key_parts.push("wifi".into());
    }

    let mut body: Vec<Run> = Vec::new();
    let mut key_names: Vec<String> = Vec::new();
    if let Some(&i) = culprits.first() {
        let a = &ctx.apps[i];
        key_names.push(prog_label(a));
        body.push(r_prog(format!("「{}」", prog_label(a))));
        body.push(r_main("正在占用网络（"));
        body.push(r_metric(fmt_rate(a.net)));
        body.push(r_main("），"));
        body.extend(join_runs(issues.clone(), "、"));
        body.push(r_main("，网页和下载会变慢"));
    } else {
        body.extend(join_runs(issues.clone(), "、"));
        body.push(r_main("，网页和下载会变慢"));
    }
    let key = format!("net::{}::{}", key_parts.join("+"), key_names.join("+"));
    let detail = append_detail(
        &culprit_detail(&ctx.apps, culprits, ctx.fg_idx),
        &format!(
            "下行 {} · 重传 {}",
            fmt_rate(ctx.snap.network.total_rx_bytes_per_sec),
            pct((ctx.retrans * 100.0) as f32)
        ),
    );
    with_target(
        build_caption("网络", sev, prio, key, body, detail),
        culprits.first().map(|&i| mk_target(&ctx.apps[i])),
    )
}

fn dpc_caption(ctx: &Ctx, crit: bool, prio: u32) -> Caption {
    let sev = if crit { 2 } else { 1 };
    let body = vec![
        r_main("驱动处理偏高（DPC "),
        r_metric(format!("{:.1}%", ctx.dpc)),
        r_main("、中断 "),
        r_metric(format!("{:.1}%", ctx.irq)),
        r_main("），鼠标键盘和声音可能有延迟"),
    ];
    let detail = detail_text(
        "延迟过程调用占用处理器时间过高：常见于网卡、显卡、存储驱动或安全软件".to_string(),
    );
    build_caption("驱动", sev, prio, "dpc".to_string(), body, detail)
}

fn handle_caption(ctx: &Ctx, idx: usize, crit: bool) -> Caption {
    let a = &ctx.apps[idx];
    let prio = if crit { 78 } else { 48 };
    let sev = if crit { 2 } else { 1 };
    let body = vec![
        r_prog(format!("「{}」", prog_label(a))),
        r_main("打开了 "),
        r_metric(fmt_handles(a.handles)),
        r_main(" 个句柄，疑似句柄泄漏，界面会越来越卡"),
    ];
    let key = format!("handles::{}", prog_label(a));
    let detail = culprit_detail(&ctx.apps, &[idx], ctx.fg_idx);
    with_target(
        build_caption("句柄", sev, prio, key, body, detail),
        Some(mk_target(a)),
    )
}

fn jitter_caption(
    ctx: &Ctx,
    cause: &Option<(u32, &'static str, Vec<usize>)>,
    crit: bool,
    has_cause: bool,
) -> Caption {
    let sev = if crit { 2 } else { 1 };
    let prio = if crit { 96 } else { 76 };
    let mut body: Vec<Run> = vec![
        r_main("系统正在卡顿：实测帧间隔 "),
        r_metric(format!("{:.0} ms", ctx.jitter)),
        r_main(format!("（正常 {:.0} ms），", JITTER_NORMAL)),
    ];
    let mut key_part = String::new();
    let mut detail = Vec::new();
    if has_cause {
        if let Some((_, kind, culprits)) = cause {
            key_part = format!("{kind}:{}", culprits.iter().map(|&i| prog_label(&ctx.apps[i])).collect::<Vec<_>>().join("+"));
            match *kind {
                "cpu" if !culprits.is_empty() => {
                    let a = &ctx.apps[culprits[0]];
                    body.push(r_main("主因是 "));
                    body.push(r_prog(format!("「{}」", prog_label(a))));
                    body.push(r_main(" 占用 "));
                    body.push(r_metric(pct(a.cpu)));
                    body.push(r_main(" CPU"));
                    detail = culprit_detail(&ctx.apps, culprits, ctx.fg_idx);
                }
                "mem" if !culprits.is_empty() => {
                    let a = &ctx.apps[culprits[0]];
                    body.push(r_main("主因是 "));
                    body.push(r_prog(format!("「{}」", prog_label(a))));
                    body.push(r_main(" 占用 "));
                    body.push(r_metric(fmt_ram(a.mem)));
                    body.push(r_main(" 内存，使用率 "));
                    body.push(r_metric(pct(ctx.mem)));
                    detail = culprit_detail(&ctx.apps, culprits, ctx.fg_idx);
                }
                "disk" => {
                    body.push(r_main("主因是 磁盘响应 "));
                    body.push(r_metric(format!("{:.0} ms", ctx.disk_lat)));
                    body.push(r_main("、忙 "));
                    body.push(r_metric(pct(ctx.disk_busy as f32)));
                    detail = culprit_detail(&ctx.apps, culprits, ctx.fg_idx);
                }
                "gpu" => {
                    body.push(r_main("主因是 显卡占用 "));
                    body.push(r_metric(pct(ctx.gpu)));
                    detail = culprit_detail(&ctx.apps, culprits, ctx.fg_idx);
                }
                "net" => {
                    body.push(r_main("主因是 网络重传率 "));
                    body.push(r_metric(pct((ctx.retrans * 100.0) as f32)));
                    body.push(r_main("、外网延迟 "));
                    body.push(r_metric(format!("{:.0} ms", ctx.net_lat)));
                }
                "dpc" => {
                    body.push(r_main("主因是 驱动处理 "));
                    body.push(r_metric(format!("DPC {:.1}%", ctx.dpc)));
                }
                _ => {
                    body.push(r_main("主因与后台程序占用有关"));
                }
            }
        }
    } else {
        body.push(r_main("CPU、内存、磁盘指标都正常，可能是瞬时高峰或驱动延迟"));
        key_part = "metrics-ok".into();
        detail = detail_text(format!(
            "CPU {} · 内存 {} · 磁盘 {:.0} ms · 重传 {}",
            pct(ctx.cpu),
            pct(ctx.mem),
            ctx.disk_lat,
            pct((ctx.retrans * 100.0) as f32)
        ));
    }
    with_target(
        build_caption("卡顿", sev, prio, format!("jitter::{key_part}"), body, detail),
        cause
            .as_ref()
            .and_then(|(_, _, cs)| cs.first())
            .map(|&i| mk_target(&ctx.apps[i])),
    )
}

fn normal_caption(ctx: &Ctx, cpu_sorted: &[usize]) -> Caption {
    let mut body: Vec<Run> = Vec::new();
    let mut key_name = String::new();
    let detail;
    // 存量提醒：显存/磁盘空间快满了，虽然不影响性能，也要在句子里点出来，
    // 不能让字幕一直只报"一切正常"。
    let vram_trouble = ctx.vram >= VRAM_FULL_WARN;
    // 硬盘很大时 80% 仍有上百 GB 余量，不算问题；只有 >=90% 或剩余很少才提醒。
    let vol_trouble = ctx.vol.as_ref().is_some_and(|v| {
        v.pct >= VOLUME_USAGE_WARN || (v.pct >= 85.0 && v.avail < 20 * 1024 * 1024 * 1024)
    });
    let stock_crit = (vram_trouble && ctx.vram >= VRAM_FULL_CRIT)
        || (vol_trouble && ctx.vol.as_ref().is_some_and(|v| v.pct >= VOLUME_USAGE_CRIT));
    // 显存是被谁占去的：列出来，不能只报"显存快满"。
    let vram_culprit = if vram_trouble {
        let sorted = sorted_idx(&ctx.apps, |a| a.gpu_mem as f64);
        sorted
            .first()
            .copied()
            .filter(|&i| ctx.apps[i].gpu_mem >= 200 * 1024 * 1024)
    } else {
        None
    };
    // 细节里始终带上显存与磁盘空间占用，紧张时补上容量/剩余空间。
    let mut stock_tail = String::new();
    if ctx.vram_total > 0 {
        stock_tail.push_str(&format!(" · 显存 {:.0}%", ctx.vram * 100.0));
    }
    if let Some(v) = ctx.vol.as_ref() {
        if vol_trouble {
            stock_tail.push_str(&format!(
                " · {} {:.0}%（剩 {}）",
                drive_label(&v.mount),
                v.pct,
                fmt_ram(v.avail)
            ));
        } else {
            stock_tail.push_str(&format!(" · {} {:.0}%", drive_label(&v.mount), v.pct));
        }
    }
    body.push(r_main(match (vram_trouble, vol_trouble) {
        (false, false) => "系统流畅 · ",
        (true, false) => "性能流畅，但显存偏高 · ",
        (false, true) => "性能流畅，但磁盘空间偏紧 · ",
        (true, true) => "性能流畅，但显存偏高、磁盘空间偏紧 · ",
    }));
    if let Some(fg) = ctx.fg_idx {
        let a = &ctx.apps[fg];
        key_name = prog_label(a);
        if a.system {
            body.push(r_main("正在使用系统程序"));
        } else {
            body.push(r_main("你正在使用"));
        }
        body.push(r_prog(format!("「{}」", prog_label(a))));
        body.push(r_main(" · "));
        let mut d = format!("{}（{}）", kind_label(a), a.name);
        if a.count > 1 {
            d.push_str(&format!("，{} 个进程", a.count));
        }
        if let Some(exe) = a.exe.as_deref() {
            d.push_str(" · ");
            d.push_str(&ellipsis_mid(exe, 76));
            d.push('\u{2}');
        }
        if ctx.disk_lat > 0.0 {
            d.push_str(&format!(" · 磁盘 {:.1} ms", ctx.disk_lat));
        }
        if ctx.net_lat > 0.0 {
            d.push_str(&format!(" · 外网 {:.0} ms", ctx.net_lat));
        }
        d.push_str(&stock_tail);
        detail = detail_text(d);
    } else {
        detail = detail_text(format!(
            "磁盘 {:.1} ms · 外网 {:.0} ms · 重传 {}{stock_tail}",
            ctx.disk_lat,
            ctx.net_lat,
            pct((ctx.retrans * 100.0) as f32)
        ));
    }
    body.push(r_main("CPU "));
    body.push(r_metric(pct(ctx.cpu)));
    body.push(r_main(" · 内存 "));
    body.push(r_metric(pct(ctx.mem)));
    // 没到告警线但已经不算闲的"最忙程序"
    if let Some(&top) = cpu_sorted.first() {
        let a = &ctx.apps[top];
        if a.cpu >= 25.0 && Some(top) != ctx.fg_idx {
            body.push(r_main(" · 后台最忙 "));
            body.push(r_prog(format!("「{}」", prog_label(a))));
            body.push(r_metric(format!(" {}", pct(a.cpu))));
        }
    }
    if vram_trouble {
        body.push(r_main(" · 显存 "));
        body.push(r_metric(pct(ctx.vram * 100.0)));
        if let Some(i) = vram_culprit {
            let a = &ctx.apps[i];
            body.push(r_main("（快满，主要是"));
            body.push(r_prog(format!("「{}」", prog_label(a))));
            body.push(r_main("占用）"));
        } else {
            body.push(r_main("（快满）"));
        }
    }
    if vol_trouble {
        if let Some(v) = ctx.vol.as_ref() {
            body.push(r_main(format!(" · {}", drive_label(&v.mount))));
            body.push(r_main("已用 "));
            body.push(r_metric(pct(v.pct as f32)));
            body.push(r_main("（剩 "));
            body.push(r_metric(fmt_ram(v.avail)));
            body.push(r_main("）"));
        }
    }
    let key = format!("normal::{key_name}");
    let (tag, sev) = if stock_crit {
        ("告警", 2)
    } else if vram_trouble || vol_trouble {
        ("提醒", 1)
    } else {
        ("正常", 0)
    };
    with_target(
        build_caption(tag, sev, 10, key, body, detail),
        ctx.fg_idx.map(|i| mk_target(&ctx.apps[i])),
    )
}

// ======================= 渲染 =======================

/// 同尺寸的 32bpp 灰度文字遮罩（GDI 只往上画字）。
struct MaskDib {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl MaskDib {
    unsafe fn new(w: i32, h: i32) -> Option<Self> {
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        ReleaseDC(null_mut(), screen);
        if dc.is_null() {
            return None;
        }
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB as u32;
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp as HGDIOBJ);
        Some(Self {
            dc,
            bmp,
            old,
            bits: bits as *mut u8,
            w,
            h,
        })
    }

    fn clear(&mut self) {
        unsafe { std::ptr::write_bytes(self.bits, 0, (self.w as usize) * (self.h as usize) * 4) }
    }

    fn bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(self.bits, (self.w as usize) * (self.h as usize) * 4)
        }
    }
}

impl Drop for MaskDib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp as HGDIOBJ);
            DeleteDC(self.dc);
        }
    }
}

unsafe fn make_font(px: i32, bold: bool) -> HFONT {
    let mut lf: LOGFONTW = std::mem::zeroed();
    lf.lfHeight = -px.max(8);
    lf.lfWeight = if bold { FW_BOLD } else { FW_NORMAL };
    lf.lfCharSet = DEFAULT_CHARSET;
    lf.lfOutPrecision = OUT_DEFAULT_PRECIS;
    lf.lfClipPrecision = CLIP_DEFAULT_PRECIS;
    lf.lfQuality = ANTIALIASED_QUALITY as u8;
    lf.lfPitchAndFamily = DEFAULT_PITCH | FF_SWISS;
    let name: Vec<u16> = FACE.encode_utf16().collect();
    let n = name.len().min(31);
    lf.lfFaceName[..n].copy_from_slice(&name[..n]);
    CreateFontIndirectW(&lf)
}

fn text_width(dc: HDC, s: &str) -> i32 {
    let w: Vec<u16> = s.encode_utf16().collect();
    if w.is_empty() {
        return 0;
    }
    let mut sz = SIZE { cx: 0, cy: 0 };
    unsafe {
        GetTextExtentPoint32W(dc, w.as_ptr(), w.len() as i32, &mut sz);
    }
    sz.cx
}

/// 每种样式写到哪个颜色通道：红=正文，绿=程序名，蓝=指标数值。
/// 第二行细节也写红通道，但亮度降到约 69%，自然变成浅灰。
fn channel_color(style: Style) -> u32 {
    match style {
        Style::Main => 0x0000_00FF,
        Style::Program => 0x0000_FF00,
        Style::Metric => 0x00FF_0000,
        Style::Detail => 0x0000_00AF,
        // 按钮上的文字统一用白色（主通道），背景色单独画在表面缓冲上。
        Style::ButtonKill | Style::ButtonOpen | Style::ButtonFreeze => 0x0000_00FF,
    }
}

const COLOR_MAIN: (u8, u8, u8) = (244, 247, 252);
const COLOR_PROG: (u8, u8, u8) = (125, 232, 255);
const COLOR_OK: (u8, u8, u8) = (126, 236, 178);
const COLOR_WARN: (u8, u8, u8) = (255, 205, 92);
const COLOR_CRIT: (u8, u8, u8) = (255, 112, 100);

fn severity_color(sev: u8) -> (u8, u8, u8) {
    match sev {
        0 => COLOR_OK,
        1 => COLOR_WARN,
        _ => COLOR_CRIT,
    }
}

/// 按行画圆角矩形（用矩形条拼出圆角，不需要 GDI+）。
fn draw_round_rect(
    s: &mut Surface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    color: (u8, u8, u8),
    alpha: f32,
) {
    let r = r.min(w / 2).min(h / 2).max(0);
    for row in 0..h {
        let dy = if row < r {
            r - row
        } else if row >= h - r {
            row - (h - r - 1)
        } else {
            0
        };
        let inset = if dy > 0 {
            let rr = (r * r - dy * dy).max(0) as f32;
            (r as f32 - rr.sqrt()).round() as i32
        } else {
            0
        };
        s.rect_raw(x + inset, y + row, w - inset * 2, 1, color, alpha);
    }
}

struct BtnMetrics {
    kill_w: i32,
    open_w: i32,
    freeze_w: i32,
    h: i32,
    gap: i32,
}

/// 把文本里的占位符拆成独立的按钮 Run。
fn split_markers(runs: &[Run]) -> Vec<Run> {
    let mut out = Vec::new();
    for r in runs {
        let mut cur = String::new();
        for ch in r.text.chars() {
            if ch == MARK_KILL || ch == MARK_OPEN || ch == MARK_FREEZE {
                if !cur.is_empty() {
                    out.push(Run {
                        text: std::mem::take(&mut cur),
                        style: r.style,
                    });
                }
                out.push(Run {
                    text: ch.to_string(),
                    style: if ch == MARK_KILL {
                        Style::ButtonKill
                    } else if ch == MARK_OPEN {
                        Style::ButtonOpen
                    } else {
                        Style::ButtonFreeze
                    },
                });
            } else {
                cur.push(ch);
            }
        }
        if !cur.is_empty() {
            out.push(Run { text: cur, style: r.style });
        }
    }
    out
}

/// 主行：在第一个程序名（青色）后面依次插入"冻结"与"强制关闭"按钮占位符。
fn inject_proc_markers(main: &[Run], freezable: bool, killable: bool) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::new();
    let mut done = !(freezable || killable);
    for r in main {
        out.push(r.clone());
        if !done && r.style == Style::Program {
            if freezable {
                out.push(r_main(MARK_FREEZE.to_string()));
            }
            if killable {
                out.push(r_main(MARK_KILL.to_string()));
            }
            done = true;
        }
    }
    split_markers(&out)
}

/// 一行（含行内按钮）的总宽度。
fn segments_width(dc: HDC, font: HFONT, segs: &[Run], bm: &BtnMetrics) -> i32 {
    unsafe {
        SelectObject(dc, font);
    }
    let mut w = 0;
    for r in segs {
        match r.style {
            Style::ButtonKill => w += bm.kill_w + bm.gap * 2,
            Style::ButtonOpen => w += bm.open_w + bm.gap * 2,
            Style::ButtonFreeze => w += bm.freeze_w + bm.gap * 2,
            _ => w += text_width(dc, &r.text),
        }
    }
    w
}

/// 画一行文字（含行内按钮），并记录按钮矩形。
#[allow(clippy::too_many_arguments)]
unsafe fn draw_segments(
    m: &MaskDib,
    font: HFONT,
    btn_font: HFONT,
    segs: &[Run],
    x0: i32,
    y0: i32,
    line_px: i32,
    max_x: i32,
    bm: &BtnMetrics,
    surface: &mut Surface,
    buttons: &mut Vec<(RECT, u8)>,
    frozen: bool,
) {
    SelectObject(m.dc, font);
    SetBkMode(m.dc, TRANSPARENT);
    let mut x = x0;
    for run in segs {
        if matches!(
            run.style,
            Style::ButtonKill | Style::ButtonOpen | Style::ButtonFreeze
        ) {
            // kind：0 = 打开目录，1 = 强制关闭，2 = 冻结/解冻
            let (kind, text, bw, bg) = match run.style {
                Style::ButtonKill => (1u8, BTN_KILL_TEXT, bm.kill_w, (168, 44, 52)),
                Style::ButtonOpen => (0u8, BTN_OPEN_TEXT, bm.open_w, (20, 104, 122)),
                _ => (
                    2u8,
                    if frozen {
                        BTN_UNFREEZE_TEXT
                    } else {
                        BTN_FREEZE_TEXT
                    },
                    bm.freeze_w,
                    if frozen { (24, 130, 88) } else { (40, 96, 160) },
                ),
            };
            x += bm.gap;
            if x + bw > max_x {
                break;
            }
            let by = y0 + ((line_px - bm.h) / 2);
            draw_round_rect(surface, x, by, bw, bm.h, bm.h / 2, bg, 0.92);
            let wide: Vec<u16> = text.encode_utf16().collect();
            SelectObject(m.dc, btn_font);
            SetTextColor(m.dc, 0x0000_00FF);
            let mut sz = SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(m.dc, wide.as_ptr(), wide.len() as i32, &mut sz);
            let tx = x + (bw - sz.cx) / 2;
            let ty = by + (bm.h - sz.cy) / 2;
            TextOutW(m.dc, tx, ty, wide.as_ptr(), wide.len() as i32);
            SelectObject(m.dc, font);
            buttons.push((
                RECT {
                    left: x,
                    top: by,
                    right: x + bw,
                    bottom: by + bm.h,
                },
                kind,
            ));
            x += bw + bm.gap;
            continue;
        }
        let wide: Vec<u16> = run.text.encode_utf16().collect();
        if wide.is_empty() {
            continue;
        }
        if x >= max_x {
            break;
        }
        let mut sz = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(m.dc, wide.as_ptr(), wide.len() as i32, &mut sz);
        SetTextColor(m.dc, channel_color(run.style));
        if x + sz.cx <= max_x {
            TextOutW(m.dc, x, y0, wide.as_ptr(), wide.len() as i32);
            x += sz.cx;
        } else {
            // 放不下就逐字截断，绝不让文字溢出卡片
            let avail = max_x - x;
            let mut n = wide.len();
            while n > 1 {
                GetTextExtentPoint32W(m.dc, wide.as_ptr(), n as i32, &mut sz);
                if sz.cx <= avail {
                    break;
                }
                n -= 1;
            }
            if n > 0 && sz.cx <= avail {
                TextOutW(m.dc, x, y0, wide.as_ptr(), n as i32);
            }
            break;
        }
    }
}

fn parent_dir_of(exe: &str) -> String {
    match std::path::Path::new(exe).parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_string_lossy().to_string(),
        _ => exe.to_string(),
    }
}

fn clear_hits() {
    HIT.lock().unwrap_or_else(|e| e.into_inner()).buttons.clear();
}

unsafe extern "system" fn subtitle_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            let x = (lparam as usize & 0xFFFF) as i16 as i32;
            let y = ((lparam as usize >> 16) & 0xFFFF) as i16 as i32;
            let mut pt = POINT { x, y };
            ScreenToClient(hwnd, &mut pt);
            let hit = {
                let st = HIT.lock().unwrap_or_else(|e| e.into_inner());
                st.buttons.iter().any(|b| {
                    pt.x >= b.rect.left
                        && pt.x < b.rect.right
                        && pt.y >= b.rect.top
                        && pt.y < b.rect.bottom
                })
            };
            // 只有按钮区域接收鼠标，其余部分让鼠标穿透到下面的窗口。
            if hit {
                HTCLIENT as LRESULT
            } else {
                HTTRANSPARENT as LRESULT
            }
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_SETCURSOR => {
            // 只有移到行内按钮上才变成小手，其余位置保持普通箭头。
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            ScreenToClient(hwnd, &mut pt);
            let over = {
                let st = HIT.lock().unwrap_or_else(|e| e.into_inner());
                st.buttons.iter().any(|b| {
                    pt.x >= b.rect.left
                        && pt.x < b.rect.right
                        && pt.y >= b.rect.top
                        && pt.y < b.rect.bottom
                })
            };
            let cur = LoadCursorW(null_mut(), if over { IDC_HAND } else { IDC_ARROW });
            SetCursor(cur);
            1
        }
        WM_LBUTTONDOWN => {
            let pt = POINT {
                x: (lparam as usize & 0xFFFF) as i16 as i32,
                y: ((lparam as usize >> 16) & 0xFFFF) as i16 as i32,
            };
            let mut st = HIT.lock().unwrap_or_else(|e| e.into_inner());
            let act = st
                .buttons
                .iter()
                .find(|b| {
                    pt.x >= b.rect.left
                        && pt.x < b.rect.right
                        && pt.y >= b.rect.top
                        && pt.y < b.rect.bottom
                })
                .map(|b| b.action.clone());
            if let Some(action) = act {
                let now = Instant::now();
                let double = st.last_down.is_some_and(|(t, lx, ly)| {
                    now.duration_since(t) <= Duration::from_millis(500)
                        && (lx - pt.x).abs() <= 6
                        && (ly - pt.y).abs() <= 6
                });
                if double {
                    st.last_down = None;
                    st.pending.push(action);
                } else {
                    st.last_down = Some((now, pt.x, pt.y));
                }
            } else {
                st.last_down = None;
            }
            0
        }
        WM_LBUTTONUP => 0,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 字幕控制器：负责选句、去抖、淡入淡出与绘制。
pub struct Subtitle {
    surface: Option<Surface>,
    mask: Option<MaskDib>,
    font_main: HFONT,
    font_detail: HFONT,
    font_btn: HFONT,
    main_px: i32,
    detail_px: i32,
    btn_px: i32,
    scale: f32,
    /// 是否贴在系统任务栏的图标空档里（否则退回悬浮在任务栏上方）。
    taskbar: bool,
    current: Option<Caption>,
    current_since: Instant,
    last_refresh: Instant,
    fade: f32,
    muted: bool,
}

#[derive(Clone, Copy)]
struct Geom {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    taskbar: bool,
    main_px: i32,
    detail_px: i32,
    btn_px: i32,
}

/// 找出系统任务栏上"没有图标"的最大空档（在图标区与系统托盘之间，自适应图标位置）。
/// 返回 (任务栏矩形, 空档矩形)。
unsafe fn taskbar_free_gap(work: &RECT) -> Option<(RECT, RECT)> {
    let cls = wide_nul("Shell_TrayWnd");
    let tray = FindWindowW(cls.as_ptr(), null());
    if tray.is_null() || IsWindowVisible(tray) == 0 {
        return None;
    }
    let mut tb: RECT = std::mem::zeroed();
    if GetWindowRect(tray, &mut tb) == 0 {
        return None;
    }
    let tw = tb.right - tb.left;
    let th = tb.bottom - tb.top;
    // 只处理水平贴在屏幕底/顶的任务栏；自动隐藏时工作区与任务栏不再相邻，退回悬浮模式。
    if th < 24 || th > 96 || tw < th * 4 {
        return None;
    }
    let at_bottom = (tb.top - work.bottom).abs() <= 2;
    let at_top = (tb.bottom - work.top).abs() <= 2;
    if !at_bottom && !at_top {
        return None;
    }

    struct Acc {
        icons: Option<RECT>,
        tray: Option<RECT>,
    }
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> i32 {
        let acc = &mut *(l as *mut Acc);
        let mut buf = [0u16; 128];
        let n = GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32);
        if n <= 0 {
            return 1;
        }
        let cls = String::from_utf16_lossy(&buf[..n as usize]);
        if cls == "MSTaskSwWClass" || cls == "ReBarWindow32" {
            let mut r: RECT = std::mem::zeroed();
            if IsWindowVisible(h) != 0 && GetWindowRect(h, &mut r) != 0 && r.right > r.left {
                acc.icons = Some(match acc.icons {
                    None => r,
                    Some(o) => RECT {
                        left: o.left.min(r.left),
                        top: o.top.min(r.top),
                        right: o.right.max(r.right),
                        bottom: o.bottom.max(r.bottom),
                    },
                });
            }
        } else if cls == "TrayNotifyWnd" {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(h, &mut r) != 0 && r.right > r.left {
                acc.tray = Some(r);
            }
        }
        1
    }
    let mut acc = Acc {
        icons: None,
        tray: None,
    };
    EnumChildWindows(tray, Some(cb), &mut acc as *mut _ as LPARAM);
    let tray_r = acc.tray?;

    // 左边留出"开始"按钮区域，右边到系统托盘左沿为止。
    let start_w = (56.0 * (th as f32 / 48.0)).round() as i32;
    let usable_left = tb.left + start_w;
    let usable_right = tray_r.left.min(tb.right);
    if usable_right - usable_left < 120 {
        return None;
    }
    // 图标区左右两侧都可能是空档，取更宽的那一块；图标变多/右移时这块会被挤小。
    let (l, r) = if let Some(ic) = acc.icons {
        let candidates = [
            (usable_left, ic.left.clamp(usable_left, usable_right)),
            (ic.right.clamp(usable_left, usable_right), usable_right),
        ];
        let best = candidates
            .into_iter()
            .max_by_key(|(a, b)| (b - a).max(0))?;
        best
    } else {
        (usable_left, usable_right)
    };
    if r - l < 260 {
        return None;
    }
    Some((
        tb,
        RECT {
            left: l,
            top: tb.top,
            right: r,
            bottom: tb.bottom,
        },
    ))
}

/// 计算字幕窗口的位置、尺寸与字号：
/// 优先贴进系统任务栏图标空档（自适应被图标挤占），找不到任务栏时退回悬浮在底部。
fn compute_geometry(work: &RECT, panel_x: i32, panel_w: i32, scale: f32) -> Geom {
    if let Some((tb, gap)) = unsafe { taskbar_free_gap(work) } {
        let th = tb.bottom - tb.top;
        let h = (th - 4).max(28);
        let main_px = (h as f32 * 0.40).round().clamp(13.0, 20.0) as i32;
        let detail_px = (h as f32 * 0.27).round().clamp(10.0, 15.0) as i32;
        return Geom {
            x: gap.left + 4,
            y: tb.top + 2,
            w: (gap.right - gap.left - 8).max(120),
            h,
            taskbar: true,
            main_px,
            detail_px,
            btn_px: detail_px.max(11),
        };
    }
    let mut left = work.left;
    let mut right = work.right;
    if panel_x <= work.left + 8 {
        left = panel_x + panel_w + 8;
    } else if panel_x + panel_w >= work.right - 8 {
        right = panel_x - 8;
    }
    let avail = (right - left).max(1);
    let w = ((1320.0 * scale).round() as i32)
        .min(avail)
        .max(300.min(avail));
    let h = (104.0 * scale).round() as i32;
    Geom {
        x: left + (avail - w) / 2,
        y: work.bottom - h - (18.0 * scale).round() as i32,
        w,
        h,
        taskbar: false,
        main_px: (22.0 * scale).round().max(12.0) as i32,
        detail_px: (13.5 * scale).round().max(9.0) as i32,
        btn_px: (14.0 * scale).round().max(9.0) as i32,
    }
}

impl Subtitle {
    /// 工作区尺寸变化（分辨率切换 / 任务栏变化 / 图标位置变化）后重新贴合任务栏空档。
    pub fn relayout(&mut self, work: &RECT, panel_x: i32, panel_w: i32) {
        let g = compute_geometry(work, panel_x, panel_w, self.scale);
        let Some(hwnd) = self.surface.as_ref().map(|s| s.hwnd) else {
            return;
        };
        let mut fonts_changed = false;
        if g.main_px != self.main_px || g.detail_px != self.detail_px || g.btn_px != self.btn_px {
            let (new_main, new_detail, new_btn) = unsafe {
                (
                    make_font(g.main_px, true),
                    make_font(g.detail_px, false),
                    make_font(g.btn_px, true),
                )
            };
            unsafe {
                DeleteObject(self.font_main);
                DeleteObject(self.font_detail);
                DeleteObject(self.font_btn);
            }
            self.font_main = new_main;
            self.font_detail = new_detail;
            self.font_btn = new_btn;
            self.main_px = g.main_px;
            self.detail_px = g.detail_px;
            self.btn_px = g.btn_px;
            fonts_changed = true;
        }
        if g.taskbar == self.taskbar && g.x == self.surface.as_ref().map(|s| s.x).unwrap_or(g.x)
            && g.y == self.surface.as_ref().map(|s| s.y).unwrap_or(g.y)
            && g.w == self.surface.as_ref().map(|s| s.w).unwrap_or(g.w)
            && g.h == self.surface.as_ref().map(|s| s.h).unwrap_or(g.h)
            && !fonts_changed
        {
            return;
        }
        self.taskbar = g.taskbar;
        unsafe {
            // 任务栏本身也是置顶窗口；重新 SetWindowPos 保证字幕压在任务栏上面。
            SetWindowPos(hwnd, HWND_TOPMOST, g.x, g.y, g.w, g.h, SWP_NOACTIVATE);
            if let Some(new_surface) = Surface::new(hwnd, g.x, g.y, g.w, g.h) {
                self.surface = Some(new_surface);
            }
            self.mask = MaskDib::new(g.w, g.h);
        }
        clear_hits();
        if self.current.is_some() {
            self.render_current();
            self.present();
        }
    }

    /// 在工作区底部创建字幕层：优先融进系统任务栏图标空档，否则悬浮在任务栏上方。
    pub unsafe fn new(work: &RECT, panel_x: i32, panel_w: i32) -> Self {
        let dpi = screen_dpi().max(96);
        let scale = dpi as f32 / 96.0;
        let g = compute_geometry(work, panel_x, panel_w, scale);
        let main_px = g.main_px;
        let detail_px = g.detail_px;
        let btn_px = g.btn_px;
        let taskbar = g.taskbar;
        let (x, y, w, h) = (g.x, g.y, g.w, g.h);
        let font_main = make_font(main_px, true);
        let font_detail = make_font(detail_px, false);
        let font_btn = make_font(btn_px, true);

        let class = wide_nul(CLASS);
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(subtitle_wndproc);
        wc.hInstance = GetModuleHandleW(null());
        wc.lpszClassName = class.as_ptr();
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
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
        let surface = if hwnd.is_null() {
            None
        } else {
            // 字幕要盖在所有窗口上面（像电影字幕），但不抢焦点、鼠标穿透。
            SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
            Surface::new(hwnd, x, y, w, h)
        };
        let mask = MaskDib::new(w, h);
        Self {
            surface,
            mask,
            font_main,
            font_detail,
            font_btn,
            main_px,
            detail_px,
            btn_px,
            scale,
            taskbar,
            current: None,
            current_since: Instant::now(),
            last_refresh: Instant::now(),
            fade: 0.0,
            muted: false,
        }
    }

    /// 关闭字幕显示（配置关了时每帧调用）。
    pub fn mute(&mut self) {
        self.muted = true;
        clear_hits();
    }

    /// 取走用户在字幕上双击按钮触发的动作（由面板主线程执行）。
    pub fn take_actions(&mut self) -> Vec<SubtitleAction> {
        let mut st = HIT.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut st.pending)
    }

    /// 冻结状态变化后立刻重绘当前句子（让"冻结"按钮马上变成"解冻"）。
    pub fn redraw(&mut self) {
        if self.current.is_some() && self.surface.is_some() {
            self.render_current();
            self.present();
        }
    }

    /// 每次新快照到达时调用：决定现在该说哪一句。
    /// 返回新换上的句子纯文本（用于日志），没换句返回 None。
    pub fn observe(&mut self, snap: &Snapshot, frame_interval_ms: f64) -> Option<String> {
        self.muted = false;
        if self.surface.is_none() {
            return None;
        }
        let cand = compose(snap, frame_interval_ms);
        let now = Instant::now();
        if let Some(cur) = self.current.as_ref() {
            if cur.key == cand.key {
                // 同一句话：数字过 2 秒再刷新一次，避免百分比每秒跳好几次。
                if self.last_refresh.elapsed() >= Duration::from_secs(2)
                    && cur.plain != cand.plain
                {
                    self.last_refresh = now;
                    self.current = Some(cand);
                    self.render_current();
                    self.present();
                }
                return None;
            }
            // 换句规则：更严重立即换；否则至少稳住 6 秒再换；
            // 再久（15 秒）也换一次，避免旧结论占着不走。
            let hold = now.duration_since(self.current_since);
            let should_switch = cand.priority > cur.priority
                || (hold >= Duration::from_secs(6) && cand.priority >= cur.priority)
                || hold >= Duration::from_secs(15);
            if !should_switch {
                return None;
            }
        }
        let plain = cand.plain.clone();
        self.current = Some(cand);
        self.current_since = now;
        self.last_refresh = now;
        // 切换时做一次淡入：先压暗一点再亮起来，提示"换了一句"。
        if self.fade > 0.5 {
            self.fade = 0.3;
        }
        self.render_current();
        self.present();
        Some(plain)
    }

    fn present(&mut self) {
        if let Some(s) = self.surface.as_mut() {
            unsafe { s.present_alpha((self.fade * 255.0).clamp(0.0, 255.0) as u8) };
        }
    }

    /// 每帧调用：推进淡入淡出；不做任何文字重绘（除非内容变化）。
    pub fn tick(&mut self, dt: f32) {
        let showing = self.current.is_some() && !self.muted;
        let target = if showing { 1.0f32 } else { 0.0f32 };
        if (self.fade - target).abs() < 0.002 {
            return;
        }
        let step = dt / 0.22;
        if self.fade < target {
            self.fade = (self.fade + step).min(target);
        } else {
            self.fade = (self.fade - step).max(target);
        }
        if let Some(s) = self.surface.as_mut() {
            unsafe {
                if self.fade <= 0.002 {
                    self.fade = 0.0;
                    s.hide();
                } else {
                    s.present_alpha((self.fade * 255.0).clamp(0.0, 255.0) as u8);
                }
            }
        }
        if self.fade == 0.0 && !showing {
            self.current = None;
            clear_hits();
        }
    }

    /// 把当前句子画到缓冲里（只在换句或刷新数字时调用）。
    fn render_current(&mut self) {
        let Some(cap) = self.current.clone() else {
            return;
        };
        let (Some(s), Some(m)) = (self.surface.as_mut(), self.mask.as_mut()) else {
            return;
        };
        let w = s.w;
        let h = s.h;
        m.clear();
        s.clear();

        let scale = self.scale;
        let taskbar = self.taskbar;
        let pad_x = if taskbar {
            10
        } else {
            (30.0 * scale).round() as i32
        };
        let accent = if taskbar {
            3
        } else {
            (4.0 * scale).round().max(3.0) as i32
        };
        let gap = if taskbar {
            5
        } else {
            (7.0 * scale).round() as i32
        };
        let line_gap = if taskbar {
            1
        } else {
            (6.0 * scale).round() as i32
        };

        // 行内按钮尺寸（按钮文字用 btn 字体量宽）
        let btn_pad = if taskbar {
            5
        } else {
            (9.0 * scale).round() as i32
        };
        let btn_gap = if taskbar {
            3
        } else {
            (6.0 * scale).round() as i32
        };
        let btn_h = if taskbar {
            self.detail_px + 5
        } else {
            self.detail_px + (9.0 * scale).round() as i32
        };
        let bm = unsafe {
            SelectObject(m.dc, self.font_btn);
            BtnMetrics {
                kill_w: text_width(m.dc, BTN_KILL_TEXT) + btn_pad * 2,
                open_w: text_width(m.dc, BTN_OPEN_TEXT) + btn_pad * 2,
                freeze_w: text_width(m.dc, BTN_UNFREEZE_TEXT).max(text_width(m.dc, BTN_FREEZE_TEXT))
                    + btn_pad * 2,
                h: btn_h,
                gap: btn_gap,
            }
        };
        let killable = cap.target.as_ref().is_some_and(|t| t.killable);
        let freezable = cap
            .target
            .as_ref()
            .is_some_and(|t| t.freezable && !t.pids.is_empty());
        let target_frozen = cap
            .target
            .as_ref()
            .is_some_and(|t| freeze::all_frozen(&t.pids));
        let main_segs = inject_proc_markers(&cap.main, freezable, killable);
        let detail_segs = split_markers(&cap.detail);

        // 量字宽：分别用主字体/细节字体测量两行（含行内按钮）
        let main_w = segments_width(m.dc, self.font_main, &main_segs, &bm);
        let detail_w = segments_width(m.dc, self.font_detail, &detail_segs, &bm);
        let inner_pad = pad_x * 2 + accent + gap;
        let (card_x, card_y, card_w, card_h, radius, bg_alpha) = if taskbar {
            // 任务栏模式：铺满空档区域，像任务栏本身的一段；图标挤过来时窗口变窄、文字自动截断。
            (
                1,
                1,
                (w - 2).max(80),
                (h - 2).max(24),
                7,
                0.80,
            )
        } else {
            let content_w = main_w.max(detail_w) + inner_pad;
            let cw = content_w.min(w - 16).max((240.0 * scale) as i32);
            let ch = (h - (12.0 * scale).round() as i32).max(40);
            ((w - cw) / 2, (h - ch) / 2, cw, ch, (16.0 * scale) as i32, 0.74)
        };

        // 卡片：深色半透明圆角 + 左侧按严重度着色的竖条
        let sev_color = severity_color(cap.severity);
        draw_round_rect(s, card_x, card_y, card_w, card_h, radius, (6, 9, 14), bg_alpha);
        let accent_h = (card_h * 6 / 10).max(8);
        s.rect_raw(
            card_x + (pad_x * 55 / 100).max(6),
            card_y + (card_h - accent_h) / 2,
            accent,
            accent_h,
            sev_color,
            0.95,
        );

        let inner_x = card_x + accent + pad_x;
        let inner_w = (card_w - accent - pad_x * 2).max(1);
        let text_max_x = inner_x + inner_w;
        let main_x = inner_x + ((inner_w - main_w) / 2).max(0);
        let detail_x = inner_x + ((inner_w - detail_w) / 2).max(0);

        // 两行整体在卡片内垂直居中
        let total_h = self.main_px + line_gap + self.detail_px;
        let main_y = card_y
            + ((card_h - total_h) / 2).max(0)
            - if taskbar { 0 } else { (2.0 * scale).round() as i32 };
        let detail_y = main_y + self.main_px + line_gap;

        let mut drawn: Vec<(RECT, u8)> = Vec::new();
        unsafe {
            draw_segments(
                m,
                self.font_main,
                self.font_btn,
                &main_segs,
                main_x,
                main_y,
                self.main_px,
                text_max_x,
                &bm,
                s,
                &mut drawn,
                target_frozen,
            );
            if !detail_segs.is_empty() {
                draw_segments(
                    m,
                    self.font_detail,
                    self.font_btn,
                    &detail_segs,
                    detail_x,
                    detail_y,
                    self.detail_px,
                    text_max_x,
                    &bm,
                    s,
                    &mut drawn,
                    target_frozen,
                );
            }
            s.composite_channels(m.bytes(), COLOR_MAIN, COLOR_PROG, sev_color);
        }

        // 登记按钮点击区域（只有真正画出来的按钮才算）
        let mut hits: Vec<HitButton> = Vec::new();
        if let Some(t) = cap.target.as_ref() {
            for (rect, kind) in drawn {
                match kind {
                    1 => {
                        if t.killable && !t.pids.is_empty() {
                            hits.push(HitButton {
                                rect,
                                action: SubtitleAction::KillApp {
                                    label: t.label.clone(),
                                    pids: t.pids.clone(),
                                },
                            });
                        }
                    }
                    2 => {
                        if t.freezable && !t.pids.is_empty() {
                            hits.push(HitButton {
                                rect,
                                action: SubtitleAction::ToggleFreezeApp {
                                    label: t.label.clone(),
                                    pids: t.pids.clone(),
                                },
                            });
                        }
                    }
                    _ => {
                        if let Some(exe) = t.exe.as_deref() {
                            hits.push(HitButton {
                                rect,
                                action: SubtitleAction::OpenFolder {
                                    path: parent_dir_of(exe),
                                },
                            });
                        }
                    }
                }
            }
        }
        HIT.lock().unwrap_or_else(|e| e.into_inner()).buttons = hits;
    }
}

impl Drop for Subtitle {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.font_main);
            DeleteObject(self.font_detail);
            DeleteObject(self.font_btn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{DiskInfo, DiskIo, PhysicalDisk};
    use crate::usage::ProcessBrief;

    fn proc(name: &str, exe: Option<&str>, cpu: f32, mem_mb: u64) -> ProcessBrief {
        ProcessBrief {
            pid: 1000,
            name: name.to_string(),
            exe: exe.map(|s| s.to_string()),
            cpu_percent_total: cpu,
            memory_bytes: mem_mb * 1024 * 1024,
            session_id: Some(1),
            ..Default::default()
        }
    }

    fn base() -> Snapshot {
        let mut s = Snapshot::default();
        s.cpu.usage_percent = 10.0;
        s.memory.load_percent = 50;
        s.memory.total_bytes = 32 * 1024 * 1024 * 1024;
        s
    }

    #[test]
    fn cpu_single_program_with_path_and_kind() {
        let mut s = base();
        s.cpu.usage_percent = 95.0;
        s.usage.dynamic.all_processes = vec![
            proc("chrome.exe", Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"), 40.0, 800),
            proc("chrome.exe", Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"), 35.0, 400),
            proc("code.exe", Some(r"C:\Program Files\Microsoft VS Code\Code.exe"), 6.0, 300),
        ];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "CPU");
        assert!(c.plain.contains("Chrome 浏览器"), "{}", c.plain);
        assert!(c.plain.contains("75%"), "{}", c.plain);
        assert!(c.plain.contains("2 个进程"), "{}", c.plain);
        assert!(c.plain.contains("用户程序"), "{}", c.plain);
        assert!(c.plain.contains(r"chrome.exe"), "{}", c.plain);
    }

    #[test]
    fn cpu_and_memory_together() {
        let mut s = base();
        s.cpu.usage_percent = 94.0;
        s.memory.load_percent = 95;
        s.usage.dynamic.all_processes = vec![
            proc("doubao.exe", Some(r"C:\Users\a\AppData\Local\Doubao\Doubao.exe"), 70.0, 9000),
            proc("chrome.exe", Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"), 15.0, 3000),
        ];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "CPU + 内存");
        assert!(c.plain.contains("同时吃紧"), "{}", c.plain);
        assert!(c.plain.contains("豆包"), "{}", c.plain);
    }

    #[test]
    fn memory_single_program() {
        let mut s = base();
        s.memory.load_percent = 94;
        s.usage.dynamic.all_processes =
            vec![proc("Doubao.exe", Some(r"C:\Users\a\Doubao.exe"), 2.0, 12000)];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "内存");
        assert!(c.plain.contains("内存使用率已达 94%"), "{}", c.plain);
        assert!(c.plain.contains("11.7 GB"), "{}", c.plain);
    }

    #[test]
    fn disk_latency_reports_culprit() {
        let mut s = base();
        let mut io = DiskIo::default();
        io.avg_transfer_ms = Some(60.0);
        io.avg_queue_length = Some(4.0);
        io.percent_busy = Some(99.0);
        s.disks = DiskInfo {
            physical: vec![PhysicalDisk { io, ..Default::default() }],
            ..Default::default()
        };
        let mut p = proc("MsMpEng.exe", Some(r"C:\Program Files\Windows Defender\MsMpEng.exe"), 5.0, 300);
        p.disk_read_bytes_per_sec = 50.0 * 1024.0 * 1024.0;
        p.session_id = Some(0);
        s.usage.dynamic.all_processes = vec![p];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "磁盘");
        assert!(c.plain.contains("Windows Defender"), "{}", c.plain);
        assert!(c.plain.contains("系统程序"), "{}", c.plain);
        assert!(c.plain.contains("60 ms"), "{}", c.plain);
    }

    #[test]
    fn retrans_ignored_when_traffic_is_tiny() {
        let mut s = base();
        s.perf.tcp_retransmit_ratio = Some(0.09);
        s.perf.tcp_retransmits_per_sec = Some(30.0);
        s.network.total_rx_bytes_per_sec = 500.0;
        s.network.total_tx_bytes_per_sec = 200.0;
        let c = compose(&s, 50.0);
        assert_ne!(c.tag, "网络", "{}", c.plain);

        s.network.total_rx_bytes_per_sec = 2.0 * 1024.0 * 1024.0;
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "网络");
        assert!(c.plain.contains("TCP 重传率 9.0%"), "{}", c.plain);
    }

    #[test]
    fn retrans_noise_at_moderate_traffic_is_ignored() {
        // 只有一两百 KB/s 的流量、每秒只重传三个报文时，2.2% 的重传率没有意义。
        let mut s = base();
        s.perf.tcp_retransmit_ratio = Some(0.022);
        s.perf.tcp_retransmits_per_sec = Some(3.0);
        s.network.total_rx_bytes_per_sec = 190.0 * 1024.0;
        s.network.total_tx_bytes_per_sec = 10.0 * 1024.0;
        let c = compose(&s, 50.0);
        assert_ne!(c.tag, "网络", "{}", c.plain);
    }

    #[test]
    fn retrans_with_real_loss_is_reported() {
        let mut s = base();
        s.perf.tcp_retransmit_ratio = Some(0.06);
        s.perf.tcp_retransmits_per_sec = Some(40.0);
        s.network.total_rx_bytes_per_sec = 6.0 * 1024.0 * 1024.0;
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "网络");
        assert!(c.plain.contains("TCP 重传率 6.0%"), "{}", c.plain);
    }

    #[test]
    fn stock_caption_reports_vram_and_full_disk() {
        // 性能都正常，但显存快满 + C 盘快满时，字幕也要如实说出来，
        // 不能只说"系统流畅"。
        let mut s = base();
        let mut g = crate::gpu::GpuInfo::default();
        g.gpu_usage_percent = Some(8);
        g.vram_used_bytes = Some(7800 * 1024 * 1024);
        g.vram_total_bytes = Some(8192 * 1024 * 1024);
        s.gpus.devices = vec![g];
        let mut p = proc("llama-server.exe", Some(r"C:\AI\llama-server.exe"), 1.0, 800);
        p.gpu_memory_bytes = Some(7600 * 1024 * 1024);
        s.usage.dynamic.all_processes = vec![p];
        s.disks.volumes = vec![crate::disk::VolumeInfo {
            mount_point: r"C:\".to_string(),
            total_bytes: 930 * 1024 * 1024 * 1024,
            used_bytes: 750 * 1024 * 1024 * 1024,
            available_bytes: 180 * 1024 * 1024 * 1024,
            usage_percent: 80.6,
            ..Default::default()
        }];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "提醒");
        assert_eq!(c.severity, 1);
        assert!(c.plain.contains("显存偏高"), "{}", c.plain);
        assert!(
            c.plain.contains("显存 95%（快满，主要是「llama-server」占用）"),
            "{}",
            c.plain
        );
        // 930 GB 的盘用到 81%（还剩 180 GB）不算问题，不应报"快满"
        assert!(!c.plain.contains("磁盘空间偏紧"), "{}", c.plain);
        assert!(c.plain.contains("C 盘 81%"), "{}", c.plain);

        // 显存降下来后，分区用到 93% 才提示磁盘空间偏紧
        s.gpus.devices[0].vram_used_bytes = Some(1024 * 1024 * 1024);
        s.disks.volumes[0].usage_percent = 93.0;
        s.disks.volumes[0].used_bytes = 865 * 1024 * 1024 * 1024;
        s.disks.volumes[0].available_bytes = 65 * 1024 * 1024 * 1024;
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "提醒");
        assert!(c.plain.contains("磁盘空间偏紧"), "{}", c.plain);
        assert!(c.plain.contains("C 盘已用 93%"), "{}", c.plain);
        assert!(c.plain.contains("65.0 GB"), "{}", c.plain);
    }

    #[test]
    fn cpu_dispersed_load_is_described_as_spread() {
        // 总占用 92%，但最高的两个程序只占 17%：不能说成它们"最吃 CPU"。
        let mut s = base();
        s.cpu.usage_percent = 92.0;
        s.usage.dynamic.all_processes = vec![
            proc("llama-server.exe", Some(r"C:\AI\llama-server.exe"), 9.0, 800),
            proc("chrome.exe", Some(r"C:\Program Files\Chrome\chrome.exe"), 8.0, 600),
        ];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "CPU");
        assert!(c.plain.contains("CPU 占用 92% 偏高"), "{}", c.plain);
        assert!(c.plain.contains("其余 75% 分散在多个程序里"), "{}", c.plain);
        assert!(!c.plain.contains("最吃 CPU"), "{}", c.plain);
    }

    #[test]
    fn memory_dispersed_usage_is_described_as_spread() {
        let mut s = base();
        s.memory.load_percent = 90;
        s.usage.dynamic.all_processes = vec![
            proc("chrome.exe", Some(r"C:\Program Files\Chrome\chrome.exe"), 2.0, 4000),
            proc("code.exe", Some(r"C:\Program Files\Code\Code.exe"), 1.0, 3000),
        ];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "内存");
        assert!(c.plain.contains("内存使用率已达 90%"), "{}", c.plain);
        assert!(c.plain.contains("其余"), "{}", c.plain);
        assert!(c.plain.contains("分散在多个程序里"), "{}", c.plain);
    }

    #[test]
    fn hdd_normal_write_is_not_flagged_but_queueing_is() {
        let mut s = base();
        let mut io = DiskIo::default();
        io.avg_transfer_ms = Some(29.0);
        io.avg_queue_length = Some(0.7);
        io.percent_busy = Some(70.0);
        s.disks = DiskInfo {
            physical: vec![PhysicalDisk {
                media_type: Some("HDD".into()),
                io,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut p = proc("Trae CN.exe", Some(r"C:\Trae\Trae CN.exe"), 2.0, 300);
        p.disk_write_bytes_per_sec = 2.2 * 1024.0 * 1024.0;
        s.usage.dynamic.all_processes = vec![p];
        let c = compose(&s, 50.0);
        assert_ne!(c.tag, "磁盘", "{}", c.plain);

        // 队列排到 29、响应 22 ms 才算真的卡；并且 8.5 MB/s 不该写成"大量读写"。
        let mut io = DiskIo::default();
        io.avg_transfer_ms = Some(22.0);
        io.avg_queue_length = Some(29.4);
        io.percent_busy = Some(100.0);
        s.disks.physical[0].io = io;
        let mut p = proc("Trae CN.exe", Some(r"C:\Trae\Trae CN.exe"), 2.0, 300);
        p.disk_write_bytes_per_sec = 8.5 * 1024.0 * 1024.0;
        s.usage.dynamic.all_processes = vec![p];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "磁盘");
        assert!(c.plain.contains("正在读写磁盘"), "{}", c.plain);
        assert!(!c.plain.contains("大量读写"), "{}", c.plain);
    }

    #[test]
    fn gpu_resident_vram_is_not_alarming() {
        // 本地模型常驻显存 95%、GPU 只有 67%：属于正常状态，不该报显卡问题。
        let mut s = base();
        let mut g = crate::gpu::GpuInfo::default();
        g.gpu_usage_percent = Some(67);
        g.vram_used_bytes = Some(7800 * 1024 * 1024);
        g.vram_total_bytes = Some(8192 * 1024 * 1024);
        s.gpus.devices = vec![g];
        let mut p = proc("llama-server.exe", Some(r"C:\AI\llama-server.exe"), 5.0, 800);
        p.gpu_usage_percent = Some(60.0);
        s.usage.dynamic.all_processes = vec![p];
        let c = compose(&s, 50.0);
        assert_ne!(c.tag, "显卡", "{}", c.plain);

        // 显存真的见底（99.4%）且 GPU 在忙时才算问题。
        s.gpus.devices[0].vram_used_bytes = Some(8140 * 1024 * 1024);
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "显卡");
        assert!(c.plain.contains("显存快满了"), "{}", c.plain);
        assert!(!c.plain.contains("画面会掉帧"), "{}", c.plain);
    }

    #[test]
    fn jitter_cites_primary_cause() {
        let mut s = base();
        s.cpu.usage_percent = 96.0;
        s.usage.dynamic.all_processes =
            vec![proc("chrome.exe", Some(r"C:\Program Files\Chrome\chrome.exe"), 88.0, 800)];
        let c = compose(&s, 130.0);
        assert_eq!(c.tag, "卡顿");
        assert!(c.plain.contains("130 ms"), "{}", c.plain);
        assert!(c.plain.contains("主因是"), "{}", c.plain);
        assert!(c.plain.contains("Chrome 浏览器"), "{}", c.plain);
    }

    #[test]
    fn normal_caption_mentions_foreground_and_load() {
        let mut s = base();
        s.usage.dynamic.all_processes =
            vec![proc("notepad.exe", Some(r"C:\Windows\System32\notepad.exe"), 0.0, 20)];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "正常");
        assert!(c.plain.contains("系统流畅"), "{}", c.plain);
        assert!(c.plain.contains("CPU 10%"), "{}", c.plain);
    }

    #[test]
    fn disk_high_busy_low_latency_is_not_a_problem() {
        // SSD 满载但每次传输只要 5 毫秒，实际体验并不卡，不应报磁盘告警。
        let mut s = base();
        let mut io = DiskIo::default();
        io.avg_transfer_ms = Some(5.0);
        io.avg_queue_length = Some(4.1);
        io.percent_busy = Some(100.0);
        s.disks = DiskInfo {
            physical: vec![PhysicalDisk { io, ..Default::default() }],
            ..Default::default()
        };
        let mut p = proc("Feishu.exe", Some(r"C:\Users\a\Feishu.exe"), 5.0, 500);
        p.disk_read_bytes_per_sec = 7.5 * 1024.0 * 1024.0;
        s.usage.dynamic.all_processes = vec![p];
        let c = compose(&s, 50.0);
        assert_ne!(c.tag, "磁盘", "{}", c.plain);
    }

    #[test]
    fn handle_leak_detected() {
        let mut s = base();
        let mut p = proc("leaky.exe", Some(r"C:\Tools\leaky.exe"), 1.0, 100);
        p.handle_count = Some(150_000);
        s.usage.dynamic.all_processes = vec![p];
        let c = compose(&s, 50.0);
        assert_eq!(c.tag, "句柄");
        assert!(c.plain.contains("150,000"), "{}", c.plain);
    }
}
