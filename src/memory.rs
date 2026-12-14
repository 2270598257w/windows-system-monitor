//! 内存：物理/虚拟/提交、缓存与池、页面文件、DIMM 条目。

use serde::Serialize;
use sysinfo::System;
use windows_sys::Win32::System::SystemInformation::{
    GlobalMemoryStatusEx, MEMORYSTATUSEX,
};

use crate::util::{NS_CIMV2, Wmi, row_str, row_u64};

#[derive(Debug, Clone, Default, Serialize)]
pub struct MemoryModule {
    pub bank: Option<String>,
    pub device_locator: Option<String>,
    pub capacity_bytes: Option<u64>,
    pub speed_mts: Option<u64>,
    pub configured_speed_mts: Option<u64>,
    pub manufacturer: Option<String>,
    pub part_number: Option<String>,
    pub serial_number: Option<String>,
    pub form_factor: Option<String>,
    pub memory_type: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PageFileInfo {
    pub name: Option<String>,
    pub allocated_base_size_mb: Option<u64>,
    pub current_usage_mb: Option<u64>,
    pub peak_usage_mb: Option<u64>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MemoryInfo {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub free_bytes: u64,
    pub load_percent: u32,
    pub installed_physical_bytes: Option<u64>,
    pub commit_limit_bytes: Option<u64>,
    pub commit_total_bytes: Option<u64>,
    pub virtual_total_bytes: Option<u64>,
    pub virtual_available_bytes: Option<u64>,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub swap_free_bytes: u64,
    pub cache_bytes: Option<u64>,
    pub paged_pool_bytes: Option<u64>,
    pub nonpaged_pool_bytes: Option<u64>,
    pub page_faults_total: Option<u64>,
    pub pages_input_total: Option<u64>,
    pub pages_output_total: Option<u64>,
    pub page_faults_per_sec: Option<f64>,
    pub pages_input_per_sec: Option<f64>,
    pub pages_output_per_sec: Option<f64>,
    pub modules: Vec<MemoryModule>,
    pub pagefiles: Vec<PageFileInfo>,
}

/// 内存性能计数器的原始累计值（用于相邻快照求速率）。
#[derive(Debug, Clone, Default)]
pub struct MemoryCounters {
    pub page_faults_total: Option<u64>,
    pub pages_input_total: Option<u64>,
    pub pages_output_total: Option<u64>,
}

impl MemoryInfo {
    pub fn counters(&self) -> MemoryCounters {
        MemoryCounters {
            page_faults_total: self.page_faults_total,
            pages_input_total: self.pages_input_total,
            pages_output_total: self.pages_output_total,
        }
    }
}

fn native_status() -> Option<MEMORYSTATUSEX> {
    let mut st: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    st.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut st) };
    if ok != 0 { Some(st) } else { None }
}

pub fn collect(
    sys: &System,
    wmi: &mut Wmi,
    prev: Option<&MemoryCounters>,
    elapsed_secs: f64,
    fast: bool,
    base: Option<&MemoryInfo>,
    use_perf: bool,
) -> MemoryInfo {
    let mut info = MemoryInfo {
        total_bytes: sys.total_memory(),
        used_bytes: sys.used_memory(),
        available_bytes: sys.available_memory(),
        free_bytes: sys.free_memory(),
        swap_total_bytes: sys.total_swap(),
        swap_used_bytes: sys.used_swap(),
        swap_free_bytes: sys.free_swap(),
        ..Default::default()
    };

    if let Some(st) = native_status() {
        info.total_bytes = st.ullTotalPhys;
        info.available_bytes = st.ullAvailPhys;
        info.used_bytes = st.ullTotalPhys.saturating_sub(st.ullAvailPhys);
        info.free_bytes = st.ullAvailPhys;
        info.load_percent = st.dwMemoryLoad;
        info.commit_limit_bytes = Some(st.ullTotalPageFile);
        info.commit_total_bytes = Some(st.ullTotalPageFile.saturating_sub(st.ullAvailPageFile));
        info.virtual_total_bytes = Some(st.ullTotalVirtual);
        info.virtual_available_bytes = Some(st.ullAvailVirtual);
        // 注意：ullTotalPageFile 是"物理内存 + 页面文件"的提交上限，
        // 不能直接当成页面文件大小。页面文件实际用量在下面用性能计数器补。
    }

    // 性能计数器类字段（缓存/池/缺页速率）按较低频率刷新
    if use_perf {
        if let Some(row) = wmi.row(
            NS_CIMV2,
            "SELECT CacheBytes, CommittedBytes, CommitLimit, PoolPagedBytes, PoolNonpagedBytes \
             FROM Win32_PerfRawData_PerfOS_Memory",
        ) {
            info.cache_bytes = row_u64(&row, "CacheBytes");
            info.commit_total_bytes = row_u64(&row, "CommittedBytes");
            info.commit_limit_bytes = row_u64(&row, "CommitLimit");
            info.paged_pool_bytes = row_u64(&row, "PoolPagedBytes");
            info.nonpaged_pool_bytes = row_u64(&row, "PoolNonpagedBytes");
        }

        if let Some(row) = wmi.row(
            NS_CIMV2,
            "SELECT PageFaultsPersec, PagesInputPersec, PagesOutputPersec \
             FROM Win32_PerfRawData_PerfOS_Memory",
        ) {
            info.page_faults_total = row_u64(&row, "PageFaultsPersec");
            info.pages_input_total = row_u64(&row, "PagesInputPersec");
            info.pages_output_total = row_u64(&row, "PagesOutputPersec");

            if let Some(p) = prev {
                let elapsed = if elapsed_secs > 0.0 { elapsed_secs } else { 1.0 };
                let rate = |now: Option<u64>, old: Option<u64>| -> Option<f64> {
                    match (now, old) {
                        (Some(n), Some(o)) if n >= o => Some((n - o) as f64 / elapsed),
                        _ => None,
                    }
                };
                info.page_faults_per_sec = rate(info.page_faults_total, p.page_faults_total);
                info.pages_input_per_sec = rate(info.pages_input_total, p.pages_input_total);
                info.pages_output_per_sec = rate(info.pages_output_total, p.pages_output_total);
            }
        }
    } else if let Some(b) = base {
        info.cache_bytes = b.cache_bytes;
        info.commit_total_bytes = b.commit_total_bytes;
        info.commit_limit_bytes = b.commit_limit_bytes;
        info.paged_pool_bytes = b.paged_pool_bytes;
        info.nonpaged_pool_bytes = b.nonpaged_pool_bytes;
        info.page_faults_total = b.page_faults_total;
        info.pages_input_total = b.pages_input_total;
        info.pages_output_total = b.pages_output_total;
        info.page_faults_per_sec = b.page_faults_per_sec;
        info.pages_input_per_sec = b.pages_input_per_sec;
        info.pages_output_per_sec = b.pages_output_per_sec;
    }

    // DIMM 条目、页面文件、已安装物理内存都很慢：快速刷新时复用上一次完整采集的结果
    if let Some(b) = base {
        info.installed_physical_bytes = b.installed_physical_bytes;
        info.modules = b.modules.clone();
        info.pagefiles = b.pagefiles.clone();
    }
    // 页面文件实际用量：Win32_PageFileUsage 的 CurrentUsage 是 MB 精确值，
    // 比 sysinfo 的 swap 口径可靠（后者在本机常年返回 0）。
    let pf_total_mb: u64 = info
        .pagefiles
        .iter()
        .filter_map(|p| p.allocated_base_size_mb)
        .sum();
    let pf_used_mb: u64 = info
        .pagefiles
        .iter()
        .filter_map(|p| p.current_usage_mb)
        .sum();
    if pf_total_mb > 0 {
        info.swap_total_bytes = pf_total_mb * 1024 * 1024;
        info.swap_used_bytes = pf_used_mb * 1024 * 1024;
        info.swap_free_bytes = info.swap_total_bytes.saturating_sub(info.swap_used_bytes);
    }
    if fast {
        return info;
    }

    if let Some(row) = wmi.row(NS_CIMV2, "SELECT TotalPhysicalMemory FROM Win32_ComputerSystem") {
        info.installed_physical_bytes = row_u64(&row, "TotalPhysicalMemory");
    }

    for row in wmi.rows(NS_CIMV2, "SELECT * FROM Win32_PhysicalMemory") {
        info.modules.push(MemoryModule {
            bank: row_str(&row, "BankLabel"),
            device_locator: row_str(&row, "DeviceLocator"),
            capacity_bytes: row_u64(&row, "Capacity"),
            speed_mts: row_u64(&row, "Speed"),
            configured_speed_mts: row_u64(&row, "ConfiguredClockSpeed"),
            manufacturer: row_str(&row, "Manufacturer"),
            part_number: row_str(&row, "PartNumber"),
            serial_number: row_str(&row, "SerialNumber"),
            form_factor: row_str(&row, "FormFactor").map(form_factor_name),
            memory_type: row_str(&row, "SMBIOSMemoryType").map(memory_type_name),
        });
    }

    for row in wmi.rows(NS_CIMV2, "SELECT * FROM Win32_PageFileUsage") {
        info.pagefiles.push(PageFileInfo {
            name: row_str(&row, "Name"),
            allocated_base_size_mb: row_u64(&row, "AllocatedBaseSize"),
            current_usage_mb: row_u64(&row, "CurrentUsage"),
            peak_usage_mb: row_u64(&row, "PeakUsage"),
            status: row_str(&row, "Status"),
        });
    }
    // 完整采集拿到新的页面文件表后立即重算，否则要等下一次 perf 刷新。
    let pf_total_mb: u64 = info
        .pagefiles
        .iter()
        .filter_map(|p| p.allocated_base_size_mb)
        .sum();
    let pf_used_mb: u64 = info
        .pagefiles
        .iter()
        .filter_map(|p| p.current_usage_mb)
        .sum();
    if pf_total_mb > 0 {
        info.swap_total_bytes = pf_total_mb * 1024 * 1024;
        info.swap_used_bytes = pf_used_mb * 1024 * 1024;
        info.swap_free_bytes = info.swap_total_bytes.saturating_sub(info.swap_used_bytes);
    }

    info
}

fn form_factor_name(code: String) -> String {
    match code.as_str() {
        "0" => "未知".to_string(),
        "1" => "其他".to_string(),
        "2" => "SIP".to_string(),
        "3" => "DIP".to_string(),
        "4" => "ZIP".to_string(),
        "5" => "SOJ".to_string(),
        "6" => "专有".to_string(),
        "7" => "SIMM".to_string(),
        "8" => "DIMM".to_string(),
        "9" => "TSOP".to_string(),
        "10" => "PGA".to_string(),
        "11" => "RIMM".to_string(),
        "12" => "SODIMM".to_string(),
        "13" => "SRIMM".to_string(),
        "14" => "SMD".to_string(),
        "15" => "SSMP".to_string(),
        "16" => "QFP".to_string(),
        "17" => "TQFP".to_string(),
        "18" => "SOIC".to_string(),
        "19" => "LCC".to_string(),
        "20" => "PLCC".to_string(),
        "21" => "BGA".to_string(),
        "22" => "FPBGA".to_string(),
        "23" => "LGA".to_string(),
        other => format!("形态 {other}"),
    }
}

fn memory_type_name(code: String) -> String {
    match code.as_str() {
        "20" => "DDR".to_string(),
        "21" => "DDR2".to_string(),
        "24" => "DDR3".to_string(),
        "26" => "DDR4".to_string(),
        "34" => "DDR5".to_string(),
        "35" => "LPDDR4".to_string(),
        "36" => "LPDDR5".to_string(),
        other => format!("类型 {other}"),
    }
}
