//! sysmon-core：Windows 系统监控内核。
//!
//! 一次性快照即可拿到：硬件静态信息、CPU、内存、显存与 GPU、硬盘、温度、网络流量、
//! 系统激活、开机信息、运行使用信息；全部以结构化 [`Snapshot`] 返回，可直接序列化为 JSON。
//!
//! 性能设计：
//! - 动态指标（CPU/内存/GPU/磁盘/网络/温度/进程）每次采集刷新，速率由相邻快照的差值计算；
//! - 静态信息（硬件、激活、服务/启动项/计划任务、开关机事件）按 TTL 缓存，默认 60 秒；
//! - 性能计数器一律使用 `Win32_PerfRawData_*`，避免 `PerfFormattedData` 每次约 1 秒的采样等待。

pub mod activation;
pub mod boot;
pub mod cleanup;
pub mod cpu;
pub mod disk;
pub mod gpu;
pub mod hardware;
pub mod lhm;
pub mod memory;
pub mod network;
pub mod panel;
pub mod perf;
pub mod thermal;
pub mod usage;
pub mod util;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use nvml_wrapper::Nvml;
use serde::Serialize;
use sysinfo::{
    Components, Disks, Gpus, Networks, ProcessRefreshKind, ProcessesToUpdate, System, Users,
};

use crate::util::Wmi;

/// 单个区块的采集耗时。
#[derive(Debug, Clone, Default, Serialize)]
pub struct SectionTiming {
    pub name: String,
    pub ms: f64,
}

/// 一次完整采集快照。
#[derive(Debug, Clone, Default, Serialize)]
pub struct Snapshot {
    pub collected_at: String,
    pub collected_at_unix_ms: i64,
    pub collect_duration_ms: f64,
    pub elevated: bool,
    pub static_refreshed: bool,
    pub section_ms: Vec<SectionTiming>,
    pub perf: perf::PerfCounters,
    pub hardware: hardware::HardwareInfo,
    pub cpu: cpu::CpuInfo,
    pub memory: memory::MemoryInfo,
    pub gpus: gpu::GpuList,
    pub disks: disk::DiskInfo,
    pub network: network::NetworkInfo,
    pub net_quality: network::NetQuality,
    pub thermal: thermal::ThermalInfo,
    pub activation: activation::ActivationInfo,
    pub boot: boot::BootInfo,
    pub usage: usage::UsageInfo,
    pub warnings: Vec<String>,
}

/// 记录某个区块的采集耗时。
fn timed(out: &mut Vec<SectionTiming>, name: &str, f: &mut dyn FnMut()) {
    let t = Instant::now();
    f();
    out.push(SectionTiming {
        name: name.to_string(),
        ms: t.elapsed().as_secs_f64() * 1000.0,
    });
}

/// 变化缓慢、适合缓存的静态区块。
#[derive(Debug, Clone, Default)]
struct StaticBundle {
    /// 已完成采集的子块（`READY_*` 位掩码）。后台线程每采完一块就发布一次快照，
    /// 接收方只覆盖掩码里标明已采好的块，免得半成品快照把还没轮到的块清空
    /// （表现为启动头一两秒「账户」等静态行一闪一闪地空掉）。
    ready: u8,
    hardware: hardware::HardwareInfo,
    activation: activation::ActivationInfo,
    usage_static: usage::UsageStatic,
    power_events: Vec<boot::PowerEvent>,
}

const READY_HARDWARE: u8 = 1 << 0;
const READY_ACTIVATION: u8 = 1 << 1;
const READY_USAGE: u8 = 1 << 2;
const READY_POWER: u8 = 1 << 3;

/// 采集器：持有 sysinfo 状态与上一次快照的原始计数，用于计算速率等增量指标。
///
/// 调度原则：每个慢区块都有自己独立的刷新时钟，一次采集里**最多**刷新一个静态子块，
/// 这样任何一帧都不会同时撞上多个 WMI 慢查询（原来每 10 秒一次完整采集、每 60 秒一次
/// 静态区块会让界面停更 1~4 秒）。
pub struct SysMon {
    sys: System,
    disks: Disks,
    networks: Networks,
    components: Components,
    net_prev: HashMap<String, (u64, u64)>,
    proc_prev: HashMap<u32, (u64, u64)>,
    /// 逐进程 TCP 累计字节（PID -> (DataBytesIn, DataBytesOut)）。
    net_proc_prev: HashMap<u32, (u64, u64)>,
    prev_perf: Option<perf::PerfCounters>,
    prev_mem: Option<memory::MemoryCounters>,
    prev_disk: Option<disk::DiskCounters>,
    last_enum: Option<Instant>,
    last_proc_refresh: Instant,
    slmgr_cache: Option<String>,
    force_slmgr: bool,
    top_n: usize,
    static_ttl: Duration,
    /// 后台静态采集线程最新发布的完整缓存。
    static_bundle: StaticBundle,
    /// 接收后台静态采集结果；没有接收器（CLI 单次模式）时同步回退。
    static_rx: Option<std::sync::mpsc::Receiver<StaticBundle>>,
    /// 接收后台网络质量探测结果（Wi-Fi 信号 / 延迟）。
    net_quality_rx: Option<std::sync::mpsc::Receiver<network::NetQuality>>,
    /// 后台最近一次发布的网络质量。
    net_quality_cache: network::NetQuality,
    /// CLI 模式没有后台线程：只在第一帧同步探测一次。
    net_quality_sampled: bool,
    static_at: [Option<Instant>; 4],
    /// 各慢区块上次刷新时间。
    cpu_full_at: Option<Instant>,
    mem_full_at: Option<Instant>,
    gpu_full_at: Option<Instant>,
    disk_full_at: Option<Instant>,
    net_full_at: Option<Instant>,
    net_conn_at: Option<Instant>,
    boot_full_at: Option<Instant>,
    thermal_at: Option<Instant>,
    perf_at: Option<Instant>,
    net_at: Option<Instant>,
    disk_at: Option<Instant>,
    /// 慢区块的复用基准：各区块刷新后写回这里。
    last_full: Option<Snapshot>,
    /// 网卡元信息 / TCP / UDP / DNS 这些慢查询的刷新间隔（默认 10 秒）。
    full_interval: Duration,
    /// 进程列表刷新间隔（默认 1 秒）。
    proc_interval: Duration,
    /// 性能计数器 / 内存计数器 / GPU / 流量与磁盘速率的刷新间隔（默认 1 秒）。
    slow_interval: Duration,
    perf_cache: perf::PerfCounters,
    nvml: Option<Nvml>,
    gpus: Option<Gpus>,
    gpu_perf: gpu::GpuPerf,
}

/// CPU 拓扑 / 缓存 / 型号这些几乎不变的 WMI 信息。
const CPU_FULL_INTERVAL: Duration = Duration::from_secs(300);
/// 内存条 / 页面文件。
const MEM_FULL_INTERVAL: Duration = Duration::from_secs(300);
/// 显卡驱动信息（WMI 视频控制器）。
const GPU_FULL_INTERVAL: Duration = Duration::from_secs(60);
/// 物理盘与 SMART / 可靠性计数。
const DISK_FULL_INTERVAL: Duration = Duration::from_secs(30);
/// 启动设备 / 固件 / 开关机设置。
const BOOT_FULL_INTERVAL: Duration = Duration::from_secs(300);
/// 温度与传感器。
const THERMAL_INTERVAL: Duration = Duration::from_secs(30);
/// 网卡与卷的重新枚举。
const ENUM_INTERVAL: Duration = Duration::from_secs(30);

fn is_due(at: Option<Instant>, interval: Duration, now: Instant) -> bool {
    match at {
        Some(t) => now.duration_since(t) >= interval,
        None => true,
    }
}

impl SysMon {
    pub fn new() -> Result<Self> {
        Self::build(false)
    }

    /// 创建采集器；`background_static=true` 时硬件/激活/服务等慢查询在独立线程执行，
    /// 实时快照路径完全不会被它们阻塞（面板使用这个模式）。
    pub fn new_with_background_static(background_static: bool) -> Result<Self> {
        Self::build(background_static)
    }

    fn build(background_static: bool) -> Result<Self> {
        // 只初始化 CPU / 内存；进程枚举（几百个进程）留给采集线程按 proc_interval 刷新，
        // 这样后台线程能更快产出第一帧，面板不用干等。
        let sys = System::new_with_specifics(
            sysinfo::RefreshKind::nothing()
                .with_cpu(sysinfo::CpuRefreshKind::everything())
                .with_memory(sysinfo::MemoryRefreshKind::everything()),
        )
        .map_err(|e| anyhow!("初始化系统信息失败: {e}"))?;
        let disks = Disks::new().map_err(|e| anyhow!("初始化磁盘信息失败: {e}"))?;
        let networks = Networks::new().map_err(|e| anyhow!("初始化网络信息失败: {e}"))?;
        let components = Components::new().map_err(|e| anyhow!("初始化温度组件失败: {e}"))?;

        let (static_tx, static_rx) = std::sync::mpsc::channel::<StaticBundle>();
        // 网络质量（Wi-Fi 信号、网关/公网延迟）会阻塞几百毫秒，同样交给后台线程，
        // 10 秒一轮；主采集循环只读它最近一次发布的结果。
        let (nq_tx, nq_rx) = std::sync::mpsc::channel::<network::NetQuality>();
        if background_static {
            std::thread::spawn(move || {
                let mut wmi = Wmi::new();
                loop {
                    let _ = nq_tx.send(network::collect_quality(&mut wmi));
                    // 探测失败产生的告警不往快照里带（10 秒一条会刷屏）。
                    let _ = wmi.take_warnings();
                    std::thread::sleep(Duration::from_secs(10));
                }
            });
        }
        if background_static {
            std::thread::spawn(move || {
                let mut wmi = Wmi::new();
                let Ok(mut users) = Users::new() else {
                    return;
                };
                let mut slmgr_cache: Option<String> = None;
                let mut bundle = StaticBundle::default();
                loop {
                    // 启动后先把四块静态信息全部补齐；之后每 5 分钟后台刷新一轮。
                    // 任何一块耗时多久都不会影响面板实时数据。
                    bundle.hardware = hardware::collect(&mut wmi);
                    bundle.ready |= READY_HARDWARE;
                    let _ = static_tx.send(bundle.clone());
                    bundle.activation =
                        activation::collect(&mut wmi, &mut slmgr_cache, false);
                    bundle.ready |= READY_ACTIVATION;
                    let _ = static_tx.send(bundle.clone());
                    users.refresh();
                    bundle.usage_static = usage::collect_static(&mut wmi, &users);
                    bundle.ready |= READY_USAGE;
                    let _ = static_tx.send(bundle.clone());
                    bundle.power_events = boot::collect_power_events(&mut wmi);
                    bundle.ready |= READY_POWER;
                    let _ = static_tx.send(bundle.clone());
                    std::thread::sleep(Duration::from_secs(300));
                }
            });
        }

        let now = Instant::now();
        Ok(Self {
            sys,
            disks,
            networks,
            components,
            net_prev: HashMap::new(),
            proc_prev: HashMap::new(),
            net_proc_prev: HashMap::new(),
            prev_perf: None,
            prev_mem: None,
            prev_disk: None,
            // 置为很久以前，让首轮采集立即枚举磁盘 / 网卡（否则新初始化的空列表要等 30 秒）。
            // 开机不足 30 秒时 Instant 减法会下溢 panic，所以用 Option 表示"尚未枚举过"。
            last_enum: None,
            last_proc_refresh: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            slmgr_cache: None,
            force_slmgr: false,
            top_n: 8,
            static_ttl: Duration::from_secs(60),
            static_bundle: StaticBundle::default(),
            static_rx: if background_static { Some(static_rx) } else { None },
            net_quality_rx: if background_static { Some(nq_rx) } else { None },
            net_quality_cache: network::NetQuality::default(),
            net_quality_sampled: false,
            static_at: [None; 4],
            cpu_full_at: None,
            mem_full_at: None,
            gpu_full_at: None,
            disk_full_at: None,
            net_full_at: None,
            net_conn_at: None,
            boot_full_at: None,
            thermal_at: None,
            perf_at: None,
            net_at: None,
            disk_at: None,
            last_full: None,
            full_interval: Duration::from_secs(300),
            proc_interval: Duration::from_secs(1),
            slow_interval: Duration::from_secs(1),
            perf_cache: perf::PerfCounters::default(),
            nvml: None,
            gpus: None,
            gpu_perf: gpu::GpuPerf::default(),
        })
    }

    /// 设置进程 Top 榜单长度。
    pub fn with_top_n(mut self, n: usize) -> Self {
        self.top_n = n.max(1);
        self
    }

    /// 强制执行 `slmgr /xpr` 查询激活到期时间（默认仅在授权状态存疑时执行）。
    pub fn with_force_slmgr(mut self, force: bool) -> Self {
        self.force_slmgr = force;
        self
    }

    /// 静态区块（硬件/激活/服务/启动项/计划任务/开关机事件）的缓存有效期；0 表示每次都刷新。
    pub fn with_static_ttl(mut self, secs: u64) -> Self {
        self.static_ttl = Duration::from_secs(secs);
        self
    }

    /// 快速刷新时每隔多少秒做一次完整采集（默认 10 秒）。
    pub fn with_full_interval(mut self, secs: u64) -> Self {
        self.full_interval = Duration::from_secs(secs.max(1));
        self
    }

    /// 进程列表的刷新间隔（秒，默认 1 秒）。
    pub fn with_proc_interval(mut self, secs: f64) -> Self {
        self.proc_interval = Duration::from_secs_f64(secs.max(0.1));
        self
    }

    fn process_names(&self) -> HashMap<u32, String> {
        self.sys
            .processes()
            .values()
            .map(|p| (p.pid().as_u32(), p.name().to_string_lossy().to_string()))
            .collect()
    }

    /// 执行一次完整采集。
    /// 执行一次完整采集（所有区块都刷新，适合命令行导出）。
    pub fn snapshot(&mut self) -> Snapshot {
        self.collect(true)
    }

    /// 增量采集：动态数据每次刷新，慢区块按各自的时钟轮流刷新，
    /// 任何一帧最多只会撞上一个慢查询，不会出现整屏停更。
    pub fn snapshot_fast(&mut self) -> Snapshot {
        self.collect(false)
    }

    fn collect(&mut self, force: bool) -> Snapshot {
        let started = Instant::now();
        let now = Instant::now();
        let mut wmi = Wmi::new();
        let mut section_ms: Vec<SectionTiming> = Vec::new();

        // ---- 进程列表按较低频率刷新（进程枚举是刷新里最贵的一项） ----
        let proc_due = force || now.duration_since(self.last_proc_refresh) >= self.proc_interval;
        let proc_elapsed = now
            .duration_since(self.last_proc_refresh)
            .as_secs_f64()
            .max(0.001);
        if proc_due {
            self.sys.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                ProcessRefreshKind::nothing()
                    .with_cpu()
                    .with_memory()
                    .with_disk_usage()
                    .with_gpu_usage()
                    .with_gpu_memory()
                    // 进程的可执行路径只在第一次见到时读一次，后续不再查询，几乎零开销；
                    // 字幕与"双击打开资源管理器"都需要它。
                    .with_exe(sysinfo::UpdateKind::OnlyIfNotSet),
            );
        }
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();

        // 流量与磁盘速率按 slow_interval 采样：0.3 秒一次的差值抖动太大
        let net_due = force || is_due(self.net_at, self.slow_interval, now);
        let disk_due = force || is_due(self.disk_at, self.slow_interval, now);
        // 第一次采集只建立累计值基线：sysinfo 可能把开机以来的总读写量
        // 放进"自上次刷新以来的增量"，直接除以 1 秒会得到几百 GB/s 的假峰值。
        let first_disk_sample = self.disk_at.is_none();
        let net_elapsed = self
            .net_at
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(1.0)
            .max(0.001);
        let disk_elapsed = self
            .disk_at
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(1.0)
            .max(0.001);

        // 每 30 秒重新枚举一次网卡与卷：新插入的网卡 / U 盘也要能统计到流量与读写。
        // 注意：磁盘和网络必须各自只在自己的采样点 refresh，否则 sysinfo 的
        // "自上次刷新以来的字节数"会被另一个模块提前清零，导致速率周期性偏低。
        let enum_due = self
            .last_enum
            .map(|t| now.duration_since(t) >= ENUM_INTERVAL)
            .unwrap_or(true);
        if disk_due {
            self.disks.refresh(enum_due);
            // 时间戳必须打在"读取计数器"的这一刻。原来的写法是整段采集结束后才打点，
            // 上一轮如果撞上慢查询（WMI / SMART），下一轮的 elapsed 会被压到几毫秒，
            // 速率被放大上百倍并永久污染开机峰值。
            self.disk_at = Some(Instant::now());
        }
        if net_due {
            // 速率来自 WMI 原始计数器；sysinfo 只补 MAC/MTU/IP 等元信息，
            // 因此只在重新枚举时刷新，避免每秒遍历全部网卡。
            self.networks.refresh(enum_due);
            self.net_at = Some(Instant::now());
        }
        if enum_due && (disk_due || net_due) {
            self.last_enum = Some(now);
        }

        let perf_due = force || is_due(self.perf_at, self.slow_interval, now);
        let gpu_full = force || is_due(self.gpu_full_at, GPU_FULL_INTERVAL, now);
        // 网卡元信息与 TCP/UDP 连接表错开刷新：一次只跑其中一组慢查询
        let net_full = force || is_due(self.net_full_at, self.full_interval, now);
        // 面板模式的 TCP PID 已改由 IP Helper 快速读取，不再刷新昂贵的 WMI 连接表。
        let net_conn = self.static_rx.is_none()
            && (force || (!net_full && is_due(self.net_conn_at, self.full_interval, now)));
        let names = if proc_due || perf_due || net_full || net_conn {
            self.process_names()
        } else {
            HashMap::new()
        };

        // ---- 静态区块：面板模式只读后台线程缓存；CLI 单次模式保留同步采集 ----
        let mut static_refreshed = false;
        if self.static_rx.is_none() {
            let mut due_static: Vec<usize> = (0..4)
                .filter(|i| force || is_due(self.static_at[*i], self.static_ttl, now))
                .collect();
            due_static.sort_by_key(|i| {
                self.static_at[*i]
                    .map(|t| now.duration_since(t))
                    .unwrap_or(Duration::from_secs(u64::MAX / 2))
            });
            if !force {
                due_static.truncate(1);
            }
            let mut bundle = self.static_bundle.clone();
            for i in due_static {
                match i {
                    0 => {
                        bundle.hardware = hardware::collect(&mut wmi);
                        bundle.ready |= READY_HARDWARE;
                    }
                    1 => {
                        let mut cache = self.slmgr_cache.clone();
                        bundle.activation = activation::collect(
                            &mut wmi,
                            &mut cache,
                            self.force_slmgr,
                        );
                        self.slmgr_cache = cache;
                        bundle.ready |= READY_ACTIVATION;
                    }
                    2 => {
                        let Ok(mut users) = Users::new() else {
                            continue;
                        };
                        users.refresh();
                        bundle.usage_static = usage::collect_static(&mut wmi, &users);
                        bundle.ready |= READY_USAGE;
                    }
                    _ => {
                        bundle.power_events = boot::collect_power_events(&mut wmi);
                        bundle.ready |= READY_POWER;
                    }
                }
                self.static_at[i] = Some(Instant::now());
                static_refreshed = true;
            }
            self.static_bundle = bundle;
        }

        // 后台线程通过 channel 发布快照；一次收齐 channel 里的全部结果，
        // 按「已采好的块」逐块合并进缓存，中间过期结果直接被后面的覆盖掉。
        if let Some(rx) = self.static_rx.as_ref() {
            for b in rx.try_iter() {
                if b.ready & READY_HARDWARE != 0 {
                    self.static_bundle.hardware = b.hardware;
                }
                if b.ready & READY_ACTIVATION != 0 {
                    self.static_bundle.activation = b.activation;
                }
                if b.ready & READY_USAGE != 0 {
                    self.static_bundle.usage_static = b.usage_static;
                }
                if b.ready & READY_POWER != 0 {
                    self.static_bundle.power_events = b.power_events;
                }
                self.static_bundle.ready |= b.ready;
                self.static_at.iter_mut().for_each(|t| *t = Some(now));
                static_refreshed = true;
            }
        }
        let bundle = self.static_bundle.clone();

        // ---- 性能计数器 / 内存计数器 / GPU：按 slow_interval 刷新 ----
        let slow_elapsed = self
            .perf_at
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(1.0)
            .max(0.001);
        let mut perf_counters = self.perf_cache.clone();
        if perf_due {
            timed(&mut section_ms, "perf", &mut || {
                perf_counters = perf::collect(&mut wmi, self.prev_perf.as_ref(), slow_elapsed)
            });
            self.prev_perf = Some(perf_counters.clone());
            self.perf_cache = perf_counters.clone();
            self.perf_at = Some(Instant::now());
        }

        // 慢区块的复用基准：刷新过的区块写回这里，下一帧直接复用
        let mut base = self.last_full.take().unwrap_or_default();

        let cpu_full = force || is_due(self.cpu_full_at, CPU_FULL_INTERVAL, now);
        let mut cpu_info = cpu::CpuInfo::default();
        timed(&mut section_ms, "cpu", &mut || {
            cpu_info = cpu::collect(
                &self.sys,
                &mut wmi,
                &perf_counters,
                !cpu_full,
                Some(&base.cpu),
            )
        });
        if cpu_full {
            self.cpu_full_at = Some(Instant::now());
            base.cpu = cpu_info.clone();
        }
        // 实时频率：基准频率 × 当前占最大频率的百分比
        if let Some(pct) = perf_counters.cpu_percent_of_max_frequency {
            let base_mhz = perf_counters
                .cpu_frequency_mhz
                .or(cpu_info.max_clock_speed_mhz)
                .unwrap_or(0);
            if pct > 0 && pct <= 400 && base_mhz > 0 {
                cpu_info.current_clock_speed_mhz = Some(base_mhz * pct / 100);
            }
        }

        let mem_full = force || is_due(self.mem_full_at, MEM_FULL_INTERVAL, now);
        let mut mem_info = memory::MemoryInfo::default();
        timed(&mut section_ms, "memory", &mut || {
            mem_info = memory::collect(
                &self.sys,
                &mut wmi,
                self.prev_mem.as_ref(),
                slow_elapsed,
                !mem_full,
                Some(&base.memory),
                perf_due,
            )
        });
        if perf_due {
            self.prev_mem = Some(mem_info.counters());
        }
        if perf_due || mem_full {
            base.memory = mem_info.clone();
        }
        if mem_full {
            self.mem_full_at = Some(Instant::now());
        }

        let gpu_list = if perf_due {
            let mut g = gpu::GpuList::default();
            timed(&mut section_ms, "gpu", &mut || {
                g = gpu::collect(
                    &names,
                    &mut wmi,
                    &mut self.nvml,
                    &mut self.gpus,
                    &mut self.gpu_perf,
                    !gpu_full,
                    Some(&base.gpus),
                )
            });
            if gpu_full {
                self.gpu_full_at = Some(Instant::now());
            }
            base.gpus = g.clone();
            g
        } else {
            base.gpus.clone()
        };

        let disk_full = force || is_due(self.disk_full_at, DISK_FULL_INTERVAL, now);
        let disk_info = if disk_due {
            // 物理盘计数器现在和卷一样每秒采样；卷速率用 disk_elapsed，
            // 物理盘速率由 disk.rs 按"两次读取计数器"的真实间隔自己计算。
            let phys_elapsed = disk_elapsed;
            let mut d = disk::DiskInfo::default();
            timed(&mut section_ms, "disk", &mut || {
                d = disk::collect(
                    &self.disks,
                    disk_elapsed,
                    phys_elapsed,
                    &mut wmi,
                    self.prev_disk.as_ref(),
                    !disk_full,
                    Some(&base.disks),
                )
            });
            if first_disk_sample {
                for v in &mut d.volumes {
                    v.io.read_bytes_per_sec = None;
                    v.io.write_bytes_per_sec = None;
                }
                for p in &mut d.physical {
                    p.io.read_bytes_per_sec = None;
                    p.io.write_bytes_per_sec = None;
                }
            }
            self.prev_disk = Some(d.counters());
            if disk_full {
                self.disk_full_at = Some(Instant::now());
            }
            base.disks = d.clone();
            d
        } else {
            base.disks.clone()
        };

        let net_info = if net_due {
            let mut n = network::NetworkInfo::default();
            timed(&mut section_ms, "network", &mut || {
                n = network::collect(
                    &self.networks,
                    &names,
                    &mut self.net_prev,
                    net_elapsed,
                    &mut wmi,
                    !net_full,
                    net_conn,
                    Some(&base.network),
                )
            });
            if net_full {
                self.net_full_at = Some(Instant::now());
            }
            if net_conn {
                self.net_conn_at = Some(Instant::now());
            }
            base.network = n.clone();
            n
        } else {
            base.network.clone()
        };

        let thermal_info = if force || is_due(self.thermal_at, THERMAL_INTERVAL, now) {
            self.components.refresh(true);
            let mut t = thermal::ThermalInfo::default();
            timed(&mut section_ms, "thermal", &mut || {
                t = thermal::collect(&self.components, &gpu_list, &disk_info, &mut wmi)
            });
            self.thermal_at = Some(Instant::now());
            base.thermal = t.clone();
            t
        } else {
            base.thermal.clone()
        };

        let boot_full = force || is_due(self.boot_full_at, BOOT_FULL_INTERVAL, now);
        let mut boot_info = boot::BootInfo::default();
        timed(&mut section_ms, "boot", &mut || {
            boot_info = boot::collect(&mut wmi, !boot_full, Some(&base.boot))
        });
        boot_info.last_power_events = bundle.power_events.clone();
        if boot_full {
            self.boot_full_at = Some(Instant::now());
            base.boot = boot_info.clone();
        }

        // 进程占用只在进程列表刷新时重建：否则相邻两帧的累计值没有变化，速率会交替变成 0
        let usage_info = if proc_due {
            let mut u = usage::UsageInfo::default();
            timed(&mut section_ms, "usage", &mut || {
                u = usage::UsageInfo {
                    static_info: bundle.usage_static.clone(),
                    dynamic: usage::collect_dynamic(
                        &self.sys,
                        self.top_n,
                        &perf_counters,
                        &mut self.proc_prev,
                        proc_elapsed,
                        cpu_info.logical_cores,
                    ),
                };
            });
            // 有活跃 TCP 连接的进程里 I/O 最高的，作为"网络占用"榜单
            // 面板模式直接读 IP Helper 的 TCP 表（亚毫秒）；CLI 仍用 WMI 连接明细。
            let tcp_pids = if self.static_rx.is_some() {
                usage::fast_tcp_pids()
            } else {
                net_info
                    .tcp_connections
                    .iter()
                    .filter_map(|c| c.pid)
                    .map(|p| p as u32)
                    .collect()
            };
            usage::fill_top_network(
                &mut u.dynamic,
                &tcp_pids,
                &mut self.net_proc_prev,
                proc_elapsed,
                self.top_n,
            );
            // 逐进程显存占用：sysinfo 的 Local Usage 在 WDDM 上取不到，
            // 用 PDH「GPU Process Memory(*)\Dedicated Usage」补齐。
            usage::apply_gpu_memory(&mut u.dynamic, &gpu_list, self.top_n);
            self.last_proc_refresh = Instant::now();
            base.usage = u.clone();
            u
        } else {
            base.usage.clone()
        };

        self.last_full = Some(base);

        let mut warnings = wmi.take_warnings();
        warnings.sort();
        warnings.dedup();
        warnings.truncate(40);

        // 网络质量：后台线程发布的结果；CLI 模式没有后台线程，只在第一帧同步探测一次。
        if let Some(rx) = self.net_quality_rx.as_ref() {
            for q in rx.try_iter() {
                self.net_quality_cache = q;
            }
        } else if !self.net_quality_sampled {
            self.net_quality_cache = network::collect_quality(&mut wmi);
            self.net_quality_sampled = true;
        }
        let net_quality = self.net_quality_cache.clone();

        let now_local = chrono::Local::now();
        Snapshot {
            collected_at: now_local.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            collected_at_unix_ms: now_local.timestamp_millis(),
            collect_duration_ms: started.elapsed().as_secs_f64() * 1000.0,
            elevated: util::is_elevated(),
            static_refreshed,
            section_ms,
            perf: perf_counters,
            hardware: bundle.hardware,
            cpu: cpu_info,
            memory: mem_info,
            gpus: gpu_list,
            disks: disk_info,
            network: net_info,
            net_quality,
            thermal: thermal_info,
            activation: bundle.activation,
            boot: boot_info,
            usage: usage_info,
            warnings,
        }
    }

    /// 采集并序列化为格式化 JSON。
    pub fn snapshot_json(&mut self) -> String {
        serde_json::to_string_pretty(&self.snapshot())
            .unwrap_or_else(|e| format!("{{\"error\":\"序列化失败: {e}\"}}"))
    }
}
