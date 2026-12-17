//! 把 [`Snapshot`] 排成面板文字行（按钮 / 时钟 / 区块 / 键值 / 能量条 / 波形 / 进程 / 磁盘）。
//!
//! 另外为面板内侧的窄条生成六格数据（[`StripCell`]）：网速 / CPU / 内存 / 显存 / GPU / 磁盘，
//! 每格标注占用最高的程序，平时只显示简洁数值，异常时才展开详情。

use std::collections::{HashMap, HashSet, VecDeque};

use crate::Snapshot;
use crate::util::fmt_bytes;

use super::peaks::Peaks;

/// 波形条保留的采样列数。
pub const WAVE_LEN: usize = 40;
/// 进程区可见行数（其余靠滚轮翻看）。
pub const PROC_VISIBLE: usize = 6;

/// 统一的三段负载区间：0~40 安全（绿）、40~70 注意（黄）、70~100 危险（红）。
pub const WARN_AT: f32 = 40.0;
pub const DANGER_AT: f32 = 70.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Level {
    #[default]
    Safe,
    Warn,
    Danger,
}

impl Level {
    /// 按百分比（0~100）分级。
    pub fn from_percent(pct: f32) -> Self {
        if pct >= DANGER_AT {
            Self::Danger
        } else if pct >= WARN_AT {
            Self::Warn
        } else {
            Self::Safe
        }
    }

    /// 按"当前值 / 上限"分级（速度类的上限是本次开机历史峰值）。
    pub fn from_ratio(value: f64, scale: f64) -> Self {
        if scale <= 0.0 {
            return Self::Safe;
        }
        Self::from_percent((value / scale * 100.0) as f32)
    }

    pub fn code(self) -> u8 {
        match self {
            Self::Safe => 1,
            Self::Warn => 2,
            Self::Danger => 3,
        }
    }
}

/// 速度波形的三档配色：第 1 档绿、第 2 档黄、第 3 档红。
fn tier_level(tier: u8) -> Level {
    match tier {
        3 => Level::Danger,
        2 => Level::Warn,
        _ => Level::Safe,
    }
}

/// 档位说明（写进波形的辅助文字里）：档1 绿 / 档2 黄 / 档3 红。
fn tier_label(tier: u8) -> String {
    match tier {
        1 => "档1·绿".to_string(),
        2 => "档2·黄".to_string(),
        _ => "档3·红".to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Title,
    /// 顶部电源按钮（关机 / 睡眠 / 关屏 / 清理）。
    Buttons,
    /// 电源按钮下面第二排：整机冻结 / 解冻。
    Buttons2,
    /// 第 1 排：日期 + 时分秒。
    Clock,
    Section,
    Kv,
    Bar,
    /// 实体方块波形（历史峰值作上限）。
    Wave,
    /// 磁盘：能量条 + 容量/读写 + 实体波形，可双击打开。
    Disk,
    /// 物理设备通道（物理盘 / 物理网卡）：名称 + 实时速率 + 双方向波形。
    Channel,
    /// 进程行：双击打开资源管理器。
    Proc,
    Note,
    Spacer,
}

/// 面板上的可点击动作。
#[derive(Debug, Clone)]
pub enum Action {
    Shutdown,
    Sleep,
    MonitorOff,
    Cleanup,
    /// 第二排按钮：整台电脑冻结 / 解冻切换。
    ToggleFreezeAll,
    /// 进程行右侧的冻结 / 解冻按钮。
    ToggleFreezeProc {
        pid: u32,
        name: String,
    },
    OpenDisk(String),
    /// 双击进程行：打开外部资源管理器。
    OpenProcManager { pid: u32, name: String },
    /// 进程行右侧的强制关闭按钮：以面板当前权限（默认 SYSTEM）结束进程。
    ForceKill {
        pid: u32,
        name: String,
        path: Option<String>,
        start_time_unix: u64,
    },
    /// 权限行：一键提权到 SYSTEM（右键触发，用户在 UAC 上用鼠标授权）。
    Elevate,
    /// 电源计划行：弹出方案列表切换。
    PowerPlan,
    /// 特效设置界面：选方案 / 调强度 / 调速度 / 打开 / 关闭界面。
    FxSelect(u32),
    FxIntensity,
    FxSpeed,
    FxOpen,
    FxClose,
    /// 切换「当前积木」的配色。
    FxPalette,
    /// 切换「当前积木」的位置。
    FxPlace,
    /// 切换「当前积木」的尺寸。
    FxSize,
}

/// 右侧竖向波形小窗。
#[derive(Debug, Clone, Default)]
pub struct SideWidget {
    pub title: String,
    /// 采样历史（自底向上画方块）。
    pub series: Vec<f32>,
    /// 波形上限（百分比类固定 100，其余为历史峰值）。
    pub peak: f32,
    /// 没有数据（磁盘/网络空闲）时整块不画，也不占位。
    pub visible: bool,
    /// 是否处于"工作状态"（速度/占用突然飙升）。
    pub active: bool,
    /// 工作状态下显示的详细信息。
    pub detail: String,
    /// 单独标出的程序（CPU / 内存）。
    pub proc_name: Option<String>,
    pub proc_value: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Line {
    pub kind: LineKind,
    pub label: String,
    pub value: String,
    pub ratio: f32,
    /// 波形采样（Wave / Disk）：下行 / 读。
    pub series: Vec<f32>,
    /// 第二条波形：上行 / 写（自顶向下画，颜色不同）。
    pub series2: Vec<f32>,
    /// 波形上限（历史峰值）。
    pub peak: f32,
    /// 次要文本（磁盘读写速率）。
    pub aux: String,
    pub action: Option<Action>,
    /// 进程行右侧的强制关闭动作（只有进程行有）。
    pub kill: Option<Action>,
    /// 进程行右侧的冻结 / 解冻动作（只有进程行有）。
    pub freeze: Option<Action>,
    /// 键值行的数值列使用整行宽度（内容较长时避免被截断）。
    pub wide: bool,
    /// 这一行所属区块在右侧有小窗（文字区要让出右边一列）。
    pub side: bool,
    /// 主能量条（进度条 / 磁盘容量条）的负载等级：绿 / 黄 / 红。
    pub level: Level,
    /// 波形的负载等级：决定下行 / 读通道的颜色。
    pub wave_level: Level,
    /// 上行 / 写通道的等级（可与下行不同）。
    pub wave_level2: Level,
    /// 波形是否为"速度类"（峰值是本次开机历史最大值，而不是固定 100%）。
    pub speed: bool,
    /// 区块标题行携带的小窗数据。
    pub widget: Option<SideWidget>,
}

impl Line {
    fn new(kind: LineKind) -> Self {
        Self {
            kind,
            label: String::new(),
            value: String::new(),
            ratio: 0.0,
            series: Vec::new(),
            series2: Vec::new(),
            peak: 0.0,
            aux: String::new(),
            action: None,
            kill: None,
            freeze: None,
            wide: false,
            side: false,
            level: Level::Safe,
            wave_level: Level::Safe,
            wave_level2: Level::Safe,
            speed: false,
            widget: None,
        }
    }
    fn buttons() -> Self {
        Self::new(LineKind::Buttons)
    }
    fn buttons2(label: &str) -> Self {
        Self {
            label: label.to_string(),
            action: Some(Action::ToggleFreezeAll),
            ..Self::new(LineKind::Buttons2)
        }
    }
    fn clock(date: impl Into<String>, time: impl Into<String>) -> Self {
        Self {
            label: date.into(),
            value: time.into(),
            ..Self::new(LineKind::Clock)
        }
    }
    pub fn section(s: impl Into<String>) -> Self {
        Self {
            label: s.into(),
            ..Self::new(LineKind::Section)
        }
    }
    fn kv(k: impl Into<String>, v: impl Into<String>) -> Self {
        Self {
            label: k.into(),
            value: v.into(),
            ..Self::new(LineKind::Kv)
        }
    }
    /// 数值列占整行宽度，用于版本号、开机时间这类较长的内容。
    fn kv_wide(k: impl Into<String>, v: impl Into<String>) -> Self {
        Self {
            label: k.into(),
            value: v.into(),
            wide: true,
            ..Self::new(LineKind::Kv)
        }
    }
    fn bar(label: impl Into<String>, ratio: f32, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            ratio,
            ..Self::new(LineKind::Bar)
        }
    }
    fn wave(label: impl Into<String>, series: Vec<f32>, peak: f32) -> Self {
        Self {
            label: label.into(),
            series,
            peak,
            ..Self::new(LineKind::Wave)
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn disk(
        label: impl Into<String>,
        ratio: f32,
        value: impl Into<String>,
        aux: impl Into<String>,
        series: Vec<f32>,
        peak: f32,
        action: Option<Action>,
    ) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            ratio,
            aux: aux.into(),
            series,
            peak,
            action,
            ..Self::new(LineKind::Disk)
        }
    }
    fn channel(
        label: impl Into<String>,
        value: impl Into<String>,
        aux: impl Into<String>,
        series: Vec<f32>,
        series2: Vec<f32>,
        peak: f32,
    ) -> Self {
        Self {
            kind: LineKind::Channel,
            label: label.into(),
            value: value.into(),
            aux: aux.into(),
            series,
            series2,
            peak,
            ..Self::new(LineKind::Channel)
        }
    }
    fn proc(
        name: impl Into<String>,
        value: impl Into<String>,
        action: Option<Action>,
    ) -> Self {
        Self {
            label: name.into(),
            value: value.into(),
            action,
            ..Self::new(LineKind::Proc)
        }
    }
    fn note(s: impl Into<String>) -> Self {
        Self {
            label: s.into(),
            ..Self::new(LineKind::Note)
        }
    }
    fn spacer() -> Self {
        Self::new(LineKind::Spacer)
    }
    /// 特效设置界面的一行：键值行 + 可点击动作。
    pub fn fx_row(label: impl Into<String>, value: impl Into<String>, action: Action) -> Self {
        Self {
            kind: LineKind::Kv,
            label: label.into(),
            value: value.into(),
            action: Some(action),
            ..Self::new(LineKind::Kv)
        }
    }
}

/// 面板之外的实时状态（音量 / 电池 / 网络探测 / 权限 / 进程区滚动位置）。
#[derive(Debug)]
pub struct Extra<'a> {
    pub volume: Option<f32>,
    pub muted: bool,
    pub battery: Option<u8>,
    pub public_ip: Option<String>,
    pub wifi: Option<String>,
    pub baidu_ms: Option<f64>,
    pub baidu_error: Option<String>,
    pub elevated: bool,
    /// 当前进程是否真正以 SYSTEM 身份运行。
    pub system: bool,
    /// 进程区滚动偏移（行）。
    pub proc_scroll: usize,
    /// 面板自身资源占用（用于自检是否低于 5%）。
    pub self_cpu: Option<f32>,
    pub self_memory: Option<u64>,
    /// 当前占用内存最高的进程（保留字段，供进程详情使用）。
    pub top_memory_bytes: u64,
    /// 本次开机以来的速度峰值（网络 / 磁盘 / 每个卷）。
    pub peaks: &'a mut Peaks,
}

/// 波形历史：CPU / 内存 / 显存 / GPU 百分比，网络下行与上行、磁盘读与写（都分成"下"和"上"两条波）。
#[derive(Debug, Clone, Default)]
pub struct History {
    cpu: VecDeque<f32>,
    mem: VecDeque<f32>,
    vram: VecDeque<f32>,
    gpu: VecDeque<f32>,
    /// 网络下行（下载）与上行（上传）
    net_dn: VecDeque<f32>,
    net_up: VecDeque<f32>,
    /// 磁盘读与写（所有卷合计）
    disk_r: VecDeque<f32>,
    disk_w: VecDeque<f32>,
    /// 每个物理盘编号的（读, 写）。
    physical: HashMap<usize, (VecDeque<f32>, VecDeque<f32>)>,
    /// 每个物理网络通道稳定 key 的（下行, 上行）。
    nic: HashMap<String, (VecDeque<f32>, VecDeque<f32>)>,
}

fn push_raw(q: &mut VecDeque<f32>, v: f32) {
    if q.len() >= WAVE_LEN {
        q.pop_front();
    }
    q.push_back(v.max(0.0));
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }

    /// 每次收到新快照时推进一次历史。
    pub fn push(&mut self, s: &Snapshot) {
        push_raw(&mut self.cpu, s.cpu.usage_percent);
        push_raw(&mut self.mem, s.memory.load_percent as f32);

        // 显存与 GPU 核心：取所有显卡里占用最高的那个
        let mut vram_pct = 0.0f32;
        let mut gpu_pct = 0.0f32;
        for g in &s.gpus.devices {
            if let (Some(used), Some(total)) = (g.vram_used_bytes, g.vram_total_bytes) {
                if total > 0 {
                    vram_pct = vram_pct.max(used as f32 * 100.0 / total as f32);
                }
            }
            gpu_pct = gpu_pct.max(g.gpu_usage_percent.unwrap_or(0) as f32);
        }
        push_raw(&mut self.vram, vram_pct);
        push_raw(&mut self.gpu, gpu_pct);

        // 合计只统计物理通道，虚拟网卡/VPN 不重复计入。
        let (net_dn_total, net_up_total) = s
            .network
            .interfaces
            .iter()
            .filter(|n| is_physical_channel(n))
            .fold((0.0f32, 0.0f32), |(d, u), n| {
                (
                    d + n.rx_bytes_per_sec as f32,
                    u + n.tx_bytes_per_sec as f32,
                )
            });
        push_raw(&mut self.net_dn, net_dn_total);
        push_raw(&mut self.net_up, net_up_total);

        let (mut phys_r, mut phys_w) = (0.0f32, 0.0f32);
        let mut live_disks: HashSet<usize> = HashSet::new();
        for p in &s.disks.physical {
            let Some(idx) = physical_disk_index(p) else {
                continue;
            };
            let r = p.io.read_bytes_per_sec.unwrap_or(0.0) as f32;
            let w = p.io.write_bytes_per_sec.unwrap_or(0.0) as f32;
            phys_r += r;
            phys_w += w;
            live_disks.insert(idx);
            let (qr, qw) = self.physical.entry(idx).or_default();
            push_raw(qr, r);
            push_raw(qw, w);
        }
        push_raw(&mut self.disk_r, phys_r);
        push_raw(&mut self.disk_w, phys_w);

        let mut live_nics: HashSet<String> = HashSet::new();
        for n in &s.network.interfaces {
            if !super::lines::is_physical_channel(n) {
                continue;
            }
            let key = nic_key(n);
            live_nics.insert(key.clone());
            let (qd, qu) = self.nic.entry(key).or_default();
            push_raw(qd, n.rx_bytes_per_sec as f32);
            push_raw(qu, n.tx_bytes_per_sec as f32);
        }

        // 拔掉的硬盘 / 网卡不再保留历史，否则键会无限堆积。
        if self.physical.len() > live_disks.len() {
            self.physical.retain(|k, _| live_disks.contains(k));
        }
        if self.nic.len() > live_nics.len() {
            self.nic.retain(|k, _| live_nics.contains(k));
        }
    }

    pub fn cpu_series(&self) -> Vec<f32> {
        self.cpu.iter().copied().collect()
    }

    pub fn mem_series(&self) -> Vec<f32> {
        self.mem.iter().copied().collect()
    }

    pub fn vram_series(&self) -> Vec<f32> {
        self.vram.iter().copied().collect()
    }

    pub fn gpu_series(&self) -> Vec<f32> {
        self.gpu.iter().copied().collect()
    }

    /// 网络下行 / 上行波形。量程由 [`super::peaks::Peaks`] 提供。
    pub fn net_waves(&self) -> (Vec<f32>, Vec<f32>) {
        (
            self.net_dn.iter().copied().collect(),
            self.net_up.iter().copied().collect(),
        )
    }

    /// 磁盘读 / 写合计波形。
    pub fn disk_waves(&self) -> (Vec<f32>, Vec<f32>) {
        (
            self.disk_r.iter().copied().collect(),
            self.disk_w.iter().copied().collect(),
        )
    }

    /// 某个物理盘的读 / 写波形。
    pub fn physical_waves(&self, index: usize) -> (Vec<f32>, Vec<f32>) {
        match self.physical.get(&index) {
            Some((r, w)) => (r.iter().copied().collect(), w.iter().copied().collect()),
            None => (Vec::new(), Vec::new()),
        }
    }

    /// 某个物理网卡通道的下行 / 上行波形。
    pub fn nic_waves(&self, key: &str) -> (Vec<f32>, Vec<f32>) {
        match self.nic.get(key) {
            Some((d, u)) => (d.iter().copied().collect(), u.iter().copied().collect()),
            None => (Vec::new(), Vec::new()),
        }
    }

    /// 当前网络 / 磁盘的瞬时合计速率（字节 / 秒，取最近采样均值）。
    pub fn net_current(&self) -> (f64, f64) {
        (smooth_deque(&self.net_dn), smooth_deque(&self.net_up))
    }

    pub fn disk_current(&self) -> (f64, f64) {
        (smooth_deque(&self.disk_r), smooth_deque(&self.disk_w))
    }
}

fn pct(v: f64) -> String {
    format!("{v:.1}%")
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
}

/// 小窗里用的紧凑速率：12.3兆、856千。单位用汉字，不堆字母。
fn compact_rate(bytes_per_sec: f64) -> String {
    let v = bytes_per_sec.max(0.0);
    if v >= 1_073_741_824.0 {
        format!("{:.1}吉", v / 1_073_741_824.0)
    } else if v >= 1_048_576.0 {
        format!("{:.1}兆", v / 1_048_576.0)
    } else if v >= 1024.0 {
        format!("{:.0}千", v / 1024.0)
    } else {
        format!("{v:.0}字节")
    }
}

/// 磁盘速率：固定三位小数，基础单位兆字节；≥1024 兆字节升到吉字节。
/// 低于 1 兆字节也写成 0.000 兆字节，不用千字节，量级一眼可辨。
fn disk_rate(bytes_per_sec: f64) -> String {
    let mb = bytes_per_sec.max(0.0) / 1_048_576.0;
    if mb >= 1024.0 {
        format!("{:.3} 吉字节/秒", mb / 1024.0)
    } else {
        format!("{mb:.3} 兆字节/秒")
    }
}

/// 网络速率：固定三位小数，基础单位千字节；≥1 兆字节升到兆字节。
fn net_rate(bytes_per_sec: f64) -> String {
    let kb = bytes_per_sec.max(0.0) / 1024.0;
    if kb >= 1024.0 {
        format!("{:.3} 兆字节/秒", kb / 1024.0)
    } else {
        format!("{kb:.3} 千字节/秒")
    }
}

/// 窄条里的磁盘速率：三位小数 + 汉字单位（0.000兆 / 12.345兆）。
fn mb3(bytes_per_sec: f64) -> String {
    format!("{:.3}兆", bytes_per_sec.max(0.0) / 1_048_576.0)
}

/// 窄条里的网络速率：三位小数 + 汉字单位（0.123千 / 1.234兆）。
fn kb3(bytes_per_sec: f64) -> String {
    let kb = bytes_per_sec.max(0.0) / 1024.0;
    if kb >= 1024.0 {
        format!("{:.3}兆", kb / 1024.0)
    } else {
        format!("{kb:.3}千")
    }
}

/// 最近约 1 秒的平均速率：0.3 秒一次的瞬时值抖动很大，显示时取最近几个采样的均值。
fn smooth(series: &[f32]) -> f64 {
    let n = 3.min(series.len());
    if n == 0 {
        return 0.0;
    }
    (series[series.len() - n..].iter().sum::<f32>() / n as f32) as f64
}

/// `VecDeque` 版本的最近 3 个采样均值。
fn smooth_deque(series: &VecDeque<f32>) -> f64 {
    let n = 3.min(series.len());
    if n == 0 {
        return 0.0;
    }
    (series.iter().rev().take(n).sum::<f32>() / n as f32) as f64
}

fn compact_bytes(bytes: u64) -> String {
    compact_rate(bytes as f64)
}

/// 物理盘编号：兼容 `1`、`\\.\PHYSICALDRIVE1`。
pub fn physical_disk_index(p: &crate::disk::PhysicalDisk) -> Option<usize> {
    let id = p.device_id.as_deref()?;
    let digits: String = id
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    digits.parse().ok()
}

/// 网卡是否属于可展示的物理通道；统一使用 network.rs 的判定，避免合计与 UI 口径漂移。
pub fn is_physical_channel(n: &crate::network::NetInterface) -> bool {
    crate::network::is_physical_channel(n)
}

/// 网卡稳定 key：优先接口索引/GUID，同描述的双网卡不会共享历史或峰值。
pub fn nic_key(n: &crate::network::NetInterface) -> String {
    if let Some(index) = n.if_index.filter(|i| *i != 0) {
        format!("if:{index}")
    } else if let Some(guid) = n.interface_guid.as_deref().filter(|g| !g.trim().is_empty()) {
        format!("guid:{}", guid.trim().trim_matches(['{', '}']).to_ascii_uppercase())
    } else {
        n.description
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&n.name)
            .trim()
            .to_ascii_lowercase()
    }
}

fn nic_kind(n: &crate::network::NetInterface) -> &'static str {
    let text = format!(
        "{} {}",
        n.name,
        n.description.clone().unwrap_or_default()
    )
    .to_ascii_lowercase();
    if text.contains("wi-fi")
        || text.contains("wifi")
        || text.contains("wlan")
        || text.contains("wireless")
        || text.contains("802.11")
    {
        "Wi-Fi"
    } else {
        "网线"
    }
}

fn short(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        chars[..max.saturating_sub(1)]
            .iter()
            .collect::<String>()
            + "…"
    }
}

fn edition_cn(s: &str) -> String {
    match s {
        "Professional" => "专业版".to_string(),
        "Professional N" => "专业版 N".to_string(),
        "Home" => "家庭版".to_string(),
        "Home N" => "家庭版 N".to_string(),
        "Enterprise" => "企业版".to_string(),
        "Enterprise N" => "企业版 N".to_string(),
        "Enterprise LTSC" => "企业版 LTSC".to_string(),
        "Education" => "教育版".to_string(),
        other => other.to_string(),
    }
}

/// 系统版本：Windows 7/8/10/11 + 版本号（26H2 之类）+ 内部版本 + 激活状态。
fn os_line(s: &Snapshot) -> String {
    let a = &s.activation;
    let build_num: u32 = a
        .build
        .as_deref()
        .and_then(|b| b.trim().parse().ok())
        .unwrap_or(0);
    let base = match build_num {
        22000.. => "Windows 11".to_string(),
        10240..=21999 => "Windows 10".to_string(),
        9600..=10239 => "Windows 8.1".to_string(),
        9200..=9599 => "Windows 8".to_string(),
        7600..=9199 => "Windows 7".to_string(),
        _ => a
            .product_name
            .clone()
            .unwrap_or_else(|| "Windows".to_string()),
    };

    let mut out = base;
    let edition = a
        .operating_system_sku
        .clone()
        .or_else(|| a.edition_id.clone())
        .map(|e| edition_cn(&e))
        .filter(|e| !e.is_empty() && !e.starts_with("SKU"));
    if let Some(e) = edition {
        out.push(' ');
        out.push_str(&e);
    }
    if let Some(dv) = a.display_version.as_deref() {
        if !dv.is_empty() {
            out.push(' ');
            out.push_str(dv);
        }
    }
    if let Some(b) = a.build.as_deref() {
        out.push_str(&format!(" ({b}"));
        if let Some(ubr) = a.update_build_revision {
            out.push_str(&format!(".{ubr}"));
        }
        out.push(')');
    }
    match a.is_activated {
        Some(true) => out.push_str(" 已激活"),
        Some(false) => out.push_str(" 未激活"),
        None => {}
    }
    out
}

fn account_line(s: &Snapshot) -> String {
    let u = &s.usage.static_info;
    if let Some(console) = u.console_user.as_deref() {
        return console.to_string();
    }
    match (u.current_user.as_deref(), u.domain_or_workgroup.as_deref()) {
        (Some(user), Some(dom)) => format!("{user} @ {dom}"),
        (Some(user), None) => user.to_string(),
        _ => "-".to_string(),
    }
}

/// 运行时长（不含秒，省得把开机那一行挤掉）。
fn uptime_short(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}天 {hours}小时 {minutes}分")
    } else if hours > 0 {
        format!("{hours}小时 {minutes}分")
    } else {
        format!("{minutes}分")
    }
}

fn lan_ips(s: &Snapshot) -> String {
    let mut out: Vec<String> = Vec::new();
    for i in &s.network.interfaces {
        for ip in &i.ips {
            let addr = ip.split('/').next().unwrap_or(ip).to_string();
            if addr.starts_with("127.") || addr == "::1" || addr.contains(':') {
                continue;
            }
            // 链路本地地址（169.254.x.x）排在最后，优先显示真实局域网地址
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out.sort_by_key(|a| a.starts_with("169.254."));
    if out.is_empty() {
        "-".to_string()
    } else {
        out.into_iter().take(2).collect::<Vec<_>>().join(" / ")
    }
}

fn nic_line(s: &Snapshot) -> String {
    let n = &s.network;
    let physical: Vec<&crate::network::NetInterface> = n
        .interfaces
        .iter()
        .filter(|i| is_physical_channel(i))
        .collect();
    let mut active: Vec<String> = Vec::new();
    for i in &physical {
        if i.rx_bytes_per_sec + i.tx_bytes_per_sec > 0.0 && active.len() < 2 {
            active.push(short(&i.name, 12));
        }
    }
    if active.is_empty() {
        format!("{} 个物理通道", physical.len())
    } else {
        format!("{} 个 · {}", physical.len(), active.join("、"))
    }
}

/// 逐进程 GPU 核心占用：NVML 的采样优先，退回 sysinfo 的 gpu_usage。
fn gpu_util_map(s: &Snapshot) -> HashMap<u32, f32> {
    let mut map: HashMap<u32, f32> = HashMap::new();
    for g in &s.gpus.devices {
        for p in &g.processes {
            if let Some(u) = p.utilization_percent {
                let e = map.entry(p.pid).or_insert(0.0);
                if u as f32 > *e {
                    *e = u as f32;
                }
            }
        }
    }
    for p in &s.usage.dynamic.all_processes {
        if let Some(u) = p.gpu_usage_percent {
            let e = map.entry(p.pid).or_insert(0.0);
            if u > *e {
                *e = u;
            }
        }
    }
    map
}

/// 进程行右侧冻结按钮的动作：系统关键进程不提供冻结。
fn freeze_action(p: &crate::usage::ProcessBrief) -> Option<Action> {
    if crate::panel::freeze::protected_name(&p.name) {
        None
    } else {
        Some(Action::ToggleFreezeProc {
            pid: p.pid,
            name: p.name.clone(),
        })
    }
}

/// 进程行右侧强制关闭按钮的动作：带上路径与启动时间，执行时用来复核身份。
fn kill_action(p: &crate::usage::ProcessBrief) -> Action {
    Action::ForceKill {
        pid: p.pid,
        name: p.name.clone(),
        path: p.exe.clone(),
        start_time_unix: p.start_time_unix,
    }
}

/// 进程区：6 个分类置顶（CPU / 内存 / 磁盘 / 网络 / 显存 / GPU 核心），
/// 重叠的进程按"赢的分类数"往上提权重；其余进程接在后面供滚轮翻看。
fn process_lines(s: &Snapshot, scroll: usize) -> Vec<Line> {
    let all = &s.usage.dynamic.all_processes;
    if all.is_empty() {
        return Vec::new();
    }
    let by_pid: HashMap<u32, &crate::usage::ProcessBrief> = all.iter().map(|p| (p.pid, p)).collect();
    let gpu_util = gpu_util_map(s);

    // 每个分类的冠军
    let top_cpu = all
        .iter()
        .max_by(|a, b| {
            a.cpu_percent_total
                .partial_cmp(&b.cpu_percent_total)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|p| p.pid);
    let top_mem = all.iter().max_by_key(|p| p.memory_bytes).map(|p| p.pid);
    let io_rate = |p: &crate::usage::ProcessBrief| p.disk_read_bytes_per_sec + p.disk_write_bytes_per_sec;
    let top_disk = all
        .iter()
        .max_by(|a, b| {
            io_rate(a)
                .partial_cmp(&io_rate(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|p| p.pid);
    let top_net = s.usage.dynamic.top_network_processes.first().map(|p| p.pid);
    let _top_net_rate = s.usage.dynamic.top_network_processes.first().map(|p| {
        (
            p.net_rx_bytes_per_sec,
            p.net_tx_bytes_per_sec,
        )
    });
    let top_vram = all
        .iter()
        .max_by_key(|p| p.gpu_memory_bytes.unwrap_or(0))
        .filter(|p| p.gpu_memory_bytes.unwrap_or(0) > 0)
        .map(|p| p.pid);
    let top_gpu = all
        .iter()
        .max_by(|a, b| {
            let ua = gpu_util.get(&a.pid).copied().unwrap_or(0.0);
            let ub = gpu_util.get(&b.pid).copied().unwrap_or(0.0);
            ua.partial_cmp(&ub).unwrap_or(std::cmp::Ordering::Equal)
        })
        .filter(|p| gpu_util.get(&p.pid).copied().unwrap_or(0.0) > 0.0)
        .map(|p| p.pid);

    let categories: [(&str, Option<u32>); 6] = [
        ("CPU", top_cpu),
        ("内存", top_mem),
        ("磁盘", top_disk),
        ("网络", top_net),
        ("显存", top_vram),
        ("GPU", top_gpu),
    ];

    // 统计每个进程赢了哪些分类：赢得多、且最早出现的排前面
    let mut wins: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, (_, pid)) in categories.iter().enumerate() {
        if let Some(pid) = pid {
            wins.entry(*pid).or_default().push(i);
        }
    }
    let mut pinned: Vec<(u32, Vec<usize>)> = wins.into_iter().collect();
    pinned.sort_by(|a, b| {
        b.1.len()
            .cmp(&a.1.len())
            .then_with(|| a.1[0].cmp(&b.1[0]))
            .then_with(|| a.0.cmp(&b.0))
    });
    pinned.truncate(PROC_VISIBLE);

    let mut out: Vec<Line> = Vec::new();
    let mut used: HashSet<u32> = HashSet::new();

    let value_of = |p: &crate::usage::ProcessBrief, cat: usize| -> String {
        match cat {
            0 => format!("CPU {:.1}%", p.cpu_percent_total),
            1 => format!("内存 {}", fmt_bytes(p.memory_bytes)),
            2 => format!("磁盘 {}/s", compact_rate(io_rate(p))),
            3 if s.usage.dynamic.network_estimated => {
                format!("网络≈I/O {}", compact_rate(io_rate(p)))
            }
            3 => format!(
                "网络 ↓{}/↑{}",
                compact_rate(p.net_rx_bytes_per_sec),
                compact_rate(p.net_tx_bytes_per_sec)
            ),
            4 => format!(
                "显存 {}",
                p.gpu_memory_bytes.map(compact_bytes).unwrap_or_else(|| "-".into())
            ),
            _ => format!(
                "GPU {:.0}%",
                gpu_util.get(&p.pid).copied().unwrap_or(0.0)
            ),
        }
    };

    for (pid, cats) in &pinned {
        let Some(p) = by_pid.get(pid) else { continue };
        used.insert(*pid);
        let tags: Vec<&str> = cats.iter().map(|c| categories[*c].0).collect();
        let value = value_of(p, cats[0]);
        let mut line = Line::proc(
            format!("[{}] {}", tags.join("+"), short(&p.name, 16)),
            value,
            Some(Action::OpenProcManager {
                pid: p.pid,
                name: p.name.clone(),
            }),
        );
        line.kill = Some(kill_action(p));
        line.freeze = freeze_action(p);
        out.push(line);
    }

    // 其余进程（按 CPU 降序）接在后面
    for p in all.iter() {
        if used.contains(&p.pid) {
            continue;
        }
        let mut line = Line::proc(
            short(&p.name, 20),
            format!(
                "CPU {:.1}% · {}",
                p.cpu_percent_total,
                compact_bytes(p.memory_bytes)
            ),
            Some(Action::OpenProcManager {
                pid: p.pid,
                name: p.name.clone(),
            }),
        );
        line.kill = Some(kill_action(p));
        line.freeze = freeze_action(p);
        out.push(line);
    }

    let total = out.len();
    let max_scroll = total.saturating_sub(PROC_VISIBLE);
    let scroll = scroll.min(max_scroll);
    out.into_iter().skip(scroll).take(PROC_VISIBLE).collect()
}

/// 进程区总行数（置顶的分类冠军去重后仍来自全部进程，所以总行数就是进程总数）。
pub fn process_total(s: &Snapshot) -> usize {
    s.usage.dynamic.all_processes.len()
}

/// 窄条里的一格：标题 + 占用最高的程序 + 竖向波形。
#[derive(Debug, Clone, Default)]
pub struct StripCell {
    pub title: String,
    pub proc_name: String,
    /// 简洁数值（正常时只显示这一行）。
    pub value: String,
    /// 波形上限（历史最大速度），写在波形里面。
    pub peak_text: String,
    /// 异常（工作状态）时才显示的详细信息，可多行。
    pub detail: Option<String>,
    /// 下行 / 读（自底向上画）。
    pub series: Vec<f32>,
    /// 上行 / 写（自顶向下画，颜色不同）。
    pub series2: Option<Vec<f32>>,
    /// 波形上限（速度类 = 本次开机历史峰值，百分比类 = 100）。
    pub peak: f32,
    pub active: bool,
    pub level: Level,
    pub level2: Level,
    pub speed: bool,
}

fn proc_label(p: Option<&crate::usage::ProcessBrief>) -> String {
    match p {
        Some(p) => {
            let name = p
                .name
                .trim_end_matches(".exe")
                .trim_end_matches(".EXE")
                .to_string();
            short(&name, 9)
        }
        None => "-".to_string(),
    }
}

/// 面板内侧那条窄条：网速 / CPU / 内存 / 显存 / GPU / 磁盘，各标注占用最高的程序。
pub fn build_strip(s: &Snapshot, hist: &History, peaks: &mut Peaks) -> Vec<StripCell> {
    let all = &s.usage.dynamic.all_processes;
    let gpu_util = gpu_util_map(s);
    let io_rate = |p: &crate::usage::ProcessBrief| {
        p.disk_read_bytes_per_sec + p.disk_write_bytes_per_sec
    };
    let ord = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal);

    let top_cpu = all
        .iter()
        .max_by(|a, b| ord(a.cpu_percent_total as f64, b.cpu_percent_total as f64));
    let top_mem = all.iter().max_by_key(|p| p.memory_bytes);
    let top_disk = all.iter().max_by(|a, b| ord(io_rate(a), io_rate(b)));
    let top_net = s.usage.dynamic.top_network_processes.first();
    let top_net_rate = top_net.map(|p| (p.net_rx_bytes_per_sec, p.net_tx_bytes_per_sec));
    let top_vram = all
        .iter()
        .filter(|p| p.gpu_memory_bytes.unwrap_or(0) > 0)
        .max_by_key(|p| p.gpu_memory_bytes.unwrap_or(0));
    let top_gpu = all
        .iter()
        .filter(|p| gpu_util.get(&p.pid).copied().unwrap_or(0.0) > 0.0)
        .max_by(|a, b| {
            ord(
                gpu_util.get(&a.pid).copied().unwrap_or(0.0) as f64,
                gpu_util.get(&b.pid).copied().unwrap_or(0.0) as f64,
            )
        });

    // 显存 / GPU 百分比（取所有显卡里最高的）
    let mut vram_pct = 0.0f32;
    let mut gpu_pct = 0.0f32;
    let mut vram_detail = String::new();
    for g in &s.gpus.devices {
        if let (Some(used), Some(total)) = (g.vram_used_bytes, g.vram_total_bytes) {
            if total > 0 {
                let pct = used as f32 * 100.0 / total as f32;
                if pct > vram_pct {
                    vram_pct = pct;
                    vram_detail = format!("{}/{}", compact_bytes(used), compact_bytes(total));
                }
            }
        }
        gpu_pct = gpu_pct.max(g.gpu_usage_percent.unwrap_or(0) as f32);
    }

    // 磁盘 / 网络速度量程：本次开机历史峰值按 10% / 50% / 100% 三档自适应（绿 / 黄 / 红）
    let (disk_r, disk_w) = hist.disk_waves();
    let disk_r_avg = smooth(&disk_r);
    let disk_w_avg = smooth(&disk_w);
    let (disk_scale, disk_tier) = peaks.observe_tiered("disk", disk_r_avg, disk_w_avg);
    let disk_scale = disk_scale as f32;
    let disk_peak_real = peaks.peak_of("disk");
    let disk_level = tier_level(disk_tier);
    let disk_level2 = disk_level;

    let (net_dn, net_up) = hist.net_waves();
    let net_dn_avg = smooth(&net_dn);
    let net_up_avg = smooth(&net_up);
    let (net_scale, net_tier) = peaks.observe_tiered("net", net_dn_avg, net_up_avg);
    let net_scale = net_scale as f32;
    let net_peak_real = peaks.peak_of("net");
    let net_level = tier_level(net_tier);
    let net_level2 = net_level;

    let cpu_level = Level::from_percent(s.cpu.usage_percent);
    let mem_level = Level::from_percent(s.memory.load_percent as f32);
    let vram_level = Level::from_percent(vram_pct);
    let gpu_level = Level::from_percent(gpu_pct);

    // 异常时才显示的详细信息
    let detail_of = |active: bool, text: String| if active { Some(text) } else { None };

    let net_estimated = s.usage.dynamic.network_estimated;
    let net_proc_detail = if net_estimated {
        top_net.map(|p| format!("I/O近似\n{}", compact_rate(io_rate(p))))
    } else {
        top_net_rate.map(|(rx, tx)| {
            format!(
                "进程↓{}\n进程↑{}",
                compact_rate(rx),
                compact_rate(tx)
            )
        })
    };

    vec![
        StripCell {
            title: "网速".to_string(),
            proc_name: proc_label(top_net),
            value: format!("下载 {}\n上传 {}", kb3(net_dn_avg), kb3(net_up_avg)),
            peak_text: format!("峰 {}", compact_rate(net_peak_real)),
            detail: net_proc_detail,
            series: net_dn,
            series2: Some(net_up),
            peak: net_scale,
            active: net_level != Level::Safe || net_level2 != Level::Safe,
            level: net_level,
            level2: net_level2,
            speed: true,
        },
        StripCell {
            title: "CPU".to_string(),
            proc_name: proc_label(top_cpu),
            value: format!("{:.0}%", s.cpu.usage_percent),
            peak_text: String::new(),
            detail: detail_of(
                cpu_level != Level::Safe,
                top_cpu
                    .map(|p| format!("进程{:.0}%", p.cpu_percent_total))
                    .unwrap_or_default(),
            ),
            series: hist.cpu_series(),
            series2: None,
            peak: 100.0,
            active: cpu_level != Level::Safe,
            level: cpu_level,
            level2: cpu_level,
            speed: false,
        },
        StripCell {
            title: "内存".to_string(),
            proc_name: proc_label(top_mem),
            value: format!("{:.0}%", s.memory.load_percent),
            peak_text: String::new(),
            detail: detail_of(
                mem_level != Level::Safe,
                top_mem
                    .map(|p| format!("进程{}", compact_bytes(p.memory_bytes)))
                    .unwrap_or_default(),
            ),
            series: hist.mem_series(),
            series2: None,
            peak: 100.0,
            active: mem_level != Level::Safe,
            level: mem_level,
            level2: mem_level,
            speed: false,
        },
        StripCell {
            title: "显存".to_string(),
            proc_name: proc_label(top_vram),
            value: format!("{:.0}%", vram_pct),
            peak_text: String::new(),
            detail: detail_of(vram_level != Level::Safe, vram_detail.clone()),
            series: hist.vram_series(),
            series2: None,
            peak: 100.0,
            active: vram_level != Level::Safe,
            level: vram_level,
            level2: vram_level,
            speed: false,
        },
        StripCell {
            title: "GPU".to_string(),
            proc_name: proc_label(top_gpu),
            value: format!("{:.0}%", gpu_pct),
            peak_text: String::new(),
            detail: detail_of(
                gpu_level != Level::Safe,
                top_gpu
                    .map(|p| {
                        format!(
                            "进程{:.0}%",
                            gpu_util.get(&p.pid).copied().unwrap_or(0.0)
                        )
                    })
                    .unwrap_or_default(),
            ),
            series: hist.gpu_series(),
            series2: None,
            peak: 100.0,
            active: gpu_level != Level::Safe,
            level: gpu_level,
            level2: gpu_level,
            speed: false,
        },
        StripCell {
            title: "磁盘".to_string(),
            proc_name: proc_label(top_disk),
            value: format!("读取 {}\n写入 {}", mb3(disk_r_avg), mb3(disk_w_avg)),
            peak_text: format!("峰 {}", compact_rate(disk_peak_real)),
            detail: None,
            series: disk_r,
            series2: Some(disk_w),
            peak: disk_scale,
            active: disk_level != Level::Safe || disk_level2 != Level::Safe,
            level: disk_level,
            level2: disk_level2,
            speed: true,
        },
    ]
}

/// 首帧占位内容：采集线程还没给出数据时先把面板画出来，
/// 避免双击后几秒内屏幕上毫无反应（看起来像没启动）。
pub fn startup_lines() -> Vec<Line> {
    let now = chrono::Local::now();
    let freeze_label = if crate::panel::freeze::global_frozen() {
        "解冻"
    } else {
        "冻结"
    };
    vec![
        Line::buttons(),
        Line::buttons2(freeze_label),
        Line::clock(
            now.format("%Y年%m月%d日").to_string(),
            now.format("%H:%M:%S").to_string(),
        ),
        Line::section("系统"),
        Line::note("正在采集系统数据，首次启动约需 1~3 秒…"),
    ]
}

pub fn build(s: &Snapshot, extra: &mut Extra<'_>, hist: &History) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();

    // ---- 顶部：电源按钮 + 第二排整机冻结按钮 + 第 1 排日期时间 ----
    out.push(Line::buttons());
    out.push(Line::buttons2(if crate::panel::freeze::global_frozen() {
        "解冻"
    } else {
        "冻结"
    }));
    let now = chrono::Local::now();
    out.push(Line::clock(
        now.format("%Y年%m月%d日").to_string(),
        now.format("%H:%M:%S").to_string(),
    ));

    // ---- 系统信息（最顶上） ----
    let b = &s.boot;
    out.push(Line::section("系统"));
    out.push(Line::kv_wide("系统", os_line(s)));
    out.push(Line::kv_wide("账户", account_line(s)));
    out.push(Line::kv_wide(
        "开机",
        format!(
            "{} · 已运行 {}",
            b.boot_time.as_deref().unwrap_or("-"),
            uptime_short(b.uptime_seconds)
        ),
    ));
    let mut line = Line::kv(
        "权限",
        if extra.system {
            "SYSTEM（系统最高权限）".to_string()
        } else if extra.elevated {
            "管理员 · 右键升到 SYSTEM".to_string()
        } else {
            "普通用户 · 右键一键提权".to_string()
        },
    );
    line.action = Some(Action::Elevate);
    out.push(line);
    out.push(Line::fx_row("音频特效", "点击设置", Action::FxOpen));
    out.push(Line::kv(
        "进程 / 线程",
        format!(
            "{} / {}",
            s.usage.dynamic.process_count,
            s.usage
                .dynamic
                .thread_count
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into())
        ),
    ));
    out.push(Line::kv(
        "采集",
        format!(
            "{} · {:.0} ms",
            s.collected_at.split(' ').nth(1).unwrap_or("-"),
            s.collect_duration_ms
        ),
    ));
    if let (Some(cpu), Some(mem)) = (extra.self_cpu, extra.self_memory) {
        out.push(Line::kv(
            "面板自身",
            format!("CPU {:.1}% · 内存 {}", cpu, compact_bytes(mem)),
        ));
    }

    // ---- CPU ----
    let c = &s.cpu;
    out.push(Line::section("CPU"));
    if let Some(brand) = &c.brand {
        let mut line = Line::kv("型号", short(brand, 26));
        line.side = true;
        out.push(line);
    }
    let mut bar = Line::bar(
        "总占用",
        c.usage_percent / 100.0,
        format!("{:.1}%", c.usage_percent),
    );
    bar.side = true;
    bar.level = Level::from_percent(c.usage_percent);
    out.push(bar);
    // 驱动卡顿的直接证据：CPU 总占用不高但鼠标键盘发涩、音频爆音时，看这一行。
    if s.perf.dpc_time_percent.is_some() || s.perf.interrupt_time_percent.is_some() {
        let mut l = Line::kv(
            "DPC / 中断",
            format!(
                "{} / {}",
                s.perf
                    .dpc_time_percent
                    .map(|v| format!("{v:.1}%"))
                    .unwrap_or_else(|| "-".into()),
                s.perf
                    .interrupt_time_percent
                    .map(|v| format!("{v:.1}%"))
                    .unwrap_or_else(|| "-".into()),
            ),
        );
        l.side = true;
        out.push(l);
    }
    // 多路 CPU：每颗物理 CPU 单独一条占用条，双路 / 多路会自动多出对应行。
    if c.sockets.len() > 1 {
        for (i, s) in c.sockets.iter().enumerate() {
            let Some(u) = s.usage_percent else { continue };
            let mut bar = Line::bar(format!("CPU{} 占用", i + 1), u / 100.0, format!("{u:.1}%"));
            bar.side = true;
            bar.level = Level::from_percent(u);
            out.push(bar);
        }
        let mut l = Line::kv("插槽", format!("{} 颗物理 CPU", c.sockets.len()));
        l.side = true;
        out.push(l);
    }
    let mut l = Line::kv(
        "核心 / 线程",
        format!(
            "{} / {}",
            c.physical_cores
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
            c.logical_cores
        ),
    );
    l.side = true;
    out.push(l);
    let mut l = Line::kv(
        "频率",
        format!(
            "{} / {} MHz",
            c.current_clock_speed_mhz
                .filter(|v| *v > 0)
                .unwrap_or(c.frequency_mhz),
            c.max_clock_speed_mhz
                .filter(|v| *v > 0)
                .unwrap_or(c.frequency_mhz)
        ),
    );
    l.side = true;
    out.push(l);
    let mut l = Line::kv(
        "缓存",
        format!(
            "L2 {} / L3 {}",
            c.l2_cache_bytes
                .map(fmt_bytes)
                .unwrap_or_else(|| "-".into()),
            c.l3_cache_bytes
                .map(fmt_bytes)
                .unwrap_or_else(|| "-".into())
        ),
    );
    l.side = true;
    out.push(l);
    if let Some(p) = &c.power_plan {
        let name = p.split(" (").next().unwrap_or(p).to_string();
        let mut l = Line::kv("电源计划", format!("{name} · 点击切换"));
        l.side = true;
        l.action = Some(Action::PowerPlan);
        out.push(l);
    }
    let mut l = Line::kv(
        "上下文切换",
        c.context_switches_per_sec
            .map(|v| format!("{v:.0}/s"))
            .unwrap_or_else(|| "-".into()),
    );
    l.side = true;
    out.push(l);
    if let Some(t) = s.thermal.cpu_temperature_c {
        let mut l = Line::kv(
            "CPU 温度",
            format!("{t:.0}°C · {}", s.thermal.cpu_temperature_source.as_deref().unwrap_or("传感器")),
        );
        l.side = true;
        out.push(l);
    }

    // ---- 内存 ----
    let m = &s.memory;
    out.push(Line::section("内存"));
    let mut bar = Line::bar(
        "物理内存",
        if m.total_bytes > 0 {
            m.used_bytes as f32 / m.total_bytes as f32
        } else {
            0.0
        },
        format!("{:.0}%", m.load_percent),
    );
    bar.side = true;
    bar.level = Level::from_percent(m.load_percent as f32);
    out.push(bar);
    let mut l = Line::kv(
        "已用 / 共",
        format!(
            "{} / {}",
            fmt_bytes(m.used_bytes),
            fmt_bytes(m.total_bytes)
        ),
    );
    l.side = true;
    out.push(l);
    let mut l = Line::kv(
        "提交 / 上限",
        format!(
            "{} / {}",
            m.commit_total_bytes
                .map(fmt_bytes)
                .unwrap_or_else(|| "-".into()),
            m.commit_limit_bytes
                .map(fmt_bytes)
                .unwrap_or_else(|| "-".into())
        ),
    );
    l.side = true;
    out.push(l);
    let mut l = Line::kv(
        "页面文件",
        format!(
            "{} / {}",
            fmt_bytes(m.swap_used_bytes),
            fmt_bytes(m.swap_total_bytes)
        ),
    );
    l.side = true;
    out.push(l);
    let mut l = Line::kv(
        "缺页 / 换入",
        format!(
            "{} / {}",
            m.page_faults_per_sec
                .map(|v| format!("{v:.0}/s"))
                .unwrap_or_else(|| "-".into()),
            m.pages_input_per_sec
                .map(|v| format!("{v:.0}/s"))
                .unwrap_or_else(|| "-".into())
        ),
    );
    l.side = true;
    out.push(l);

    // ---- GPU ----
    out.push(Line::section("GPU"));
    let mut gpus: Vec<&crate::gpu::GpuInfo> = s.gpus.devices.iter().collect();
    // 有传感器数据的排前面；连占用和显存都拿不到的虚拟显卡直接不显示
    gpus.sort_by_key(|g| {
        let sensor =
            g.temperature_c.is_some() || g.power_draw_watts.is_some() || g.clocks.graphics_mhz.is_some();
        let any = sensor || g.gpu_usage_percent.is_some() || g.vram_total_bytes.is_some();
        (
            if any { 0u8 } else { 1 },
            if sensor { 0u8 } else { 1 },
            std::cmp::Reverse(g.vram_total_bytes.unwrap_or(0)),
        )
    });
    let active_gpus: Vec<&crate::gpu::GpuInfo> = gpus
        .iter()
        .copied()
        .filter(|g| {
            g.gpu_usage_percent.is_some() || g.vram_total_bytes.is_some() || g.temperature_c.is_some()
        })
        .collect();
    // 显卡按实际数量全部展开（最多 4 块），超过的部分汇总成一行。
    const GPU_VISIBLE: usize = 4;
    for g in active_gpus.iter().take(GPU_VISIBLE).copied() {
        out.push(Line::kv(
            short(&g.name, 24),
            g.driver_version.clone().unwrap_or_default(),
        ));
        if let Some(usage) = g.gpu_usage_percent {
            let mut bar = Line::bar("核心", usage as f32 / 100.0, format!("{usage}%"));
            bar.level = Level::from_percent(usage as f32);
            out.push(bar);
        }
        if let (Some(used), Some(total)) = (g.vram_used_bytes, g.vram_total_bytes) {
            let ratio = if total > 0 {
                used as f32 / total as f32
            } else {
                0.0
            };
            let mut bar = Line::bar(
                "显存",
                ratio,
                format!(
                    "{:.1} / {:.1} GiB",
                    used as f64 / 1_073_741_824.0,
                    total as f64 / 1_073_741_824.0
                ),
            );
            bar.level = Level::from_percent(ratio * 100.0);
            out.push(bar);
        }
        // 温度 / 功耗 / 频率：只显示拿到的字段，拿不到就整行不出现（不留一排 "-"）
        let mut tp: Vec<String> = Vec::new();
        if let Some(t) = g.temperature_c {
            tp.push(format!("{t}°C"));
        }
        if let Some(w) = g.power_draw_watts {
            tp.push(format!("{w:.0}W"));
        }
        if !tp.is_empty() {
            let source = crate::thermal::sensor_source_short(&g.source);
            out.push(Line::kv("温度 / 功耗", format!("{} · {source}", tp.join(" / "))));
        }
        let mut clk: Vec<String> = Vec::new();
        if let Some(v) = g.clocks.graphics_mhz {
            clk.push(v.to_string());
        }
        if let Some(v) = g.clocks.memory_mhz {
            clk.push(v.to_string());
        }
        if !clk.is_empty() {
            out.push(Line::kv("频率", format!("{} MHz", clk.join(" / "))));
        }
    }
    if active_gpus.len() > GPU_VISIBLE {
        let names: Vec<String> = active_gpus
            .iter()
            .skip(GPU_VISIBLE)
            .map(|g| short(&g.name, 18))
            .collect();
        let mut l = Line::kv(format!("其余 {} 个 GPU", names.len()), names.join("、"));
        l.side = true;
        out.push(l);
    }

    // ---- 磁盘（C 盘排第一） ----
    out.push(Line::section("磁盘"));
    let mut volumes: Vec<&crate::disk::VolumeInfo> = s.disks.volumes.iter().collect();
    volumes.sort_by(|a, b| {
        let rank = |p: &str| {
            let up = p.to_ascii_uppercase();
            if up.starts_with("C") { 0 } else { 1 }
        };
        rank(&a.mount_point)
            .cmp(&rank(&b.mount_point))
            .then_with(|| a.mount_point.cmp(&b.mount_point))
    });
    let mut physical_disks: Vec<&crate::disk::PhysicalDisk> = s.disks.physical.iter().collect();
    physical_disks.sort_by_key(|p| physical_disk_index(p).unwrap_or(usize::MAX));
    for p in physical_disks.iter() {
        let Some(idx) = physical_disk_index(p) else { continue };
        let (r_series, w_series) = hist.physical_waves(idx);
        let r_avg = smooth(&r_series);
        let w_avg = smooth(&w_series);
        let key = format!("disk:{idx}");
        let (scale, tier) = extra.peaks.observe_tiered(&key, r_avg, w_avg);
        let real_peak = extra.peaks.peak_of(&key);
        let mounts = if p.volume_mounts.is_empty() {
            "未映射卷".to_string()
        } else {
            p.volume_mounts.join(" ")
        };
        let model = short(p.model.as_deref().unwrap_or("物理盘"), 22);
        let mut line = Line::channel(
            format!("盘{idx} · {mounts}"),
            format!("读取 {}  写入 {}", disk_rate(r_avg), disk_rate(w_avg)),
            format!(
                "{model} · {} · 峰值 {}",
                tier_label(tier),
                compact_rate(real_peak)
            ),
            r_series,
            w_series,
            scale as f32,
        );
        line.side = true;
        line.wave_level = tier_level(tier);
        line.wave_level2 = tier_level(tier);
        line.speed = true;
        out.push(line);
        // 磁盘"卡不卡"最直接的指标：速率再高，响应延迟大也会让程序启动、打开文件明显顿。
        if p.io.avg_transfer_ms.is_some() || p.io.percent_busy.is_some() {
            let mut l = Line::kv(
                format!("盘{idx} 响应"),
                format!(
                    "{} ms · 队列 {} · 占用 {}",
                    p.io
                        .avg_transfer_ms
                        .map(|v| format!("{v:.1}"))
                        .unwrap_or_else(|| "-".into()),
                    p.io
                        .avg_queue_length
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_else(|| "-".into()),
                    p.io
                        .percent_busy
                        .map(|v| format!("{v:.0}%"))
                        .unwrap_or_else(|| "-".into()),
                ),
            );
            l.side = true;
            out.push(l);
        }
    }

    for v in volumes.iter().take(6) {
        let mount = v.mount_point.trim_end_matches('\\').to_string();
        let r_series: Vec<f32> = Vec::new();
        let w_series: Vec<f32> = Vec::new();
        let _vol_key = format!(
            "vol:{}",
            mount.trim_end_matches('\\').to_ascii_uppercase()
        );
        let v_peak = 100.0;
        let _v_peak_real = 0.0;
        let _r_level = Level::Safe;
        let _w_level = Level::Safe;
        let _peak_label = if _v_peak_real > 0.0 {
            format!("峰值 {}", mb3(_v_peak_real))
        } else {
            "峰值 —".to_string()
        };
        let mut line = Line::disk(
            mount,
            (v.usage_percent / 100.0) as f32,
            format!("{:.0}%", v.usage_percent),
            format!("{} / {} · 双击打开", gb(v.used_bytes), gb(v.total_bytes)),
            r_series,
            v_peak,
            Some(Action::OpenDisk(v.mount_point.clone())),
        );
        line.series2 = w_series;
        line.side = true;
        line.level = Level::from_percent(v.usage_percent as f32);
        out.push(line);
    }
    if volumes.len() > 6 {
        let rest = &volumes[6..];
        let total_rest: u64 = rest.iter().map(|v| v.total_bytes).sum();
        let mut l = Line::kv(
            format!("其余 {} 个卷", rest.len()),
            format!("合计 {}", gb(total_rest)),
        );
        l.side = true;
        out.push(l);
    }
    for d in s.disks.physical.iter() {
        // 温度 / 通电时长 / 磨损只显示拿到的；全都拿不到时退回健康状态，避免一排 "-"
        let mut parts: Vec<String> = Vec::new();
        if let Some(t) = d.temperature_c {
            parts.push(format!("{t:.0}°C"));
        }
        if let Some(h) = d.power_on_hours {
            parts.push(format!("{h} 小时"));
        }
        if let Some(w) = d.wear_percent {
            parts.push(format!("磨损 {w:.0}%"));
        }
        if parts.is_empty() {
            if let Some(h) = &d.health_status {
                parts.push(format!("健康 {h}"));
            }
        }
        let mut l = Line::kv(
            short(d.model.as_deref().unwrap_or("物理盘"), 18),
            if parts.is_empty() {
                "-".to_string()
            } else {
                parts.join(" / ")
            },
        );
        l.side = true;
        out.push(l);
    }

    // ---- 网络 ----
    let n = &s.network;
    out.push(Line::section("网络"));
    let (net_dn, net_up) = hist.net_waves();
    let net_dn_avg = smooth(&net_dn);
    let net_up_avg = smooth(&net_up);
    let (net_scale, net_tier) = extra.peaks.observe_tiered("net", net_dn_avg, net_up_avg);
    let net_peak = net_scale as f32;
    let net_peak_real = extra.peaks.peak_of("net");
    let net_level = tier_level(net_tier);
    let net_level2 = net_level;
    let mut l = Line::kv(
        "实时速率",
        format!("下行 {}  上行 {}", net_rate(net_dn_avg), net_rate(net_up_avg)),
    );
    l.side = true;
    out.push(l);
    if s.usage.dynamic.network_estimated {
        let mut l = Line::kv("进程网络榜", "TCP 权限受限 · I/O 近似");
        l.side = true;
        out.push(l);
    }
    // 网络"慢"的核心指标：带宽没占满也可能卡，重传率和延迟才是真实体验。
    if let Some(retrans) = s.perf.tcp_retransmits_per_sec {
        let mut l = Line::kv(
            "TCP 重传",
            format!(
                "{retrans:.1}/秒 · {}",
                s.perf
                    .tcp_retransmit_ratio
                    .map(|v| format!("{:.2}%", v * 100.0))
                    .unwrap_or_else(|| "-".into()),
            ),
        );
        l.side = true;
        out.push(l);
    }
    {
        let q = &s.net_quality;
        let mut parts: Vec<String> = Vec::new();
        if let Some(v) = q.wifi_signal_dbm {
            parts.push(format!("Wi-Fi {v:.0} dBm"));
        }
        if let Some(v) = q.gateway_latency_ms {
            parts.push(format!("网关 {v:.0} ms"));
        }
        if let Some(v) = q.internet_latency_ms {
            parts.push(format!("外网 {v:.0} ms"));
        }
        if !parts.is_empty() {
            let mut l = Line::kv("信号 / 延迟", parts.join(" · "));
            l.side = true;
            out.push(l);
        }
    }
    // 每个物理通道独立波形；虚拟网卡不参与这里的展示。
    let mut nics: Vec<&crate::network::NetInterface> = s
        .network
        .interfaces
        .iter()
        .filter(|n| is_physical_channel(n))
        .collect();
    nics.sort_by(|a, b| {
        let aa = a.rx_bytes_per_sec + a.tx_bytes_per_sec;
        let bb = b.rx_bytes_per_sec + b.tx_bytes_per_sec;
        bb.partial_cmp(&aa).unwrap_or(std::cmp::Ordering::Equal)
    });
    for nic in nics.into_iter() {
        let key = nic_key(nic);
        let (d_series, u_series) = hist.nic_waves(&key);
        let d_avg = smooth(&d_series);
        let u_avg = smooth(&u_series);
        let peak_key = format!("nic:{key}");
        let (scale, tier) = extra.peaks.observe_tiered(&peak_key, d_avg, u_avg);
        let real_peak = extra.peaks.peak_of(&peak_key);
        let label = format!("{} · {}", nic_kind(nic), short(&nic.name, 14));
        let aux = format!(
            "{} · 峰值 {}",
            tier_label(tier),
            compact_rate(real_peak)
        );
        let mut line = Line::channel(
            label,
            format!("下载 {}  上传 {}", net_rate(d_avg), net_rate(u_avg)),
            aux,
            d_series,
            u_series,
            scale as f32,
        );
        line.side = true;
        line.wave_level = tier_level(tier);
        line.wave_level2 = tier_level(tier);
        line.speed = true;
        out.push(line);
    }
    let peak_label = format!(
        "合计 · {} · 峰值 {}",
        tier_label(net_tier),
        compact_rate(net_peak_real)
    );
    let mut l = Line::wave(peak_label, net_dn, net_peak);
    l.series2 = net_up;
    l.side = true;
    l.wave_level = net_level;
    l.wave_level2 = net_level2;
    l.speed = true;
    out.push(l);
    let mut l = Line::kv(
        "累计",
        format!(
            "↓{} ↑{}",
            fmt_bytes(n.total_received_bytes),
            fmt_bytes(n.total_transmitted_bytes)
        ),
    );
    l.side = true;
    out.push(l);
    let mut l = Line::kv(
        "公网 IP",
        extra.public_ip.clone().unwrap_or_else(|| "获取中…".into()),
    );
    l.side = true;
    out.push(l);
    let mut l = Line::kv("局域网 IP", lan_ips(s));
    l.side = true;
    out.push(l);
    let mut l = Line::kv(
        "信号",
        extra.wifi.clone().unwrap_or_else(|| "检测中…".into()),
    );
    l.side = true;
    out.push(l);
    let mut l = Line::kv(
        "百度延时",
        match extra.baidu_ms {
            Some(ms) => format!("{ms:.0} ms"),
            None => extra
                .baidu_error
                .clone()
                .unwrap_or_else(|| "测速中…".into()),
        },
    );
    l.side = true;
    out.push(l);
    let mut l = Line::kv("网卡", nic_line(s));
    l.side = true;
    out.push(l);

    // ---- 温度 / 电压 / 功耗（只显示真实读到的传感器，来源一并标注） ----
    out.push(Line::section("温度 / 电压 / 功耗"));
    let has_voltage_power = !s.thermal.voltages.is_empty() || !s.thermal.powers.is_empty();
    if !s.thermal.sensors.is_empty() || has_voltage_power {
        // GPU/磁盘温度已在各自设备分区显示，这里只展开主板等其余传感器。
        let thermal_items: Vec<&crate::thermal::ThermalSensor> = s
            .thermal
            .sensors
            .iter()
            .filter(|t| !t.label.contains("(GPU)") && !t.label.contains("(磁盘)"))
            .collect();
        let mut shown = 0usize;
        for t in thermal_items.iter().take(10).copied() {
            let source = crate::thermal::sensor_source_short(&t.source);
            out.push(Line::kv(
                short(&format!("{} · {}", t.device, t.label), 26),
                format!("{:.0}°C · {source}", t.temperature_c),
            ));
            shown += 1;
        }
        for v in s.thermal.voltages.iter().take(8) {
            let source = crate::thermal::sensor_source_short(&v.source);
            out.push(Line::kv(
                short(&format!("{} · {}", v.device, v.label), 26),
                format!("{:.3} V · {source}", v.volts),
            ));
            shown += 1;
        }
        for p in s.thermal.powers.iter().take(10) {
            let source = crate::thermal::sensor_source_short(&p.source);
            out.push(Line::kv(
                short(&format!("{} · {}", p.device, p.label), 26),
                format!("{:.1} W · {source}", p.watts),
            ));
            shown += 1;
        }
        let total = thermal_items.len() + s.thermal.voltages.len() + s.thermal.powers.len();
        if total > shown {
            out.push(Line::note(&format!(
                "另有 {} 项传感器未在面板展开（完整列表见 --json）",
                total - shown
            )));
        }
        if shown == 0 {
            out.push(Line::note(
                "GPU/磁盘温度见对应分区；主板电压/功耗需启用受信任的 LibreHardwareMonitor",
            ));
        }
    } else {
        out.push(Line::note(
            "暂未读到温度/电压/功耗：系统接口未暴露；可在 Program Files 安装并选择已签名的 LHM",
        ));
    }

    // ---- 进程占用（双击打开资源管理器，可滚轮翻看） ----
    out.push(Line::section("进程占用（双击打开资源管理器 · 滚轮翻看 · 右侧强制关闭）"));
    // 句柄泄漏的早期信号：某个进程句柄数持续上涨，界面会越来越卡。
    if let Some((handles, proc)) = s
        .usage
        .dynamic
        .all_processes
        .iter()
        .filter_map(|p| p.handle_count.map(|h| (h, p)))
        .max_by_key(|(h, _)| *h)
    {
        out.push(Line::kv(
            "句柄最多",
            format!("{} · {} 个", short(&proc.name, 18), handles),
        ));
    }
    let rows = process_lines(s, extra.proc_scroll);
    if rows.is_empty() {
        out.push(Line::note("正在获取进程列表…"));
    } else {
        out.extend(rows);
    }

    // ---- 设备 ----
    out.push(Line::section("设备"));
    out.push(Line::kv(
        "音量",
        match extra.volume {
            Some(_) if extra.muted => "静音".to_string(),
            Some(v) => pct(v as f64 * 100.0),
            None => "-".to_string(),
        },
    ));
    out.push(Line::kv(
        "电池",
        extra
            .battery
            .map(|v| format!("{v}%"))
            .unwrap_or_else(|| "无电池".to_string()),
    ));

    out.push(Line::spacer());
    out.push(Line::note(
        "↓下行 / R读 实心 · ↑上行 / W写 空心 · 速度波形三档自适应：绿10% 黄50% 红100%",
    ));
    out.push(Line::note("滚轮 字号 · Ctrl+滚轮 透明度 · 右键 菜单"));
    out
}

#[cfg(test)]
mod tests {
    use super::nic_key;
    use crate::network::NetInterface;

    #[test]
    fn nic_key_prefers_if_index_and_separates_same_description() {
        let first = NetInterface {
            if_index: Some(8),
            interface_guid: Some("{AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA}".into()),
            name: "WLAN 3".into(),
            description: Some("Same Wi-Fi Adapter".into()),
            ..Default::default()
        };
        let second = NetInterface {
            if_index: Some(12),
            interface_guid: Some("{BBBBBBBB-BBBB-BBBB-BBBB-BBBBBBBBBBBB}".into()),
            name: "WLAN 4".into(),
            description: Some("Same Wi-Fi Adapter".into()),
            ..Default::default()
        };
        assert_eq!(nic_key(&first), "if:8");
        assert_eq!(nic_key(&second), "if:12");
        assert_ne!(nic_key(&first), nic_key(&second));
    }

    #[test]
    fn nic_key_falls_back_to_normalized_guid_then_description() {
        let mut n = NetInterface {
            name: " Ethernet ".into(),
            description: Some(" Same Description ".into()),
            ..Default::default()
        };
        assert_eq!(nic_key(&n), "same description");
        n.interface_guid = Some("{aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa}".into());
        assert_eq!(
            nic_key(&n),
            "guid:AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA"
        );
        n.if_index = Some(0);
        assert!(nic_key(&n).starts_with("guid:"));
    }
}

