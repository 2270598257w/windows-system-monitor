//! 开机信息：启动时间、运行时长、启动设备、固件类型、快速启动/休眠、自动登录、开关机事件。

use serde::Serialize;
use sysinfo::System;
use windows_sys::Win32::System::SystemInformation::{
    FIRMWARE_TYPE, FirmwareTypeBios, FirmwareTypeUefi, GetFirmwareType, GetTickCount64,
};

use crate::util::{
    HKLM, NS_CIMV2, Wmi, fmt_duration, parse_wmi_datetime, reg_str, reg_u32, row_datetime, row_str,
};

#[derive(Debug, Clone, Default, Serialize)]
pub struct PowerEvent {
    pub time: Option<String>,
    pub event_code: Option<String>,
    pub source: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BootInfo {
    pub boot_time: Option<String>,
    pub boot_time_unix: Option<u64>,
    pub uptime_seconds: u64,
    pub uptime_human: String,
    pub tick_count_ms: u64,
    pub firmware_type: Option<String>,
    pub boot_device: Option<String>,
    pub system_device: Option<String>,
    pub system_drive: Option<String>,
    pub windows_directory: Option<String>,
    pub system_directory: Option<String>,
    pub boot_partition: Option<String>,
    pub startup_state: Option<String>,
    pub system_startup_options: Option<String>,
    pub fast_startup_enabled: Option<bool>,
    pub hibernation_enabled: Option<bool>,
    pub auto_admin_logon: Option<bool>,
    pub auto_logon_user: Option<String>,
    pub auto_logon_domain: Option<String>,
    pub password_less_device_mode: Option<u64>,
    pub last_power_events: Vec<PowerEvent>,
}

fn firmware_type() -> Option<String> {
    let mut ft: FIRMWARE_TYPE = 0;
    let ok = unsafe { GetFirmwareType(&mut ft) };
    if ok == 0 {
        return None;
    }
    if ft == FirmwareTypeUefi {
        Some("UEFI".to_string())
    } else if ft == FirmwareTypeBios {
        Some("传统 BIOS".to_string())
    } else {
        Some(format!("未知 ({ft})"))
    }
}

pub fn collect(wmi: &mut Wmi, fast: bool, base: Option<&BootInfo>) -> BootInfo {
    let mut info = BootInfo::default();

    info.boot_time_unix = System::boot_time().ok();
    info.boot_time = info
        .boot_time_unix
        .and_then(crate::util::unix_to_local)
        .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string());
    info.uptime_seconds = System::uptime().unwrap_or(0);
    info.uptime_human = fmt_duration(info.uptime_seconds);
    info.tick_count_ms = unsafe { GetTickCount64() };

    // 快速刷新：固件类型、启动设备、注册表开关等慢信息复用上一次完整采集
    if fast {
        if let Some(b) = base {
            info.boot_time = b.boot_time.clone().or(info.boot_time);
            info.firmware_type = b.firmware_type.clone();
            info.boot_device = b.boot_device.clone();
            info.system_device = b.system_device.clone();
            info.system_drive = b.system_drive.clone();
            info.windows_directory = b.windows_directory.clone();
            info.system_directory = b.system_directory.clone();
            info.boot_partition = b.boot_partition.clone();
            info.startup_state = b.startup_state.clone();
            info.system_startup_options = b.system_startup_options.clone();
            info.fast_startup_enabled = b.fast_startup_enabled;
            info.hibernation_enabled = b.hibernation_enabled;
            info.auto_admin_logon = b.auto_admin_logon;
            info.auto_logon_user = b.auto_logon_user.clone();
            info.auto_logon_domain = b.auto_logon_domain.clone();
            info.password_less_device_mode = b.password_less_device_mode;
        }
        return info;
    }

    info.firmware_type = firmware_type();

    if let Some(row) = wmi.row(NS_CIMV2, "SELECT * FROM Win32_OperatingSystem") {
        if let Some(d) = row_datetime(&row, "LastBootUpTime") {
            info.boot_time = Some(d.format("%Y-%m-%d %H:%M:%S").to_string());
        }
        info.boot_device = row_str(&row, "BootDevice");
        info.system_device = row_str(&row, "SystemDevice");
        info.system_drive = row_str(&row, "SystemDrive");
        info.windows_directory = row_str(&row, "WindowsDirectory");
        info.system_directory = row_str(&row, "SystemDirectory");
    }

    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT BootupState, SystemStartupOptions FROM Win32_ComputerSystem",
    ) {
        info.startup_state = row_str(&row, "BootupState");
        info.system_startup_options = row_str(&row, "SystemStartupOptions");
    }

    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Name, DeviceID, Size, Type FROM Win32_DiskPartition WHERE BootPartition = True",
    ) {
        info.boot_partition = Some(format!(
            "{} ({})",
            row_str(&row, "Name").unwrap_or_else(|| "未知".to_string()),
            row_str(&row, "DeviceID").unwrap_or_default()
        ));
    }

    const POWER: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Power";
    info.fast_startup_enabled = reg_u32(HKLM, POWER, "HiberbootEnabled").map(|v| v != 0);
    info.hibernation_enabled = reg_u32(
        HKLM,
        r"SYSTEM\CurrentControlSet\Control\Power",
        "HibernateEnabled",
    )
    .map(|v| v != 0);

    const WINLOGON: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon";
    info.auto_admin_logon = reg_str(HKLM, WINLOGON, "AutoAdminLogon").map(|v| v == "1");
    info.auto_logon_user = reg_str(HKLM, WINLOGON, "DefaultUserName");
    info.auto_logon_domain = reg_str(HKLM, WINLOGON, "DefaultDomainName");

    info.password_less_device_mode = reg_u32(
        HKLM,
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\PasswordLess\Device",
        "DevicePasswordLessBuildVersion",
    )
    .map(|v| v as u64);

    info
}

/// 开关机事件（系统日志，最近 7 天）。变化缓慢，单独采集以便缓存。
pub fn collect_power_events(wmi: &mut Wmi) -> Vec<PowerEvent> {
    let cutoff = chrono::Local::now() - chrono::Duration::days(7);
    let cutoff_s = crate::util::wmi_datetime_string(cutoff);
    let sql = format!(
        "SELECT TimeGenerated, EventCode, SourceName, Message FROM Win32_NTLogEvent \
         WHERE LogFile = 'System' AND TimeGenerated > '{cutoff_s}' \
         AND (EventCode = '1074' OR EventCode = '6008' OR EventCode = '41' \
         OR EventCode = '6005' OR EventCode = '6006' OR EventCode = '12')"
    );
    let mut events: Vec<(String, PowerEvent)> = Vec::new();
    for row in wmi.rows(NS_CIMV2, &sql) {
        let raw_time = row_str(&row, "TimeGenerated").unwrap_or_default();
        let event = PowerEvent {
            time: parse_wmi_datetime(&raw_time)
                .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string()),
            event_code: row_str(&row, "EventCode"),
            source: row_str(&row, "SourceName"),
            message: row_str(&row, "Message").map(|m| {
                let one_line = m.replace(['\r', '\n'], " ");
                let trimmed: String = one_line.chars().take(200).collect();
                trimmed.trim().to_string()
            }),
        };
        events.push((raw_time, event));
    }
    events.sort_by(|a, b| b.0.cmp(&a.0));
    events.into_iter().take(12).map(|(_, e)| e).collect()
}
