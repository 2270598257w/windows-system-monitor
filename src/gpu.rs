//! GPU：NVML（NVIDIA 全量指标）+ DXGI（sysinfo）+ WMI（驱动/视频模式）。

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor, TemperatureThreshold};
use nvml_wrapper::enums::device::UsedGpuMemory;
use nvml_wrapper::Nvml;
use serde::Serialize;
use sysinfo::Gpus;
use windows_sys::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA, PdhAddEnglishCounterW,
    PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};

use crate::util::{NS_CIMV2, Wmi, row_str, row_u64};

#[derive(Debug, Clone, Default, Serialize)]
pub struct GpuClocks {
    pub graphics_mhz: Option<u32>,
    pub sm_mhz: Option<u32>,
    pub memory_mhz: Option<u32>,
    pub video_mhz: Option<u32>,
    pub max_graphics_mhz: Option<u32>,
    pub max_sm_mhz: Option<u32>,
    pub max_memory_mhz: Option<u32>,
    pub max_video_mhz: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GpuProcess {
    pub pid: u32,
    pub name: Option<String>,
    pub kind: String,
    pub used_memory_bytes: Option<u64>,
    /// NVML 给出的 SM（核心）占用百分比。
    pub utilization_percent: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GpuInfo {
    pub index: Option<u32>,
    pub name: String,
    pub vendor: Option<String>,
    pub source: String,
    /// DXGI 适配器 LUID（低 32 位 / 高 32 位），用于关联性能计数器。
    pub luid: Option<(u32, i32)>,
    pub driver_version: Option<String>,
    pub driver_date: Option<String>,
    pub status: Option<String>,
    pub pnp_device_id: Option<String>,
    pub video_mode: Option<String>,
    pub refresh_rate_hz: Option<u64>,

    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    pub vram_free_bytes: Option<u64>,
    pub vram_reserved_bytes: Option<u64>,
    /// 共享显存占用（WDDM SharedUsage / TotalCommitted），字节。
    pub shared_vram_bytes: Option<u64>,
    pub adapter_ram_bytes: Option<u64>,
    pub bar1_total_bytes: Option<u64>,
    pub bar1_used_bytes: Option<u64>,

    pub gpu_usage_percent: Option<u32>,
    pub memory_usage_percent: Option<u32>,
    pub encoder_usage_percent: Option<u32>,
    pub decoder_usage_percent: Option<u32>,

    pub temperature_c: Option<u32>,
    pub slowdown_threshold_c: Option<u32>,
    pub shutdown_threshold_c: Option<u32>,

    pub power_draw_watts: Option<f64>,
    pub power_limit_watts: Option<f64>,
    pub default_power_limit_watts: Option<f64>,
    pub energy_consumption_joules: Option<f64>,

    pub fan_count: Option<u32>,
    pub fan_speed_percent: Option<u32>,
    pub fan_rpm: Option<u32>,

    pub clocks: GpuClocks,
    pub performance_state: Option<String>,
    pub throttle_reasons: Option<String>,

    pub pcie_gen_current: Option<u32>,
    pub pcie_gen_max: Option<u32>,
    pub pcie_width_current: Option<u32>,
    pub pcie_width_max: Option<u32>,
    pub pci_bus_id: Option<String>,
    pub pci_domain: Option<u32>,
    pub pci_bus: Option<u32>,
    pub pci_device: Option<u32>,

    pub uuid: Option<String>,
    pub serial: Option<String>,
    pub vbios_version: Option<String>,
    pub architecture: Option<String>,
    pub bus_type: Option<String>,
    pub brand: Option<String>,
    pub memory_bus_width_bits: Option<u32>,
    pub cuda_cores: Option<u32>,
    pub compute_capability: Option<String>,
    pub driver_model: Option<String>,
    pub compute_mode: Option<String>,
    pub ecc_enabled: Option<String>,
    pub persistence_mode: Option<bool>,
    pub display_active: Option<bool>,
    pub display_connected: Option<bool>,
    pub board_part_number: Option<String>,
    pub info_rom_version: Option<String>,

    pub processes: Vec<GpuProcess>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GpuList {
    pub nvml_available: bool,
    pub nvidia_driver_version: Option<String>,
    pub cuda_driver_version: Option<String>,
    pub device_count: usize,
    pub devices: Vec<GpuInfo>,
    pub notes: Vec<String>,
}

fn mw(v: Option<u32>) -> Option<f64> {
    v.map(|x| x as f64 / 1000.0)
}

/// PDH 实时 GPU 计数器（常驻查询，每秒收集一次）。
///
/// WMI 的 `Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine` 每次查询
/// 约 0.5 秒，会明显拖慢采集线程；PDH 常驻查询首次建立后只需几毫秒。
/// 它是 AMD / Intel 核显占用与显存的唯一可靠来源（DXGI 不提供实时占用）。
pub struct GpuPerf {
    query: *mut c_void,
    engine: *mut c_void,
    dedicated: *mut c_void,
    shared: *mut c_void,
    committed: *mut c_void,
    /// 逐进程专用显存（`\GPU Process Memory(*)\Dedicated Usage`）。
    proc_mem: *mut c_void,
    /// 初始化失败后的下次重试时间（计数器可能尚未注册）。
    retry_at: Option<Instant>,
}

impl Default for GpuPerf {
    fn default() -> Self {
        Self {
            query: std::ptr::null_mut(),
            engine: std::ptr::null_mut(),
            dedicated: std::ptr::null_mut(),
            shared: std::ptr::null_mut(),
            committed: std::ptr::null_mut(),
            proc_mem: std::ptr::null_mut(),
            retry_at: None,
        }
    }
}

// PDH 句柄只在采集线程内使用；SysMon 不会跨线程移动它。
unsafe impl Send for GpuPerf {}

impl Drop for GpuPerf {
    fn drop(&mut self) {
        if !self.query.is_null() {
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }
}

impl GpuPerf {
    fn open(&mut self) -> bool {
        if !self.query.is_null() {
            return true;
        }
        if let Some(at) = self.retry_at {
            if Instant::now() < at {
                return false;
            }
        }
        unsafe {
            let mut query = std::ptr::null_mut();
            let st = PdhOpenQueryW(std::ptr::null(), 0, &mut query);
            if st != 0 || query.is_null() {
                self.retry_at = Some(Instant::now() + Duration::from_secs(60));
                return false;
            }
            let mut ok = true;
            let mut add = |path: &str| -> *mut c_void {
                let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
                let mut counter = std::ptr::null_mut();
                let status = PdhAddEnglishCounterW(query, wide.as_ptr(), 0, &mut counter);
                if status != 0 || counter.is_null() {
                    ok = false;
                }
                counter
            };
            let engine = add(r"\GPU Engine(*)\Utilization Percentage");
            let dedicated = add(r"\GPU Adapter Memory(*)\Dedicated Usage");
            let shared = add(r"\GPU Adapter Memory(*)\Shared Usage");
            let committed = add(r"\GPU Adapter Memory(*)\Total Committed");
            let proc_mem = add(r"\GPU Process Memory(*)\Dedicated Usage");
            if !ok {
                PdhCloseQuery(query);
                self.retry_at = Some(Instant::now() + Duration::from_secs(60));
                return false;
            }
            self.query = query;
            self.engine = engine;
            self.dedicated = dedicated;
            self.shared = shared;
            self.committed = committed;
            self.proc_mem = proc_mem;
            true
        }
    }

    /// 返回 (每个 LUID 的最大引擎占用, 每个 LUID 的显存字节,
    ///       每个 (LUID, PID) 的最大占用, 每个 (LUID, PID) 的专用显存字节)。
    fn sample(
        &mut self,
    ) -> (
        HashMap<String, u32>,
        HashMap<String, (u64, u64, u64)>,
        HashMap<(String, u32), u32>,
        HashMap<(String, u32), u64>,
    ) {
        let mut usage = HashMap::new();
        let mut memory = HashMap::new();
        let mut processes = HashMap::new();
        let mut proc_memory = HashMap::new();
        if !self.open() {
            return (usage, memory, processes, proc_memory);
        }
        unsafe {
            let st = PdhCollectQueryData(self.query);
            if st != 0 {
                return (usage, memory, processes, proc_memory);
            }
        }

        for (counter, kind) in [
            (self.engine, CounterKind::Engine),
            (self.dedicated, CounterKind::Dedicated),
            (self.shared, CounterKind::Shared),
            (self.committed, CounterKind::Committed),
            (self.proc_mem, CounterKind::ProcMem),
        ] {
            let rows = unsafe { formatted_rows(counter, matches!(kind, CounterKind::Engine)) };
            for (name, value) in rows {
                let Some(luid) = luid_from_instance(&name) else {
                    continue;
                };
                match kind {
                    CounterKind::Engine => {
                        let pct = value.clamp(0.0, 100.0).round() as u32;
                        let e = usage.entry(luid.clone()).or_insert(0);
                        *e = (*e).max(pct);
                        if let Some(pid) = pid_from_instance(&name) {
                            let e = processes.entry((luid, pid)).or_insert(0);
                            *e = (*e).max(pct);
                        }
                    }
                    CounterKind::Dedicated => {
                        memory.entry(luid).or_insert((0, 0, 0)).0 = value.max(0.0) as u64;
                    }
                    CounterKind::Shared => {
                        memory.entry(luid).or_insert((0, 0, 0)).1 = value.max(0.0) as u64;
                    }
                    CounterKind::Committed => {
                        memory.entry(luid).or_insert((0, 0, 0)).2 = value.max(0.0) as u64;
                    }
                    CounterKind::ProcMem => {
                        if let Some(pid) = pid_from_instance(&name) {
                            let bytes = value.max(0.0) as u64;
                            if bytes > 0 {
                                let e = proc_memory.entry((luid, pid)).or_insert(0);
                                if bytes > *e {
                                    *e = bytes;
                                }
                            }
                        }
                    }
                }
            }
        }
        (usage, memory, processes, proc_memory)
    }
}

#[derive(Clone, Copy)]
enum CounterKind {
    Engine,
    Dedicated,
    Shared,
    Committed,
    ProcMem,
}

/// 读取一个通配符计数器的全部实例值（百分比用 double，字节数用 large）。
unsafe fn formatted_rows(counter: *mut c_void, double: bool) -> Vec<(String, f64)> {
    if counter.is_null() {
        return Vec::new();
    }
    unsafe {
        let mut size: u32 = 0;
        let mut count: u32 = 0;
        let fmt = if double {
            PDH_FMT_DOUBLE
        } else {
            windows_sys::Win32::System::Performance::PDH_FMT_LARGE
        };
        let status = PdhGetFormattedCounterArrayW(
            counter,
            fmt,
            &mut size,
            &mut count,
            std::ptr::null_mut(),
        );
        if status != PDH_MORE_DATA || size == 0 {
            return Vec::new();
        }
        let cap = (size as usize).div_ceil(std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>());
        let mut items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); cap.max(1)];
        let status = PdhGetFormattedCounterArrayW(
            counter,
            fmt,
            &mut size,
            &mut count,
            items.as_mut_ptr(),
        );
        if status != 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count as usize);
        for item in items.iter().take(count as usize) {
            if item.szName.is_null() {
                continue;
            }
            let mut len = 0usize;
            while *item.szName.add(len) != 0 && len < 1024 {
                len += 1;
            }
            let name = String::from_utf16_lossy(std::slice::from_raw_parts(item.szName, len));
            // CStatus == 0 表示数据有效。
            if item.FmtValue.CStatus == 0 {
                let v = if double {
                    item.FmtValue.Anonymous.doubleValue
                } else {
                    item.FmtValue.Anonymous.largeValue as f64
                };
                if v.is_finite() {
                    out.push((name, v));
                }
            }
        }
        out
    }
}

pub fn collect(
    process_names: &HashMap<u32, String>,
    wmi: &mut Wmi,
    nvml: &mut Option<Nvml>,
    gpus: &mut Option<Gpus>,
    perf: &mut GpuPerf,
    fast: bool,
    base: Option<&GpuList>,
) -> GpuList {
    let mut list = GpuList::default();

    // ---- DXGI 侧（所有显卡通用）：句柄缓存，避免每次重新枚举 ----
    if gpus.is_none() {
        *gpus = Gpus::new_with_refreshed_list().ok();
    } else if let Some(g) = gpus.as_mut() {
        g.refresh(false);
    }
    let mut dxgi: Vec<GpuInfo> = Vec::new();
    let luid_map = dxgi_luids();
    if let Some(all) = gpus.as_ref() {
        for g in all.iter() {
            let model = g.model().unwrap_or("未知显卡").to_string();
            let luid = luid_map
                .iter()
                .find(|(name, _)| names_match(name, &model))
                .map(|(_, luid)| *luid);
            dxgi.push(GpuInfo {
                name: model,
                vendor: g.vendor().map(|s| s.to_string()),
                source: "DXGI".to_string(),
                luid,
                gpu_usage_percent: g.usage().map(|v| v as u32),
                vram_total_bytes: g.total_memory(),
                vram_used_bytes: g.used_memory(),
                pci_domain: Some(g.pci().domain),
                pci_bus: Some(g.pci().bus),
                pci_device: Some(g.pci().device),
                ..Default::default()
            });
        }
    } else {
        list.notes.push("DXGI 显卡枚举失败".to_string());
    }

    // ---- NVML（NVIDIA 全量）：句柄缓存，初始化很贵 ----
    if std::env::var_os("SYSMON_TEST_NO_NVML").is_some() {
        list.notes.push("故障注入：NVML 已禁用，使用 DXGI/PDH 降级".into());
    } else if nvml.is_none() {
        match Nvml::init() {
            Ok(n) => *nvml = Some(n),
            Err(e) => {
                list.notes
                    .push(format!("NVML 不可用（未检测到 NVIDIA 驱动）: {e}"));
            }
        }
    }
    let mut nvml_devices: Vec<GpuInfo> = Vec::new();
    if let Some(nvml) = nvml.as_ref() {
        list.nvml_available = true;
        list.nvidia_driver_version = nvml.sys_driver_version().ok();
        list.cuda_driver_version = nvml
            .sys_cuda_driver_version()
            .ok()
            .map(|v| format!("{}.{}", v / 1000, (v % 1000) / 10));
        let count = nvml.device_count().unwrap_or(0);
        for i in 0..count {
            let Ok(dev) = nvml.device_by_index(i) else {
                continue;
            };
                let mut g = GpuInfo {
                    index: Some(i),
                    name: dev.name().unwrap_or_else(|_| format!("NVIDIA GPU {i}")),
                    source: "NVML".to_string(),
                    uuid: dev.uuid().ok(),
                    serial: dev.serial().ok(),
                    vbios_version: dev.vbios_version().ok(),
                    board_part_number: dev.board_part_number().ok(),
                    info_rom_version: dev.info_rom_image_version().ok(),
                    brand: dev.brand().ok().map(|b| format!("{b:?}")),
                    architecture: dev.architecture().ok().map(|a| format!("{a:?}")),
                    bus_type: dev.bus_type().ok().map(|b| format!("{b:?}")),
                    memory_bus_width_bits: dev.memory_bus_width().ok(),
                    cuda_cores: dev.num_cores().ok(),
                    compute_capability: dev
                        .cuda_compute_capability()
                        .ok()
                        .map(|c| format!("{}.{}", c.major, c.minor)),
                    driver_model: dev.driver_model().ok().map(|d| format!("{d:?}")),
                    compute_mode: dev.compute_mode().ok().map(|c| format!("{c:?}")),
                    ecc_enabled: dev.is_ecc_enabled().ok().map(|e| format!("{e:?}")),
                    persistence_mode: None,
                    display_active: dev.is_display_active().ok(),
                    display_connected: dev.is_display_connected().ok(),
                    performance_state: dev.performance_state().ok().map(|p| format!("{p:?}")),
                    throttle_reasons: dev.current_throttle_reasons().ok().map(|t| format!("{t:?}")),
                    ..Default::default()
                };

                if let Ok(mem) = dev.memory_info() {
                    g.vram_total_bytes = Some(mem.total);
                    g.vram_used_bytes = Some(mem.used);
                    g.vram_free_bytes = Some(mem.free);
                    g.vram_reserved_bytes = Some(mem.reserved);
                }
                if let Ok(bar1) = dev.bar1_memory_info() {
                    g.bar1_total_bytes = Some(bar1.total);
                    g.bar1_used_bytes = Some(bar1.used);
                }
                if let Ok(u) = dev.utilization_rates() {
                    g.gpu_usage_percent = Some(u.gpu);
                    g.memory_usage_percent = Some(u.memory);
                }
                g.encoder_usage_percent = dev.encoder_utilization().ok().map(|u| u.utilization);
                g.decoder_usage_percent = dev.decoder_utilization().ok().map(|u| u.utilization);
                g.temperature_c = dev.temperature(TemperatureSensor::Gpu).ok();
                g.slowdown_threshold_c = dev.temperature_threshold(TemperatureThreshold::Slowdown).ok();
                g.shutdown_threshold_c = dev.temperature_threshold(TemperatureThreshold::Shutdown).ok();
                g.power_draw_watts = mw(dev.power_usage().ok());
                g.power_limit_watts = mw(dev.power_management_limit().ok());
                g.default_power_limit_watts = mw(dev.power_management_limit_default().ok());
                g.energy_consumption_joules =
                    dev.total_energy_consumption().ok().map(|mj| mj as f64 / 1000.0);
                g.fan_count = dev.num_fans().ok();
                g.fan_speed_percent = dev.fan_speed(0).ok();
                g.fan_rpm = dev.fan_speed_rpm(0).ok();

                g.clocks = GpuClocks {
                    graphics_mhz: dev.clock_info(Clock::Graphics).ok(),
                    sm_mhz: dev.clock_info(Clock::SM).ok(),
                    memory_mhz: dev.clock_info(Clock::Memory).ok(),
                    video_mhz: dev.clock_info(Clock::Video).ok(),
                    max_graphics_mhz: dev.max_clock_info(Clock::Graphics).ok(),
                    max_sm_mhz: dev.max_clock_info(Clock::SM).ok(),
                    max_memory_mhz: dev.max_clock_info(Clock::Memory).ok(),
                    max_video_mhz: dev.max_clock_info(Clock::Video).ok(),
                };

                g.pcie_gen_current = dev.current_pcie_link_gen().ok();
                g.pcie_gen_max = dev.max_pcie_link_gen().ok();
                g.pcie_width_current = dev.current_pcie_link_width().ok();
                g.pcie_width_max = dev.max_pcie_link_width().ok();
                if let Ok(pci) = dev.pci_info() {
                    g.pci_bus_id = Some(pci.bus_id);
                    g.pci_domain = Some(pci.domain);
                    g.pci_bus = Some(pci.bus);
                    g.pci_device = Some(pci.device);
                }

                // 逐进程 SM 占用（NVML 采样缓冲）
                let mut util_by_pid: HashMap<u32, u32> = HashMap::new();
                if let Ok(samples) = dev.process_utilization_stats(None::<u64>) {
                    for s in samples {
                        let entry = util_by_pid.entry(s.pid).or_insert(0);
                        if s.sm_util > *entry {
                            *entry = s.sm_util;
                        }
                    }
                }

                let mut push_procs = |kind: &str, procs: Vec<nvml_wrapper::struct_wrappers::device::ProcessInfo>| {
                    for p in procs {
                        let used = match p.used_gpu_memory {
                            UsedGpuMemory::Used(b) => Some(b),
                            UsedGpuMemory::Unavailable => None,
                        };
                        g.processes.push(GpuProcess {
                            pid: p.pid,
                            name: process_names.get(&p.pid).cloned(),
                            kind: kind.to_string(),
                            used_memory_bytes: used,
                            utilization_percent: util_by_pid.get(&p.pid).copied(),
                        });
                    }
                };
                push_procs("compute", dev.running_compute_processes().unwrap_or_default());
                push_procs("graphics", dev.running_graphics_processes().unwrap_or_default());

                // Windows/WDDM 下两个列表通常完全一致，按 PID 合并去重
                let mut merged: Vec<GpuProcess> = Vec::new();
                for p in g.processes.drain(..) {
                    if let Some(existing) = merged.iter_mut().find(|x| x.pid == p.pid) {
                        if !existing.kind.contains(&p.kind) {
                            existing.kind = format!("{}+{}", existing.kind, p.kind);
                        }
                        if existing.used_memory_bytes.is_none() {
                            existing.used_memory_bytes = p.used_memory_bytes;
                        }
                        if existing.utilization_percent.is_none() {
                            existing.utilization_percent = p.utilization_percent;
                        }
                    } else {
                        merged.push(p);
                    }
                }
                g.processes = merged;

                nvml_devices.push(g);
            }
        }

    // ---- WMI 视频控制器（驱动版本、模式、PnP）：快速刷新时复用上一次完整采集 ----
    let mut wmi_rows = Vec::new();
    if fast {
        if let Some(b) = base {
            for d in &b.devices {
                wmi_rows.push((
                    d.name.clone(),
                    d.driver_version.clone(),
                    d.driver_date.clone(),
                    d.status.clone(),
                    d.pnp_device_id.clone(),
                    d.vendor.clone(),
                    d.adapter_ram_bytes,
                    None,
                    None,
                    d.refresh_rate_hz,
                    None,
                ));
            }
        }
    } else {
        for row in wmi.rows(NS_CIMV2, "SELECT * FROM Win32_VideoController") {
            wmi_rows.push((
                row_str(&row, "Name").unwrap_or_default(),
                row_str(&row, "DriverVersion"),
                row_str(&row, "DriverDate"),
                row_str(&row, "Status"),
                row_str(&row, "PNPDeviceID"),
                row_str(&row, "AdapterCompatibility"),
                row_u64(&row, "AdapterRAM"),
                row_u64(&row, "CurrentHorizontalResolution"),
                row_u64(&row, "CurrentVerticalResolution"),
                row_u64(&row, "CurrentRefreshRate"),
                row_u64(&row, "CurrentBitsPerPixel"),
            ));
        }
    }

    // ---- Windows GPU 性能计数器：补 DXGI / NVML 拿不到的 AMD / Intel 核显 ----
    // GPUEngine / GPUAdapterMemory 的实例名都带 LUID，与 DXGI GetDesc1 的 LUID 对应。
    // PDH 常驻查询每秒采集一次（几毫秒），不再走每次约 0.5 秒的 WMI 大查询。
    let (luid_usage, luid_mem, luid_procs, luid_proc_mem) = perf.sample();
    // `fast` / `base` 仍用于 WMI 视频控制器的 60 秒缓存。
    let _ = (fast, base);

    let mut devices = nvml_devices;
    for d in dxgi {
        if let Some(x) = devices.iter_mut().find(|x| names_match(&x.name, &d.name)) {
            // NVML 设备本身不提供 LUID，从同名 DXGI 适配器补过来，便于关联计数器。
            if x.luid.is_none() {
                x.luid = d.luid;
            }
            if x.vram_total_bytes.is_none() {
                x.vram_total_bytes = d.vram_total_bytes;
            }
        } else {
            devices.push(d);
        }
    }
    for (name, drv, drv_date, status, pnp, compat, ram, w, h, refresh, bpp) in &wmi_rows {
        let Some(dev) = devices.iter_mut().find(|x| names_match(&x.name, name)) else {
            if name.is_empty() {
                continue;
            }
            devices.push(GpuInfo {
                name: name.clone(),
                source: "WMI".to_string(),
                vendor: compat.clone(),
                driver_version: drv.clone(),
                driver_date: drv_date.clone(),
                status: status.clone(),
                pnp_device_id: pnp.clone(),
                adapter_ram_bytes: *ram,
                ..Default::default()
            });
            continue;
        };
        if dev.driver_version.is_none() {
            dev.driver_version = drv.clone();
        }
        if dev.driver_date.is_none() {
            dev.driver_date = drv_date.clone();
        }
        if dev.status.is_none() {
            dev.status = status.clone();
        }
        if dev.pnp_device_id.is_none() {
            dev.pnp_device_id = pnp.clone();
        }
        if dev.vendor.is_none() {
            dev.vendor = compat.clone();
        }
        if dev.adapter_ram_bytes.is_none() {
            dev.adapter_ram_bytes = *ram;
        }
        if let (Some(w), Some(h)) = (w, h) {
            dev.video_mode = Some(match bpp {
                Some(b) => format!("{w}x{h} @{b}bpp"),
                None => format!("{w}x{h}"),
            });
        }
        if dev.refresh_rate_hz.is_none() {
            dev.refresh_rate_hz = *refresh;
        }
    }

    // ---- 按 LUID 回填 PDH 占用 / 显存 / 进程 ----
    for dev in &mut devices {
        let Some((lo, hi)) = dev.luid else {
            continue;
        };
        // 性能计数器实例名的顺序是 HighPart_LowPart，例如
        // `luid_0x00000000_0x001B1F97`，与 DXGI 的 (LowPart, HighPart) 相反。
        let key = format!("luid_0x{:08X}_0x{lo:08X}", hi as u32);
        if let Some(usage) = luid_usage.get(&key).copied() {
            // NVML 的 SM 利用率更贴近“核心占用”，保留；其余显卡用 PDH 各引擎最大值。
            if dev.source != "NVML" || dev.gpu_usage_percent.is_none() {
                dev.gpu_usage_percent = Some(usage);
            }
        }
        if let Some((dedicated, shared, committed)) = luid_mem.get(&key).copied() {
            if dev.source != "NVML" {
                if dedicated > 0 {
                    dev.vram_used_bytes = Some(dedicated);
                    if dev.vram_total_bytes.is_none() {
                        // 没有总量时至少给一个可显示的已用量；进度条仍需要总量，
                        // 因此这里只作为详细数值，不会伪造百分比。
                        dev.vram_reserved_bytes = None;
                    }
                }
                dev.shared_vram_bytes = Some(shared);
                if committed > 0 {
                    dev.vram_reserved_bytes = Some(committed);
                }
            }
        }
        if dev.source != "NVML" {
            for ((luid, pid), usage) in &luid_procs {
                if luid != &key {
                    continue;
                }
                if let Some(p) = dev.processes.iter_mut().find(|p| p.pid == *pid) {
                    p.utilization_percent = Some((*usage).max(p.utilization_percent.unwrap_or(0)));
                } else {
                    dev.processes.push(GpuProcess {
                        pid: *pid,
                        name: process_names.get(pid).cloned(),
                        kind: "wddm".to_string(),
                        used_memory_bytes: None,
                        utilization_percent: Some(*usage),
                    });
                }
            }
        }
        // 逐进程专用显存：PDH「GPU Process Memory」在 WDDM 上可用（NVML 的
        // 显存字段在消费级显卡上常是 N/A，所以所有显卡都用它补）。
        for ((luid, pid), bytes) in &luid_proc_mem {
            if luid != &key {
                continue;
            }
            if let Some(p) = dev.processes.iter_mut().find(|p| p.pid == *pid) {
                p.used_memory_bytes = Some(p.used_memory_bytes.unwrap_or(0).max(*bytes));
            } else {
                dev.processes.push(GpuProcess {
                    pid: *pid,
                    name: process_names.get(pid).cloned(),
                    kind: "wddm".to_string(),
                    used_memory_bytes: Some(*bytes),
                    utilization_percent: None,
                });
            }
        }
    }

    list.device_count = devices.len();
    list.devices = devices;
    list
}

/// 通过 DXGI 读取每个适配器的 LUID，用于关联 PDH 计数器实例名。
fn dxgi_luids() -> Vec<(String, (u32, i32))> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        for i in 0..8 {
            let Ok(adapter) = factory.EnumAdapters1(i) else {
                break;
            };
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..len]);
            out.push((
                name,
                (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart),
            ));
        }
    }
    out
}

/// 从 `pid_1234_luid_0x00000000_0x001B1F97_phys_0_...` 这类实例名提取规范 LUID。
fn luid_from_instance(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let start = lower.find("luid_0x")?;
    let rest = &lower[start + 5..];
    let mut parts = rest.split('_');
    let lo_txt = parts.next()?.trim_start_matches("0x");
    let hi_txt = parts.next()?.trim_start_matches("0x");
    let lo = u32::from_str_radix(lo_txt, 16).ok()?;
    let hi = u32::from_str_radix(hi_txt, 16).ok()?;
    Some(format!("luid_0x{lo:08X}_0x{hi:08X}"))
}

/// 从实例名提取 PID（`pid_1234_...`）。
fn pid_from_instance(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    let start = lower.find("pid_")? + 4;
    let rest = &lower[start..];
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn names_match(a: &str, b: &str) -> bool {
    let a = a.to_ascii_lowercase();
    let b = b.to_ascii_lowercase();
    !a.is_empty() && !b.is_empty() && (a.contains(&b) || b.contains(&a))
}
