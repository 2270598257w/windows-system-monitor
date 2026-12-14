//! 可选的 LibreHardwareMonitor 接入。
//!
//! 不静默下载、不静默安装驱动：只有用户在配置里显式给出 exe 路径，或把
//! LibreHardwareMonitor.exe 放到面板同目录，才会在验证数字签名后启动。
//! 启动失败、被杀软拦截或 WMI 命名空间不可用都只影响额外传感器。

use std::path::{Path, PathBuf};

use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WinVerifyTrust, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};

pub fn candidate(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = configured.filter(|s| !s.trim().is_empty()) {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    let local = std::env::current_exe()
        .ok()?
        .parent()?
        .join("LibreHardwareMonitor.exe");
    local.is_file().then_some(local)
}

/// 验证 Authenticode 签名与证书链是否受信任。
pub fn verify_signature(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut file = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: wide.as_ptr(),
            ..Default::default()
        };
        let mut data = WINTRUST_DATA {
            cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
            dwStateAction: WTD_STATEACTION_VERIFY,
            ..Default::default()
        };
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let status = WinVerifyTrust(
            std::ptr::null_mut(),
            &mut action,
            &mut data as *mut _ as *mut _,
        );
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        let _ = WinVerifyTrust(
            std::ptr::null_mut(),
            &mut action,
            &mut data as *mut _ as *mut _,
        );
        status == 0
    }
}

/// 只允许从受管理员/SYSTEM 保护的程序目录启动可选传感器程序。
/// 否则普通用户可替换配置指向的 exe，借 SYSTEM 面板执行任意代码。
pub fn is_protected_program_path(path: &Path) -> bool {
    let Ok(abs) = path.canonicalize() else {
        return false;
    };
    // canonicalize 在 Windows 常返回 `\\?\C:\...`，必须去掉 verbatim 前缀再比较。
    let text = abs.to_string_lossy();
    let normalized = text.trim_start_matches(r"\\?\");
    let abs = Path::new(normalized);
    ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .any(|base| abs.starts_with(base))
}

/// 启动 LHM（最小化）。返回是否成功发起；不等待传感器就绪。
pub fn launch(path: &Path) -> Result<(), String> {
    if !is_protected_program_path(path) {
        return Err(
            "为防止高权限加载用户可写程序，LibreHardwareMonitor 必须安装在 Program Files 等受保护目录"
                .into(),
        );
    }
    if !verify_signature(path) {
        return Err("LibreHardwareMonitor 数字签名不受信任，已拒绝启动".into());
    }
    let status = std::process::Command::new(path)
        .arg("--minimize")
        .spawn()
        .map_err(|e| format!("启动 LibreHardwareMonitor 失败: {e}"))?;
    // spawn 成功后不持有子进程句柄；LHM 是独立的用户可见应用。
    drop(status);
    Ok(())
}
