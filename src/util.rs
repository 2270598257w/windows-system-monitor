//! 通用工具：WMI 查询封装、注册表读取、WMI 时间解析、数值格式化。

use std::collections::HashMap;

use chrono::{DateTime, FixedOffset, Local, NaiveDate, TimeZone};
use winreg::RegKey;
pub use winreg::{HKCU, HKLM};
use wmi::{Variant, WMIConnection};

/// 一行 WMI 查询结果：属性名 -> 值。
pub type WmiRow = HashMap<String, Variant>;

pub const NS_CIMV2: &str = "ROOT\\CIMV2";
pub const NS_WMI: &str = "ROOT\\WMI";
pub const NS_STORAGE: &str = "ROOT\\Microsoft\\Windows\\Storage";
pub const NS_STDCIMV2: &str = "ROOT\\StandardCimv2";
pub const NS_TPM: &str = "ROOT\\CIMV2\\Security\\MicrosoftTpm";
pub const NS_TASK: &str = "ROOT\\Microsoft\\Windows\\TaskScheduler";
pub const NS_LHM: &str = "ROOT\\LibreHardwareMonitor";
pub const NS_OHM: &str = "ROOT\\OpenHardwareMonitor";

/// WMI 连接池：按命名空间惰性建立连接，失败的命名空间只告警一次。
pub struct Wmi {
    conns: HashMap<&'static str, Option<WMIConnection>>,
    pub warnings: Vec<String>,
    /// 故障注入：所有命名空间都按“不可用”处理，仅用于兼容性验证。
    pub disabled: bool,
}

impl Default for Wmi {
    fn default() -> Self {
        Self::new()
    }
}

impl Wmi {
    pub fn new() -> Self {
        Self {
            conns: HashMap::new(),
            warnings: Vec::new(),
            disabled: std::env::var_os("SYSMON_TEST_NO_WMI").is_some(),
        }
    }

    fn ensure(&mut self, ns: &'static str) {
        if self.disabled {
            return;
        }
        if self.conns.contains_key(ns) {
            return;
        }
        let conn = match WMIConnection::with_namespace_path(ns) {
            Ok(c) => Some(c),
            Err(e) => {
                self.warnings.push(format!("WMI 命名空间 {ns} 不可用: {e}"));
                None
            }
        };
        self.conns.insert(ns, conn);
    }

    /// 执行查询；任何失败都只记一条告警并返回空结果，保证采集整体不中断。
    pub fn rows(&mut self, ns: &'static str, sql: &str) -> Vec<WmiRow> {
        self.ensure(ns);
        let Some(conn) = self.conns.get(ns).and_then(|c| c.as_ref()) else {
            if !self.disabled {
                self.warnings.push(format!("WMI 命名空间 {ns} 不可用"));
            }
            return Vec::new();
        };
        match conn.raw_query::<WmiRow>(sql) {
            Ok(v) => v,
            Err(e) => {
                self.warnings.push(format!("WMI 查询失败 [{ns}] {sql}: {e}"));
                Vec::new()
            }
        }
    }

    /// 取第一行结果。
    pub fn row(&mut self, ns: &'static str, sql: &str) -> Option<WmiRow> {
        self.rows(ns, sql).into_iter().next()
    }

    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }
}

fn find<'a>(row: &'a WmiRow, key: &str) -> Option<&'a Variant> {
    if let Some(v) = row.get(key) {
        return Some(v);
    }
    row.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// Variant -> 可读字符串（空值与空串返回 None）。
pub fn v_string(v: &Variant) -> Option<String> {
    match v {
        Variant::Empty | Variant::Null | Variant::Unknown(_) | Variant::Object(_) => None,
        Variant::String(s) => {
            let t = s.trim();
            if t.is_empty() { None } else { Some(t.to_string()) }
        }
        Variant::Bool(b) => Some(b.to_string()),
        Variant::I1(x) => Some(x.to_string()),
        Variant::I2(x) => Some(x.to_string()),
        Variant::I4(x) => Some(x.to_string()),
        Variant::I8(x) => Some(x.to_string()),
        Variant::UI1(x) => Some(x.to_string()),
        Variant::UI2(x) => Some(x.to_string()),
        Variant::UI4(x) => Some(x.to_string()),
        Variant::UI8(x) => Some(x.to_string()),
        Variant::R4(x) => Some(format!("{x}")),
        Variant::R8(x) => Some(format!("{x}")),
        Variant::Array(items) => {
            let joined: Vec<String> = items.iter().filter_map(v_string).collect();
            if joined.is_empty() { None } else { Some(joined.join(", ")) }
        }
    }
}

/// Variant -> f64（字符串数字也接受）。
pub fn v_f64(v: &Variant) -> Option<f64> {
    match v {
        Variant::I1(x) => Some(*x as f64),
        Variant::I2(x) => Some(*x as f64),
        Variant::I4(x) => Some(*x as f64),
        Variant::I8(x) => Some(*x as f64),
        Variant::UI1(x) => Some(*x as f64),
        Variant::UI2(x) => Some(*x as f64),
        Variant::UI4(x) => Some(*x as f64),
        Variant::UI8(x) => Some(*x as f64),
        Variant::R4(x) => Some(*x as f64),
        Variant::R8(x) => Some(*x),
        Variant::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Variant::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

pub fn v_u64(v: &Variant) -> Option<u64> {
    match v {
        Variant::UI8(x) => Some(*x),
        Variant::I8(x) if *x >= 0 => Some(*x as u64),
        Variant::UI4(x) => Some(*x as u64),
        Variant::UI2(x) => Some(*x as u64),
        Variant::UI1(x) => Some(*x as u64),
        Variant::I4(x) if *x >= 0 => Some(*x as u64),
        Variant::I2(x) if *x >= 0 => Some(*x as u64),
        Variant::I1(x) if *x >= 0 => Some(*x as u64),
        Variant::String(s) => s.trim().parse::<u64>().ok(),
        other => v_f64(other).map(|f| if f < 0.0 { 0 } else { f as u64 }),
    }
}

pub fn v_bool(v: &Variant) -> Option<bool> {
    match v {
        Variant::Bool(b) => Some(*b),
        Variant::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        other => v_u64(other).map(|n| n != 0),
    }
}

pub fn row_str(row: &WmiRow, key: &str) -> Option<String> {
    find(row, key).and_then(v_string)
}

pub fn row_u64(row: &WmiRow, key: &str) -> Option<u64> {
    find(row, key).and_then(v_u64)
}

pub fn row_f64(row: &WmiRow, key: &str) -> Option<f64> {
    find(row, key).and_then(v_f64)
}

pub fn row_bool(row: &WmiRow, key: &str) -> Option<bool> {
    find(row, key).and_then(v_bool)
}

pub fn row_list(row: &WmiRow, key: &str) -> Vec<String> {
    match find(row, key) {
        Some(Variant::Array(items)) => items.iter().filter_map(v_string).collect(),
        Some(other) => v_string(other).into_iter().collect(),
        None => Vec::new(),
    }
}

/// 读取字节数组属性（如 SMART 的 VendorSpecific）。
pub fn row_bytes(row: &WmiRow, key: &str) -> Vec<u8> {
    match find(row, key) {
        Some(Variant::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                Variant::UI1(b) => Some(*b),
                other => v_u64(other).map(|n| n as u8),
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub fn row_datetime(row: &WmiRow, key: &str) -> Option<DateTime<Local>> {
    row_str(row, key).and_then(|s| parse_wmi_datetime(&s))
}

/// 解析 WMI DMTF 时间：`20261212080224.000000+480`。
pub fn parse_wmi_datetime(s: &str) -> Option<DateTime<Local>> {
    let s = s.trim();
    if s.len() < 14 {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<u32> { s.get(range)?.parse::<u32>().ok() };
    let year = num(0..4)? as i32;
    let month = num(4..6)?;
    let day = num(6..8)?;
    let hour = num(8..10)?;
    let minute = num(10..12)?;
    let second = num(12..14)?;
    let naive = NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, second)?;

    // 偏移部分形如 +480 / -300（分钟）
    let offset_minutes: i32 = if s.len() >= 25 {
        s.get(21..25).and_then(|o| o.parse::<i32>().ok()).unwrap_or(0)
    } else {
        0
    };
    let offset = FixedOffset::east_opt(offset_minutes * 60)?;
    Some(offset.from_local_datetime(&naive).single()?.with_timezone(&Local))
}

/// 解析注册表中的 Unix 秒时间戳。
pub fn unix_to_local(secs: u64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(secs as i64, 0).single()
}

/// 当前进程是否以管理员（提升）权限运行。
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation: TOKEN_ELEVATION = std::mem::zeroed();
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut TOKEN_ELEVATION as *mut std::ffi::c_void,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// 当前进程是否以 `NT AUTHORITY\SYSTEM` 身份运行（不只是“已提升的管理员”）。
pub fn is_system() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, IsWellKnownSid, TOKEN_QUERY, TOKEN_USER, TokenUser,
        WinLocalSystemSid,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut needed = 0u32;
        let _ = GetTokenInformation(
            token,
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
        if needed == 0 {
            CloseHandle(token);
            return false;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return false;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        IsWellKnownSid(user.User.Sid, WinLocalSystemSid) != 0
    }
}

/// 进程的可执行路径与完整 100ns 创建时间。
pub struct ProcessIdentity {
    pub path: String,
    pub creation_100ns: u64,
}

/// 一次打开句柄同时读取路径和创建时间，避免扫描时重复 OpenProcess。
pub fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };

    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let times_ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let path_ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if times_ok == 0 || path_ok == 0 || len == 0 {
            return None;
        }
        let creation_100ns = ((creation.dwHighDateTime as u64) << 32)
            | creation.dwLowDateTime as u64;
        if creation_100ns == 0 {
            return None;
        }
        Some(ProcessIdentity {
            path: String::from_utf16_lossy(&buf[..len as usize]),
            creation_100ns,
        })
    }
}

/// 用 `QueryFullProcessImageNameW` 补取进程完整路径。
/// sysinfo 在只能拿到有限句柄时可能返回 None；这个 API 不需要 VM_READ，
/// 普通权限也能读取大多数同会话进程，失败则保持 None，由清理逻辑降级为需确认。
pub fn process_image_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// 掩码显示产品密钥（只保留末 5 位）。
pub fn mask_key(key: &str) -> String {
    let k = key.trim();
    if k.len() <= 5 {
        return "*****".to_string();
    }
    format!("{}{}", "*".repeat(k.len() - 5), &k[k.len() - 5..])
}

/// 生成 WMI DMTF 时间字符串（用于 WQL 的 TimeGenerated 比较）。
pub fn wmi_datetime_string(dt: DateTime<Local>) -> String {
    let offset_minutes = dt.offset().local_minus_utc() / 60;
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    format!(
        "{}.000000{}{:03}",
        dt.format("%Y%m%d%H%M%S"),
        sign,
        offset_minutes.abs()
    )
}

pub fn reg_str(hive: &RegKey, subkey: &str, name: &str) -> Option<String> {
    let key = hive.open_subkey(subkey).ok()?;
    let v: String = key.get_value(name).ok()?;
    let t = v.trim();
    if t.is_empty() { None } else { Some(t.to_string()) }
}

pub fn reg_u32(hive: &RegKey, subkey: &str, name: &str) -> Option<u32> {
    let key = hive.open_subkey(subkey).ok()?;
    key.get_value::<u32, _>(name).ok()
}

pub fn reg_u64(hive: &RegKey, subkey: &str, name: &str) -> Option<u64> {
    let key = hive.open_subkey(subkey).ok()?;
    if let Ok(v) = key.get_value::<u64, _>(name) {
        return Some(v);
    }
    key.get_value::<u32, _>(name).ok().map(|v| v as u64)
}

pub fn reg_strings(hive: &RegKey, subkey: &str, name: &str) -> Option<Vec<String>> {
    let key = hive.open_subkey(subkey).ok()?;
    key.get_value::<Vec<String>, _>(name).ok()
}

// ---------- 格式化 ----------

pub fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{v:.2} {}", UNITS[i])
    }
}

pub fn fmt_rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", fmt_bytes(bytes_per_sec as u64))
}

pub fn fmt_percent(v: f64) -> String {
    format!("{v:.1}%")
}

pub fn fmt_duration(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    let seconds = secs % 60;
    let mut out = String::new();
    if days > 0 {
        out.push_str(&format!("{days}天 "));
    }
    if days > 0 || hours > 0 {
        out.push_str(&format!("{hours}小时 "));
    }
    if days > 0 || hours > 0 || minutes > 0 {
        out.push_str(&format!("{minutes}分 "));
    }
    out.push_str(&format!("{seconds}秒"));
    out
}

/// 字节/秒 -> 位/秒。
pub fn bps_to_mbps(bps: f64) -> f64 {
    bps * 8.0 / 1_000_000.0
}
