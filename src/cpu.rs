//! CPU：型号、拓扑、缓存、频率、全核与逐核占用、队列长度、电源计划。

use serde::Serialize;
use sysinfo::System;

use crate::perf::PerfCounters;
use crate::util::{NS_CIMV2, Wmi, reg_str, row_bool, row_str, row_u64, HKLM};

#[derive(Debug, Clone, Default, Serialize)]
pub struct CacheInfo {
    pub level: Option<String>,
    pub cache_type: Option<String>,
    pub size_bytes: Option<u64>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CpuInfo {
    pub brand: Option<String>,
    pub vendor: Option<String>,
    pub manufacturer: Option<String>,
    pub architecture: Option<String>,
    pub socket: Option<String>,
    pub family: Option<String>,
    pub stepping: Option<String>,
    pub processor_id: Option<String>,
    pub physical_cores: Option<usize>,
    pub logical_cores: usize,
    pub usage_percent: f32,
    pub per_core_usage_percent: Vec<f32>,
    pub frequency_mhz: u64,
    pub current_clock_speed_mhz: Option<u64>,
    pub max_clock_speed_mhz: Option<u64>,
    pub l2_cache_bytes: Option<u64>,
    pub l3_cache_bytes: Option<u64>,
    pub caches: Vec<CacheInfo>,
    /// 每颗物理 CPU（插槽）一条记录；单路机器只有一条，双路/多路按插槽数量自动增加。
    pub sockets: Vec<CpuSocket>,
    pub virtualization_firmware_enabled: Option<bool>,
    pub vm_monitor_mode_extensions: Option<bool>,
    pub processor_queue_length: Option<u64>,
    pub context_switches_per_sec: Option<f64>,
    pub context_switches_total: Option<u64>,
    pub power_plan: Option<String>,
}

/// 一颗物理 CPU（插槽）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct CpuSocket {
    pub name: Option<String>,
    pub socket: Option<String>,
    pub processor_id: Option<String>,
    pub physical_cores: Option<usize>,
    pub logical_cores: usize,
    pub current_clock_speed_mhz: Option<u64>,
    pub max_clock_speed_mhz: Option<u64>,
    pub l2_cache_bytes: Option<u64>,
    pub l3_cache_bytes: Option<u64>,
    /// 该插槽的占用（按逻辑核切片求均值）；拿不到拓扑时为空。
    pub usage_percent: Option<f32>,
}

fn power_plan_name() -> Option<String> {
    let guid = reg_str(
        HKLM,
        r"SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes",
        "ActivePowerScheme",
    )?;
    let name = match guid.to_ascii_lowercase().as_str() {
        "381b4222-f694-41f0-9685-ff5bb260df2e" => "平衡",
        "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c" => "高性能",
        "a1841308-3541-4fab-bc81-f71556f20b4a" => "节能",
        "e9a42b02-d5df-448d-aa00-03f14749eb61" => "卓越性能",
        _ => "自定义",
    };
    Some(format!("{name} ({guid})"))
}

pub fn collect(
    sys: &System,
    wmi: &mut Wmi,
    perf: &PerfCounters,
    fast: bool,
    base: Option<&CpuInfo>,
) -> CpuInfo {
    let mut info = CpuInfo {
        logical_cores: sys.cpus().len(),
        usage_percent: sys.global_cpu_usage(),
        per_core_usage_percent: sys.cpus().iter().map(|c| c.usage()).collect(),
        frequency_mhz: sys.cpus().first().map(|c| c.frequency()).unwrap_or(0),
        power_plan: power_plan_name(),
        processor_queue_length: perf.processor_queue_length,
        context_switches_per_sec: perf.context_switches_per_sec,
        context_switches_total: perf.context_switches_total,
        ..Default::default()
    };

    // 拓扑、型号、缓存这些慢信息复用上一次完整采集的结果
    if let Some(b) = base {
        info.brand = b.brand.clone();
        info.vendor = b.vendor.clone();
        info.manufacturer = b.manufacturer.clone();
        info.architecture = b.architecture.clone();
        info.socket = b.socket.clone();
        info.family = b.family.clone();
        info.stepping = b.stepping.clone();
        info.processor_id = b.processor_id.clone();
        info.physical_cores = b.physical_cores;
        info.l2_cache_bytes = b.l2_cache_bytes;
        info.l3_cache_bytes = b.l3_cache_bytes;
        info.caches = b.caches.clone();
        info.sockets = b.sockets.clone();
        info.virtualization_firmware_enabled = b.virtualization_firmware_enabled;
        info.vm_monitor_mode_extensions = b.vm_monitor_mode_extensions;
        // 频率也要带过来，否则快速刷新时"频率"一行会变成空的
        info.current_clock_speed_mhz = b.current_clock_speed_mhz;
        info.max_clock_speed_mhz = b.max_clock_speed_mhz;
        if b.logical_cores > 0 {
            info.logical_cores = b.logical_cores;
        }
    } else {
        info.physical_cores = System::physical_core_count().ok();
    }

    if let Some(cpu) = sys.cpus().first() {
        let brand = cpu.brand().trim();
        if !brand.is_empty() && info.brand.is_none() {
            info.brand = Some(brand.to_string());
        }
        let vendor = cpu.vendor_id().trim();
        if !vendor.is_empty() && info.vendor.is_none() {
            info.vendor = Some(vendor.to_string());
        }
        let name = cpu.name().trim();
        if !name.is_empty() && info.brand.is_none() {
            info.brand = Some(name.to_string());
        }
    }

    if !fast {
        // Win32_Processor 每个插槽一行：必须遍历全部行，双路 / 多路才不会只统计第一颗。
        let rows = wmi.rows(
            NS_CIMV2,
            "SELECT Name, Manufacturer, SocketDesignation, Family, Stepping, ProcessorId, \
             CurrentClockSpeed, MaxClockSpeed, Architecture, VirtualizationFirmwareEnabled, \
             VMMonitorModeExtensions, NumberOfCores, NumberOfLogicalProcessors, L2CacheSize, \
             L3CacheSize FROM Win32_Processor",
        );
        let mut sockets: Vec<CpuSocket> = Vec::with_capacity(rows.len());
        for row in &rows {
            sockets.push(CpuSocket {
                name: row_str(row, "Name"),
                socket: row_str(row, "SocketDesignation"),
                processor_id: row_str(row, "ProcessorId"),
                physical_cores: row_u64(row, "NumberOfCores").map(|v| v as usize),
                logical_cores: row_u64(row, "NumberOfLogicalProcessors").unwrap_or(0) as usize,
                current_clock_speed_mhz: row_u64(row, "CurrentClockSpeed"),
                max_clock_speed_mhz: row_u64(row, "MaxClockSpeed"),
                l2_cache_bytes: row_u64(row, "L2CacheSize").map(|kb| kb * 1024),
                l3_cache_bytes: row_u64(row, "L3CacheSize").map(|kb| kb * 1024),
                usage_percent: None,
            });
        }
        if let Some(first) = rows.first() {
            info.manufacturer = row_str(first, "Manufacturer");
            info.socket = row_str(first, "SocketDesignation");
            info.family = row_str(first, "Family");
            info.stepping = row_str(first, "Stepping");
            info.processor_id = row_str(first, "ProcessorId");
            info.architecture = row_str(first, "Architecture").map(arch_name);
            info.virtualization_firmware_enabled =
                row_bool(first, "VirtualizationFirmwareEnabled");
            info.vm_monitor_mode_extensions = row_bool(first, "VMMonitorModeExtensions");
            if info.brand.is_none() {
                info.brand = row_str(first, "Name");
            }
        }
        if !sockets.is_empty() {
            // 聚合：核心 / 线程 / 缓存按插槽求和，频率取各插槽里最高的那个。
            let sum_opt = |f: fn(&CpuSocket) -> Option<u64>| -> Option<u64> {
                let mut any = false;
                let mut total = 0u64;
                for s in &sockets {
                    if let Some(v) = f(s) {
                        any = true;
                        total = total.saturating_add(v);
                    }
                }
                any.then_some(total)
            };
            let max_opt = |f: fn(&CpuSocket) -> Option<u64>| -> Option<u64> {
                sockets.iter().filter_map(f).max()
            };
            if let Some(cores) = sum_opt(|s| s.physical_cores.map(|v| v as u64)) {
                info.physical_cores = Some(cores as usize);
            }
            let logical: usize = sockets.iter().map(|s| s.logical_cores).sum();
            if logical > 0 {
                info.logical_cores = logical;
            }
            info.l2_cache_bytes = sum_opt(|s| s.l2_cache_bytes);
            info.l3_cache_bytes = sum_opt(|s| s.l3_cache_bytes);
            info.current_clock_speed_mhz = max_opt(|s| s.current_clock_speed_mhz);
            info.max_clock_speed_mhz = max_opt(|s| s.max_clock_speed_mhz);
        }
        info.sockets = sockets;

        for row in wmi.rows(NS_CIMV2, "SELECT * FROM Win32_CacheMemory") {
            info.caches.push(CacheInfo {
                level: row_str(&row, "Level").map(|l| format!("L{l}")),
                cache_type: row_str(&row, "CacheType").map(cache_type_name),
                size_bytes: row_u64(&row, "MaxCacheSize").map(|kb| kb * 1024),
                status: row_str(&row, "Status"),
            });
        }
    }

    // 逐插槽占用：Windows 按插槽顺序枚举逻辑处理器，按各插槽的逻辑核数量切片求均值。
    let per_core = &info.per_core_usage_percent;
    let mut start = 0usize;
    for s in &mut info.sockets {
        if s.logical_cores == 0 {
            continue;
        }
        let end = (start + s.logical_cores).min(per_core.len());
        if start < end {
            s.usage_percent =
                Some(per_core[start..end].iter().sum::<f32>() / (end - start) as f32);
        }
        start += s.logical_cores;
    }

    info
}

fn arch_name(code: String) -> String {
    match code.as_str() {
        "0" => "x86".to_string(),
        "1" => "MIPS".to_string(),
        "2" => "Alpha".to_string(),
        "3" => "PowerPC".to_string(),
        "5" => "ARM".to_string(),
        "6" => "Itanium".to_string(),
        "9" => "x64".to_string(),
        "12" => "ARM64".to_string(),
        other => format!("代码 {other}"),
    }
}

fn cache_type_name(code: String) -> String {
    match code.as_str() {
        "1" => "其他".to_string(),
        "2" => "未知".to_string(),
        "3" => "指令".to_string(),
        "4" => "数据".to_string(),
        "5" => "统一".to_string(),
        other => format!("类型 {other}"),
    }
}
