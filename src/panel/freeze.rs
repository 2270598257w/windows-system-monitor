//! 进程冻结：用 ntdll 的 NtSuspendProcess / NtResumeProcess 挂起或恢复进程。
//!
//! 只有面板进程（含字幕）能发起解冻：被冻结的进程完全得不到调度，
//! 包括安全软件在内都无法自行恢复。系统关键进程（csrss、lsass、dwm 等）
//! 和面板自身会被排除，避免把系统或解冻界面一起冻死。

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_SUSPEND_RESUME,
};

use super::power::wide_nul;

/// 已被面板冻结的 PID。
static FROZEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
/// 是否处于"整台电脑冻结"状态。
static GLOBAL_FROZEN: AtomicBool = AtomicBool::new(false);

type NtProcFn = unsafe extern "system" fn(HANDLE) -> i32;

/// 系统关键进程与面板自身：整机冻结时跳过这些，否则系统或解冻按钮会一起失效。
const PROTECTED: &[&str] = &[
    "system",
    "registry",
    "memory compression",
    "secure system",
    "system idle process",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "winlogon.exe",
    "dwm.exe",
    "fontdrvhost.exe",
    "sysmon-panel.exe",
];

pub fn protected_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    PROTECTED.contains(&lower.as_str())
}

unsafe fn load_nt(name: &str) -> Option<NtProcFn> {
    let dll = wide_nul("ntdll.dll");
    let ntdll = GetModuleHandleW(dll.as_ptr());
    if ntdll.is_null() {
        return None;
    }
    // GetProcAddress 的参数是 ANSI 字符串，不能用宽字符。
    let sym = format!("{name}\0");
    let p = GetProcAddress(ntdll, sym.as_ptr())?;
    Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtProcFn>(p))
}

fn suspend_one(pid: u32) -> Result<(), String> {
    unsafe {
        let f = load_nt("NtSuspendProcess").ok_or_else(|| "NtSuspendProcess 不可用".to_string())?;
        let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
        if h.is_null() {
            return Err(format!("OpenProcess 失败 {}", GetLastError()));
        }
        let st = f(h);
        CloseHandle(h);
        if st < 0 {
            Err(format!("NTSTATUS 0x{:08X}", st as u32))
        } else {
            Ok(())
        }
    }
}

/// `Ok(())` 已恢复；`Err((gone, Msg))`：gone=true 表示进程已不存在，直接清理记录。
fn resume_one(pid: u32) -> Result<(), (bool, String)> {
    unsafe {
        let f = load_nt("NtResumeProcess")
            .ok_or_else(|| (false, "NtResumeProcess 不可用".to_string()))?;
        let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
        if h.is_null() {
            let e = GetLastError();
            // ERROR_INVALID_PARAMETER(87)：进程已经退出，不用再恢复。
            return Err((e == 87, format!("OpenProcess 失败 {e}")));
        }
        let st = f(h);
        CloseHandle(h);
        if st < 0 {
            Err((false, format!("NTSTATUS 0x{:08X}", st as u32)))
        } else {
            Ok(())
        }
    }
}

pub fn is_frozen(pid: u32) -> bool {
    FROZEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&pid)
}

/// 这些 PID 是否已经全部被冻结（用于按钮显示"解冻"还是"冻结"）。
pub fn all_frozen(pids: &[u32]) -> bool {
    if pids.is_empty() {
        return false;
    }
    let st = FROZEN.lock().unwrap_or_else(|e| e.into_inner());
    pids.iter().all(|p| st.contains(p))
}

pub fn global_frozen() -> bool {
    GLOBAL_FROZEN.load(Ordering::SeqCst)
}

/// 冻结一组进程，返回（成功数，失败摘要）。
pub fn freeze_pids(pids: &[u32]) -> (usize, String) {
    let me = unsafe { GetCurrentProcessId() };
    let mut ok = 0usize;
    let mut errs: Vec<String> = Vec::new();
    let mut st = FROZEN.lock().unwrap_or_else(|e| e.into_inner());
    for &pid in pids {
        if pid == 0 || pid == me || st.contains(&pid) {
            continue;
        }
        match suspend_one(pid) {
            Ok(()) => {
                st.push(pid);
                ok += 1;
            }
            Err(e) => errs.push(format!("{pid}:{e}")),
        }
    }
    if errs.len() > 3 {
        let more = errs.len() - 3;
        errs.truncate(3);
        errs.push(format!("另有 {more} 个失败"));
    }
    (ok, errs.join("；"))
}

/// 解冻一组进程（只会解冻确实由面板冻结的 PID）。
pub fn unfreeze_pids(pids: &[u32]) -> (usize, String) {
    let mut ok = 0usize;
    let mut errs: Vec<String> = Vec::new();
    let mut st = FROZEN.lock().unwrap_or_else(|e| e.into_inner());
    for &pid in pids {
        if !st.contains(&pid) {
            continue;
        }
        match resume_one(pid) {
            Ok(()) => {
                ok += 1;
                st.retain(|p| *p != pid);
            }
            Err((true, _)) => {
                // 进程已退出
                st.retain(|p| *p != pid);
            }
            Err((false, e)) => errs.push(format!("{pid}:{e}")),
        }
    }
    if st.is_empty() {
        GLOBAL_FROZEN.store(false, Ordering::SeqCst);
    }
    (ok, errs.join("；"))
}

/// 整台电脑冻结：挂起除面板自身和系统关键进程外的全部进程（含安全软件）。
pub fn freeze_all() -> (usize, String) {
    let me = unsafe { GetCurrentProcessId() };
    let mut pids: Vec<u32> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() {
            return (0, format!("枚举进程失败 {}", GetLastError()));
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            let pid = e.th32ProcessID;
            if pid != 0 && pid != me {
                let end = e
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(e.szExeFile.len());
                let name = String::from_utf16_lossy(&e.szExeFile[..end]);
                if !protected_name(&name) {
                    pids.push(pid);
                }
            }
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    let (n, errs) = freeze_pids(&pids);
    if n > 0 {
        GLOBAL_FROZEN.store(true, Ordering::SeqCst);
    }
    (n, errs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    #[test]
    fn freeze_suspends_and_unfreeze_resumes_child() {
        // 子进程 1.5 秒后会自动退出；冻结它 2.2 秒后仍应活着，解冻后才退出。
        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "Start-Sleep -Milliseconds 1500"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        let (n, err) = freeze_pids(&[pid]);
        assert_eq!(n, 1, "freeze failed: {err}");
        assert!(is_frozen(pid));
        std::thread::sleep(Duration::from_millis(2200));
        assert!(
            child.try_wait().unwrap().is_none(),
            "frozen process should still be suspended"
        );
        let (u, err) = unfreeze_pids(&[pid]);
        assert_eq!(u, 1, "unfreeze failed: {err}");
        assert!(!is_frozen(pid));
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// 解冻面板冻结过的全部进程。
pub fn unfreeze_all() -> (usize, String) {
    let pids: Vec<u32> = {
        let st = FROZEN.lock().unwrap_or_else(|e| e.into_inner());
        st.clone()
    };
    let (n, e) = unfreeze_pids(&pids);
    if !global_frozen() || n > 0 {
        let st = FROZEN.lock().unwrap_or_else(|e| e.into_inner());
        if st.is_empty() {
            GLOBAL_FROZEN.store(false, Ordering::SeqCst);
        }
    }
    (n, e)
}
