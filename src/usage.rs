//! 使用信息：用户会话、服务、启动项、计划任务、电源、显示、音频、时区（静态，可缓存）
//! 以及进程占用榜单（动态，每次采集刷新）。

use std::collections::HashMap;

use serde::Serialize;
use sysinfo::{System, Users};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows_sys::Win32::System::Threading::{
    GetPriorityClass, GetProcessHandleCount, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::perf::PerfCounters;
use crate::util::{
    HKCU, HKLM, NS_CIMV2, NS_TASK, Wmi, reg_str, reg_u32, row_datetime, row_str, row_u64,
};

#[derive(Debug, Clone, Default, Serialize)]
pub struct ProcessBrief {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub name: String,
    pub exe: Option<String>,
    /// 原始 CPU 占用（单核基准，多线程进程可以超过 100%）。
    pub cpu_percent: f32,
    /// 归一化到全部逻辑核心的 CPU 占用（0~100）。
    pub cpu_percent_total: f32,
    pub memory_bytes: u64,
    pub virtual_memory_bytes: u64,
    pub gpu_memory_bytes: Option<u64>,
    pub gpu_usage_percent: Option<f32>,
    pub status: String,
    pub session_id: Option<u32>,
    pub start_time_unix: u64,
    pub run_time_seconds: u64,
    pub accumulated_cpu_time_ms: u64,
    pub disk_read_bytes: u64,
    pub disk_written_bytes: u64,
    /// 磁盘（Windows 上含网络/管道）读速率。
    pub disk_read_bytes_per_sec: f64,
    /// 磁盘（Windows 上含网络/管道）写速率。
    pub disk_write_bytes_per_sec: f64,
    /// TCP 应用层下行字节速率（GetPerTcpConnectionEStats，按 PID 汇总）。
    pub net_rx_bytes_per_sec: f64,
    /// TCP 应用层上行字节速率（GetPerTcpConnectionEStats，按 PID 汇总）。
    pub net_tx_bytes_per_sec: f64,
    /// 进程打开的句柄数；持续上涨往往意味着句柄泄漏（界面会越来越卡）。
    pub handle_count: Option<u32>,
    /// 优先级类（实时 / 高 / 高于正常 / 正常 / 低于正常 / 低）。
    pub priority: Option<String>,
    /// 本轮采样到的 TCP 下行/上行字节增量（用于跨快照求速率）。
    #[serde(skip)]
    pub net_rx_delta: u64,
    #[serde(skip)]
    pub net_tx_delta: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionInfo {
    pub logon_id: Option<String>,
    pub logon_type: Option<String>,
    pub authentication_package: Option<String>,
    pub start_time: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LocalUser {
    pub name: String,
    pub groups: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ServiceSummary {
    pub total: usize,
    pub running: usize,
    pub stopped: usize,
    pub auto_start: usize,
    pub manual_start: usize,
    pub disabled: usize,
    pub running_names: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct StartupItem {
    pub name: Option<String>,
    pub command: Option<String>,
    pub location: Option<String>,
    pub user: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TaskSummary {
    pub total: usize,
    pub enabled: usize,
    pub running: usize,
    pub disabled: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PowerInfo {
    pub ac_line_status: Option<String>,
    pub battery_present: Option<bool>,
    pub battery_percent: Option<u8>,
    pub battery_life_seconds: Option<u32>,
    pub battery_full_life_seconds: Option<u32>,
    pub battery_flag: Option<u8>,
    pub battery_name: Option<String>,
    pub battery_status: Option<String>,
    pub battery_chemistry: Option<String>,
    pub design_capacity_mwh: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DisplayInfo {
    pub name: Option<String>,
    pub mode: Option<String>,
    pub resolution: Option<String>,
    pub refresh_rate_hz: Option<u64>,
    pub status: Option<String>,
}

/// 变化缓慢的静态使用信息。
#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageStatic {
    pub hostname: Option<String>,
    pub current_user: Option<String>,
    pub domain_or_workgroup: Option<String>,
    pub console_user: Option<String>,
    pub timezone: Option<String>,
    pub timezone_bias_minutes: Option<i32>,
    pub locale: Option<String>,
    pub os_language: Option<String>,
    pub country_code: Option<String>,
    pub users: Vec<LocalUser>,
    pub sessions: Vec<SessionInfo>,
    pub services: ServiceSummary,
    pub startup_items: Vec<StartupItem>,
    pub scheduled_tasks: TaskSummary,
    pub power: PowerInfo,
    pub displays: Vec<DisplayInfo>,
    pub audio_devices: Vec<String>,
}

/// 每次采集都会变化的进程信息。
#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageDynamic {
    pub process_count: usize,
    pub thread_count: Option<u64>,
    pub system_calls_per_sec: Option<f64>,
    pub system_calls_total: Option<u64>,
    pub top_cpu_processes: Vec<ProcessBrief>,
    pub top_memory_processes: Vec<ProcessBrief>,
    pub top_disk_processes: Vec<ProcessBrief>,
    pub top_gpu_processes: Vec<ProcessBrief>,
    /// TCP 速率最高的进程；无 EStats 权限时退化为按 I/O 排序的近似榜。
    pub top_network_processes: Vec<ProcessBrief>,
    /// true = 逐进程 TCP 字节统计不可用，网络榜是磁盘/管道 I/O 近似值。
    pub network_estimated: bool,
    pub gpu_processes: Vec<ProcessBrief>,
    /// 全部进程（按 CPU 占用降序），面板的滚动列表与分类置顶都从这里取。
    pub all_processes: Vec<ProcessBrief>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageInfo {
    #[serde(flatten)]
    pub static_info: UsageStatic,
    #[serde(flatten)]
    pub dynamic: UsageDynamic,
}

fn logon_type_name(code: u64) -> &'static str {
    match code {
        0 => "系统",
        2 => "本地控制台",
        3 => "网络",
        4 => "批处理",
        5 => "服务",
        7 => "解锁",
        8 => "网络明文",
        9 => "新凭据",
        10 => "远程桌面",
        11 => "缓存交互",
        _ => "其他",
    }
}

/// 优先级类常量的可读名称。
fn priority_name(class: u32) -> &'static str {
    match class {
        0x0000_0100 => "实时",
        0x0000_0080 => "高",
        0x0000_8000 => "高于正常",
        0x0000_0020 => "正常",
        0x0000_4000 => "低于正常",
        0x0000_0010 => "低",
        _ => "未知",
    }
}

/// 进程的句柄数与优先级类。
///
/// sysinfo 不提供这两个值，所以按 PID 再开一个只读句柄来查；
/// 进程已退出或权限不足时返回空。
fn process_handles_and_priority(pid: u32) -> (Option<u32>, Option<u32>) {
    // SAFETY: 句柄由 OpenProcess 返回，非空即有效，用完立即关闭。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return (None, None);
        }
        let mut handles = 0u32;
        let handle_count = (GetProcessHandleCount(handle, &mut handles) != 0).then_some(handles);
        let priority = match GetPriorityClass(handle) {
            0 => None,
            class => Some(class),
        };
        CloseHandle(handle);
        (handle_count, priority)
    }
}

fn process_brief(
    p: &sysinfo::Process,
    prev: &mut HashMap<u32, (u64, u64)>,
    elapsed: f64,
    logical_cores: usize,
) -> ProcessBrief {
    let usage = p.disk_usage();
    let (prev_read, prev_written) = prev
        .insert(
            p.pid().as_u32(),
            (usage.total_read_bytes, usage.total_written_bytes),
        )
        .unwrap_or((usage.total_read_bytes, usage.total_written_bytes));
    let elapsed = if elapsed > 0.0 { elapsed } else { 1.0 };
    let cores = logical_cores.max(1) as f32;
    let (handle_count, priority_class) = process_handles_and_priority(p.pid().as_u32());
    ProcessBrief {
        pid: p.pid().as_u32(),
        parent_pid: p.parent().map(|pid| pid.as_u32()),
        name: p.name().to_string_lossy().to_string(),
        exe: p.exe().map(|e| e.to_string_lossy().to_string()),
        cpu_percent: p.cpu_usage(),
        cpu_percent_total: (p.cpu_usage() / cores).clamp(0.0, 100.0),
        memory_bytes: p.memory(),
        virtual_memory_bytes: p.virtual_memory(),
        gpu_memory_bytes: p.gpu_memory(),
        gpu_usage_percent: p.gpu_usage(),
        status: format!("{:?}", p.status()),
        session_id: p.session_id().map(|s| s.as_u32()),
        start_time_unix: p.start_time(),
        run_time_seconds: p.run_time(),
        accumulated_cpu_time_ms: p.accumulated_cpu_time(),
        disk_read_bytes: usage.total_read_bytes,
        disk_written_bytes: usage.total_written_bytes,
        disk_read_bytes_per_sec: usage
            .total_read_bytes
            .saturating_sub(prev_read) as f64
            / elapsed,
        disk_write_bytes_per_sec: usage
            .total_written_bytes
            .saturating_sub(prev_written) as f64
            / elapsed,
        handle_count,
        priority: priority_class.map(|c| priority_name(c).to_string()),
        ..Default::default()
    }
}

/// 静态部分：用户、会话、服务、启动项、计划任务、电源、显示、音频、时区。
pub fn collect_static(wmi: &mut Wmi, users: &Users) -> UsageStatic {
    let mut info = UsageStatic {
        hostname: System::host_name().ok(),
        current_user: std::env::var("USERNAME").ok(),
        ..Default::default()
    };

    for u in users.iter() {
        info.users.push(LocalUser {
            name: u.name().to_string(),
            groups: u.groups().iter().map(|g| g.name().to_string()).collect(),
        });
    }

    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT UserName, Domain, Workgroup FROM Win32_ComputerSystem",
    ) {
        info.console_user = row_str(&row, "UserName");
        info.domain_or_workgroup = row_str(&row, "Domain").or_else(|| row_str(&row, "Workgroup"));
    }

    for row in wmi.rows(
        NS_CIMV2,
        "SELECT LogonId, LogonType, StartTime, AuthenticationPackage FROM Win32_LogonSession \
         WHERE LogonType = 2 OR LogonType = 10 OR LogonType = 11",
    ) {
        info.sessions.push(SessionInfo {
            logon_id: row_str(&row, "LogonId"),
            logon_type: row_u64(&row, "LogonType").map(|t| logon_type_name(t).to_string()),
            authentication_package: row_str(&row, "AuthenticationPackage"),
            start_time: row_datetime(&row, "StartTime")
                .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string()),
        });
    }

    // ---- 服务 ----
    let mut services = ServiceSummary::default();
    for row in wmi.rows(NS_CIMV2, "SELECT Name, State, StartMode FROM Win32_Service") {
        services.total += 1;
        match row_str(&row, "State").as_deref() {
            Some("Running") => {
                services.running += 1;
                if services.running_names.len() < 120 {
                    if let Some(n) = row_str(&row, "Name") {
                        services.running_names.push(n);
                    }
                }
            }
            Some("Stopped") => services.stopped += 1,
            _ => {}
        }
        match row_str(&row, "StartMode").as_deref() {
            Some("Auto") => services.auto_start += 1,
            Some("Manual") => services.manual_start += 1,
            Some("Disabled") => services.disabled += 1,
            _ => {}
        }
    }
    info.services = services;

    // ---- 启动项 ----
    for row in wmi.rows(
        NS_CIMV2,
        "SELECT Name, Command, Location, User FROM Win32_StartupCommand",
    ) {
        info.startup_items.push(StartupItem {
            name: row_str(&row, "Name"),
            command: row_str(&row, "Command"),
            location: row_str(&row, "Location"),
            user: row_str(&row, "User"),
        });
    }

    // ---- 计划任务（State: 1=已禁用 2=排队 3=就绪 4=运行中） ----
    let mut tasks = TaskSummary::default();
    for row in wmi.rows(
        NS_TASK,
        "SELECT TaskName, TaskPath, State FROM MSFT_ScheduledTask",
    ) {
        tasks.total += 1;
        let state = row_u64(&row, "State");
        if state == Some(1) {
            tasks.disabled += 1;
        } else {
            tasks.enabled += 1;
        }
        if state == Some(4) {
            tasks.running += 1;
        }
    }
    info.scheduled_tasks = tasks;

    // ---- 电源与电池 ----
    let mut power = PowerInfo::default();
    let mut sps: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { GetSystemPowerStatus(&mut sps) } != 0 {
        power.ac_line_status = Some(
            match sps.ACLineStatus {
                0 => "电池供电",
                1 => "交流供电",
                _ => "未知",
            }
            .to_string(),
        );
        power.battery_present = Some(sps.BatteryFlag & 128 == 0);
        if sps.BatteryLifePercent != 255 {
            power.battery_percent = Some(sps.BatteryLifePercent);
        }
        if sps.BatteryLifeTime != u32::MAX {
            power.battery_life_seconds = Some(sps.BatteryLifeTime);
        }
        if sps.BatteryFullLifeTime != u32::MAX {
            power.battery_full_life_seconds = Some(sps.BatteryFullLifeTime);
        }
        power.battery_flag = Some(sps.BatteryFlag);
    }
    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Name, BatteryStatus, Chemistry, DesignCapacity FROM Win32_Battery",
    ) {
        power.battery_name = row_str(&row, "Name");
        power.battery_status = row_u64(&row, "BatteryStatus").map(|s| match s {
            1 => "放电中".to_string(),
            2 => "充电中".to_string(),
            3 => "充满".to_string(),
            4 => "低电量".to_string(),
            5 => "严重低电量".to_string(),
            other => format!("状态 {other}"),
        });
        power.battery_chemistry = row_u64(&row, "Chemistry").map(|c| match c {
            1 => "其他".to_string(),
            2 => "未知".to_string(),
            3 => "铅酸".to_string(),
            4 => "镍镉".to_string(),
            5 => "镍氢".to_string(),
            6 => "锂离子".to_string(),
            7 => "锂聚合物".to_string(),
            other => format!("化学 {other}"),
        });
        power.design_capacity_mwh = row_u64(&row, "DesignCapacity");
    }
    info.power = power;

    // ---- 显示与音频 ----
    for row in wmi.rows(
        NS_CIMV2,
        "SELECT Name, VideoModeDescription, CurrentHorizontalResolution, \
         CurrentVerticalResolution, CurrentRefreshRate, Status FROM Win32_VideoController",
    ) {
        let w = row_u64(&row, "CurrentHorizontalResolution");
        let h = row_u64(&row, "CurrentVerticalResolution");
        info.displays.push(DisplayInfo {
            name: row_str(&row, "Name"),
            mode: row_str(&row, "VideoModeDescription"),
            resolution: match (w, h) {
                (Some(w), Some(h)) => Some(format!("{w}x{h}")),
                _ => None,
            },
            refresh_rate_hz: row_u64(&row, "CurrentRefreshRate"),
            status: row_str(&row, "Status"),
        });
    }
    for row in wmi.rows(NS_CIMV2, "SELECT Name FROM Win32_SoundDevice") {
        if let Some(n) = row_str(&row, "Name") {
            info.audio_devices.push(n);
        }
    }

    // ---- 时区与区域 ----
    const TZ: &str = r"SYSTEM\CurrentControlSet\Control\TimeZoneInformation";
    info.timezone = reg_str(HKLM, TZ, "TimeZoneKeyName");
    info.timezone_bias_minutes = reg_u32(HKLM, TZ, "ActiveTimeBias").map(|v| v as i32);
    info.locale = reg_str(HKCU, r"Control Panel\International", "LocaleName");
    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Locale, OSLanguage, CountryCode FROM Win32_OperatingSystem",
    ) {
        info.os_language = row_str(&row, "OSLanguage");
        info.country_code = row_str(&row, "CountryCode");
        if info.locale.is_none() {
            info.locale = row_str(&row, "Locale");
        }
    }

    info
}

/// 动态部分：进程计数与占用榜单。
pub fn collect_dynamic(
    sys: &System,
    top_n: usize,
    perf: &PerfCounters,
    prev: &mut HashMap<u32, (u64, u64)>,
    elapsed_secs: f64,
    logical_cores: usize,
) -> UsageDynamic {
    let mut info = UsageDynamic {
        process_count: sys.processes().len(),
        thread_count: perf.threads,
        system_calls_per_sec: perf.system_calls_per_sec,
        system_calls_total: perf.system_calls_total,
        ..Default::default()
    };
    if let Some(p) = perf.processes {
        info.process_count = p as usize;
    }

    // 已经退出的进程，速率基准也要清掉
    let alive: std::collections::HashSet<u32> =
        sys.processes().keys().map(|p| p.as_u32()).collect();
    prev.retain(|pid, _| alive.contains(pid));

    let mut all: Vec<ProcessBrief> = sys
        .processes()
        .values()
        .map(|p| process_brief(p, prev, elapsed_secs, logical_cores))
        .collect();

    all.sort_by(|a, b| {
        b.cpu_percent
            .partial_cmp(&a.cpu_percent)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    info.top_cpu_processes = all.iter().take(top_n).cloned().collect();

    all.sort_by(|a, b| b.memory_bytes.cmp(&a.memory_bytes));
    info.top_memory_processes = all.iter().take(top_n).cloned().collect();

    all.sort_by(|a, b| {
        let ra = a.disk_read_bytes_per_sec + a.disk_write_bytes_per_sec;
        let rb = b.disk_read_bytes_per_sec + b.disk_write_bytes_per_sec;
        rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal)
    });
    info.top_disk_processes = all.iter().take(top_n).cloned().collect();

    all.sort_by(|a, b| {
        let ga = a.gpu_usage_percent.unwrap_or(0.0);
        let gb = b.gpu_usage_percent.unwrap_or(0.0);
        gb.partial_cmp(&ga)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.gpu_memory_bytes
                    .unwrap_or(0)
                    .cmp(&a.gpu_memory_bytes.unwrap_or(0))
            })
    });
    info.top_gpu_processes = all.iter().take(top_n).cloned().collect();

    let mut gpu_procs: Vec<ProcessBrief> = all
        .iter()
        .filter(|p| {
            p.gpu_memory_bytes.unwrap_or(0) > 0 || p.gpu_usage_percent.unwrap_or(0.0) > 0.0
        })
        .cloned()
        .collect();
    gpu_procs.sort_by(|a, b| {
        b.gpu_memory_bytes
            .unwrap_or(0)
            .cmp(&a.gpu_memory_bytes.unwrap_or(0))
    });
    info.gpu_processes = gpu_procs;

    // 面板滚动列表用：按 CPU 降序的全部进程
    all.sort_by(|a, b| {
        b.cpu_percent
            .partial_cmp(&a.cpu_percent)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    info.all_processes = all;

    info
}

/// 把 GPU 列表中逐进程的专用显存占用回填到进程列表，并重建显存/GPU 榜单。
pub fn apply_gpu_memory(dynamic: &mut UsageDynamic, gpus: &crate::gpu::GpuList, top_n: usize) {
    let mut by_pid: HashMap<u32, u64> = HashMap::new();
    for dev in &gpus.devices {
        for p in &dev.processes {
            if let Some(bytes) = p.used_memory_bytes {
                if bytes > 0 {
                    let e = by_pid.entry(p.pid).or_insert(0);
                    if bytes > *e {
                        *e = bytes;
                    }
                }
            }
        }
    }
    if by_pid.is_empty() {
        return;
    }
    for p in &mut dynamic.all_processes {
        if let Some(&bytes) = by_pid.get(&p.pid) {
            p.gpu_memory_bytes = Some(p.gpu_memory_bytes.unwrap_or(0).max(bytes));
        }
    }
    // 重建与 GPU 相关的榜单（不动 all_processes 的 CPU 排序）
    let mut gpu_sorted: Vec<ProcessBrief> = dynamic.all_processes.clone();
    gpu_sorted.sort_by(|a, b| {
        let ga = a.gpu_usage_percent.unwrap_or(0.0);
        let gb = b.gpu_usage_percent.unwrap_or(0.0);
        gb.partial_cmp(&ga)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.gpu_memory_bytes
                    .unwrap_or(0)
                    .cmp(&a.gpu_memory_bytes.unwrap_or(0))
            })
    });
    dynamic.top_gpu_processes = gpu_sorted.iter().take(top_n).cloned().collect();
    let mut proc_mem: Vec<ProcessBrief> = dynamic
        .all_processes
        .iter()
        .filter(|p| {
            p.gpu_memory_bytes.unwrap_or(0) > 0 || p.gpu_usage_percent.unwrap_or(0.0) > 0.0
        })
        .cloned()
        .collect();
    proc_mem.sort_by(|a, b| {
        b.gpu_memory_bytes
            .unwrap_or(0)
            .cmp(&a.gpu_memory_bytes.unwrap_or(0))
    });
    dynamic.gpu_processes = proc_mem;
}

/// 快速枚举拥有 Established TCP 连接的 PID（IP Helper，不走 WMI）。
/// 面板用它替代每 10 秒一次、可能耗时数秒的 `MSFT_NetTCPConnection` 查询。
pub fn fast_tcp_pids() -> std::collections::HashSet<u32> {
    use std::ffi::c_void;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6TABLE_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
        TCP_TABLE_OWNER_PID_ALL,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    fn read_table(family: u32) -> Option<Vec<u8>> {
        unsafe {
            let mut size = 0u32;
            GetExtendedTcpTable(
                std::ptr::null_mut::<c_void>(),
                &mut size,
                0,
                family,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            );
            if size == 0 {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            let st = GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut c_void,
                &mut size,
                0,
                family,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            );
            (st == 0).then_some(buf)
        }
    }

    let mut pids = std::collections::HashSet::new();
    if let Some(buf) = read_table(AF_INET as u32) {
        unsafe {
            let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
            let rows = table.table.as_ptr();
            for i in 0..table.dwNumEntries as usize {
                let row = &*rows.add(i);
                if row.dwState == 5 {
                    pids.insert(row.dwOwningPid);
                }
            }
        }
    }
    if let Some(buf) = read_table(AF_INET6 as u32) {
        unsafe {
            let table = &*(buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID);
            let rows = table.table.as_ptr();
            for i in 0..table.dwNumEntries as usize {
                let row = &*rows.add(i);
                if row.dwState == 5 {
                    pids.insert(row.dwOwningPid);
                }
            }
        }
    }
    pids
}

/// 在有 TCP 连接的进程里按真实 TCP 速率排序。
///
/// `GetPerTcpConnectionEStats` 的 DataBytesIn/Out 给出每条连接的应用层累计字节，
/// 比拿进程的磁盘 I/O（其中包含管道、文件、设备读写）冒充网络准确得多。
/// UDP 没有逐进程字节计数，因此这里只覆盖 TCP。
pub fn fill_top_network(
    dynamic: &mut UsageDynamic,
    tcp_pids: &std::collections::HashSet<u32>,
    prev: &mut HashMap<u32, (u64, u64)>,
    elapsed_secs: f64,
    top_n: usize,
) {
    let elapsed = if elapsed_secs > 0.0 { elapsed_secs } else { 1.0 };
    let totals = tcp_process_totals();
    // 完全拿不到任何有效 TCP 计数：退回 I/O 近似，并在界面明确标注。
    let real_tcp = !totals.is_empty();
    dynamic.network_estimated = !real_tcp;

    // 只保留本轮仍然存在的 PID 基准。
    let alive: std::collections::HashSet<u32> =
        dynamic.all_processes.iter().map(|p| p.pid).collect();
    prev.retain(|pid, _| alive.contains(pid));

    for p in &mut dynamic.all_processes {
        let Some((rx, tx)) = totals.get(&p.pid).copied() else {
            continue;
        };
        // 第一次见到该 PID 只建立基线，不能把连接建立以来的累计字节当成 1 秒速率。
        // ROD 的 DataBytesIn/Out 是连接生命周期累计值，跨快照直接求差。
        let (rx_delta, tx_delta, valid) = match prev.get(&p.pid).copied() {
            Some((old_rx, old_tx)) if rx >= old_rx && tx >= old_tx => (
                rx - old_rx,
                tx - old_tx,
                true,
            ),
            // 连接重建导致计数回落：丢弃这一轮，等下一轮重新建立基线。
            Some(_) => (0, 0, false),
            None => (0, 0, false),
        };
        // 单进程 TCP 速率上限 8 GB/s；超过几乎必然是连接表与 PID 错位或计数器复位。
        const MAX_PROC_TCP_BPS: f64 = 8.0 * 1024.0 * 1024.0 * 1024.0;
        let rx_rate = rx_delta as f64 / elapsed;
        let tx_rate = tx_delta as f64 / elapsed;
        if valid && rx_rate <= MAX_PROC_TCP_BPS && tx_rate <= MAX_PROC_TCP_BPS {
            p.net_rx_delta = rx_delta;
            p.net_tx_delta = tx_delta;
            p.net_rx_bytes_per_sec = rx_rate;
            p.net_tx_bytes_per_sec = tx_rate;
        }
    }

    let mut list: Vec<ProcessBrief> = dynamic
        .all_processes
        .iter()
        .filter(|p| tcp_pids.contains(&p.pid))
        .cloned()
        .collect();
    list.sort_by(|a, b| {
        let (ra, rb) = if real_tcp {
            (
                a.net_rx_bytes_per_sec + a.net_tx_bytes_per_sec,
                b.net_rx_bytes_per_sec + b.net_tx_bytes_per_sec,
            )
        } else {
            (0.0, 0.0)
        };
        rb.partial_cmp(&ra)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let ia = a.disk_read_bytes_per_sec + a.disk_write_bytes_per_sec;
                let ib = b.disk_read_bytes_per_sec + b.disk_write_bytes_per_sec;
                ib.partial_cmp(&ia).unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    list.truncate(top_n);
    dynamic.top_network_processes = list;

    // 保存累计值供下一轮求差。已退出的 PID 由上面的 retain 清理。
    // 计数回落的 PID 也要更新基线，下一轮才能恢复正常差分。
    for (pid, value) in totals {
        prev.insert(pid, value);
    }
}

/// 枚举 IPv4/IPv6 TCP 连接并读取 Data 统计，按 PID 汇总累计字节
/// `(DataBytesIn, DataBytesOut)`。调用方跨快照求差得到真实速率。
fn tcp_process_totals() -> HashMap<u32, (u64, u64)> {
    use std::ffi::c_void;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, GetPerTcp6ConnectionEStats, GetPerTcpConnectionEStats,
        MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_LH,
        MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, SetPerTcp6ConnectionEStats,
        SetPerTcpConnectionEStats, TCP_ESTATS_DATA_ROD_v0, TCP_ESTATS_DATA_RW_v0,
        TcpConnectionEstatsData,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    fn table(family: u32, class: i32) -> Option<Vec<u8>> {
        unsafe {
            let mut size = 0u32;
            GetExtendedTcpTable(
                std::ptr::null_mut::<c_void>(),
                &mut size,
                0,
                family,
                class,
                0,
            );
            if size == 0 {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            let st = GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut c_void,
                &mut size,
                0,
                family,
                class,
                0,
            );
            if st != 0 {
                return None;
            }
            Some(buf)
        }
    }

    fn estats_v4(row: &MIB_TCPROW_OWNER_PID) -> Option<(u64, u64)> {
        unsafe {
            // OWNER_PID 表在末尾多一个 PID 字段，前五元组与 MIB_TCPROW_LH 一致；
            // 这里显式复制，避免依赖结构体布局猜测。
            let mut lh = MIB_TCPROW_LH::default();
            lh.Anonymous.dwState = row.dwState;
            lh.dwLocalAddr = row.dwLocalAddr;
            lh.dwLocalPort = row.dwLocalPort;
            lh.dwRemoteAddr = row.dwRemoteAddr;
            lh.dwRemotePort = row.dwRemotePort;
            // 扩展统计默认可能未开启；先幂等地打开 Data 收集。
            let rw = TCP_ESTATS_DATA_RW_v0 { EnableCollection: 1 };
            let _ = SetPerTcpConnectionEStats(
                &lh,
                TcpConnectionEstatsData,
                &rw as *const _ as *const u8,
                0,
                std::mem::size_of::<TCP_ESTATS_DATA_RW_v0>() as u32,
                0,
            );
            let mut rod = TCP_ESTATS_DATA_ROD_v0::default();
            // rodversion = 0 表示使用结构的最高版本；传 0 比显式版本号更稳妥。
            let st = GetPerTcpConnectionEStats(
                &lh,
                TcpConnectionEstatsData,
                std::ptr::null_mut(),
                0,
                0,
                std::ptr::null_mut(),
                0,
                0,
                &mut rod as *mut _ as *mut u8,
                0,
                std::mem::size_of::<TCP_ESTATS_DATA_ROD_v0>() as u32,
            );
            // 未开启收集时调用可能返回成功但不写入 ROD（保持 0xCC 等填充），
            // 用明显不可能的巨大值识别这种未初始化数据。
            const MAX_TCP_BYTES: u64 = u64::MAX / 4;
            if st == 0 && rod.DataBytesIn < MAX_TCP_BYTES && rod.DataBytesOut < MAX_TCP_BYTES {
                Some((rod.DataBytesIn, rod.DataBytesOut))
            } else {
                None
            }
        }
    }

    fn estats_v6(row: &MIB_TCP6ROW_OWNER_PID) -> Option<(u64, u64)> {
        use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCP6ROW;
        use windows_sys::Win32::Networking::WinSock::IN6_ADDR;
        unsafe {
            // 注意：MIB_TCP6ROW_OWNER_PID 的 State 在末尾，和 MIB_TCP6ROW 布局不同，
            // 必须逐字段构造。
            let mut lh = MIB_TCP6ROW::default();
            lh.State = row.dwState as _;
            lh.LocalAddr = IN6_ADDR {
                u: windows_sys::Win32::Networking::WinSock::IN6_ADDR_0 {
                    Byte: row.ucLocalAddr,
                },
            };
            lh.dwLocalScopeId = row.dwLocalScopeId;
            lh.dwLocalPort = row.dwLocalPort;
            lh.RemoteAddr = IN6_ADDR {
                u: windows_sys::Win32::Networking::WinSock::IN6_ADDR_0 {
                    Byte: row.ucRemoteAddr,
                },
            };
            lh.dwRemoteScopeId = row.dwRemoteScopeId;
            lh.dwRemotePort = row.dwRemotePort;
            let rw = TCP_ESTATS_DATA_RW_v0 { EnableCollection: 1 };
            let _ = SetPerTcp6ConnectionEStats(
                &lh,
                TcpConnectionEstatsData,
                &rw as *const _ as *const u8,
                0,
                std::mem::size_of::<TCP_ESTATS_DATA_RW_v0>() as u32,
                0,
            );
            let mut rod = TCP_ESTATS_DATA_ROD_v0::default();
            let st = GetPerTcp6ConnectionEStats(
                &lh,
                TcpConnectionEstatsData,
                std::ptr::null_mut(),
                0,
                0,
                std::ptr::null_mut(),
                0,
                0,
                &mut rod as *mut _ as *mut u8,
                0,
                std::mem::size_of::<TCP_ESTATS_DATA_ROD_v0>() as u32,
            );
            const MAX_TCP_BYTES: u64 = u64::MAX / 4;
            if st == 0 && rod.DataBytesIn < MAX_TCP_BYTES && rod.DataBytesOut < MAX_TCP_BYTES {
                Some((rod.DataBytesIn, rod.DataBytesOut))
            } else {
                None
            }
        }
    }

    let mut totals: HashMap<u32, (u64, u64)> = HashMap::new();
    let mut accumulate = |pid: u32, io: Option<(u64, u64)>| {
        if let Some((rx, tx)) = io {
            let e = totals.entry(pid).or_insert((0, 0));
            e.0 = e.0.saturating_add(rx);
            e.1 = e.1.saturating_add(tx);
        }
    };

    if let Some(buf) = table(
        AF_INET as u32,
        windows_sys::Win32::NetworkManagement::IpHelper::TCP_TABLE_OWNER_PID_ALL,
    ) {
        unsafe {
            let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
            let rows = table.table.as_ptr();
            for i in 0..table.dwNumEntries as usize {
                let row = &*rows.add(i);
                // 只有已建立连接才有 Data 统计；LISTEN / TIME_WAIT 等必然失败。
                if row.dwState != 5 {
                    continue;
                }
                accumulate(row.dwOwningPid, estats_v4(row));
            }
        }
    }
    if let Some(buf) = table(
        AF_INET6 as u32,
        windows_sys::Win32::NetworkManagement::IpHelper::TCP_TABLE_OWNER_PID_ALL,
    ) {
        unsafe {
            let table = &*(buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID);
            let rows = table.table.as_ptr();
            for i in 0..table.dwNumEntries as usize {
                let row = &*rows.add(i);
                if row.dwState != 5 {
                    continue;
                }
                accumulate(row.dwOwningPid, estats_v6(row));
            }
        }
    }

    totals
}
