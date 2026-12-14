//! 面板清理交互：扫描摘要、二次确认、执行与审计。
//!
//! 清理在 UI 线程之外完成快照分类；真正结束进程前再次核对 PID 启动时间。

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, GetLastError, HWND, LPARAM};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
    TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    WM_CLOSE,
};

use crate::cleanup::{CleanupPlan, CleanupReport};
use crate::usage::ProcessBrief;

/// 枚举有可见顶层窗口的 PID。
pub fn window_pids() -> HashSet<u32> {
    unsafe extern "system" fn cb(hwnd: HWND, l: LPARAM) -> windows_sys::core::BOOL {
        if IsWindowVisible(hwnd) != 0 {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != 0 {
                let set = &mut *(l as *mut HashSet<u32>);
                set.insert(pid);
            }
        }
        1
    }
    let mut set = HashSet::new();
    unsafe {
        EnumWindows(Some(cb), &mut set as *mut HashSet<u32> as isize);
    }
    set
}

/// 执行选中的进程。`expected` 为 PID -> 启动时间；`dry_run` 时只返回计划。
pub fn execute(
    plan: &CleanupPlan,
    selected: &HashSet<u32>,
    dry_run: bool,
) -> CleanupReport {
    execute_inner(plan, selected, dry_run, true)
}

/// 仅用于专用测试：测试子进程是测试器后代，不应被当成“面板启动的工作程序”。
/// 前台工作树、会话、服务、窗口、路径和 FILETIME 核验仍然全部执行。
#[cfg(test)]
pub fn execute_without_self_tree_for_test(
    plan: &CleanupPlan,
    selected: &HashSet<u32>,
) -> CleanupReport {
    execute_inner(plan, selected, false, false)
}

fn execute_inner(
    plan: &CleanupPlan,
    selected: &HashSet<u32>,
    dry_run: bool,
    protect_self_tree: bool,
) -> CleanupReport {
    let mut report = CleanupReport::default();
    for item in &plan.items {
        if !selected.contains(&item.pid) {
            // 未勾选的项也要有明确去向，审计里才不会凭空少掉一批进程。
            report.skipped.push((item.pid, "未选中".into()));
            continue;
        }
        if item.class == crate::cleanup::CleanupClass::Protected {
            report.skipped.push((item.pid, "受保护，拒绝执行".into()));
            continue;
        }
        if dry_run {
            report.skipped.push((item.pid, "dry-run".into()));
            continue;
        }
        if let Err(reason) = revalidate_current_state(
            item,
            if protect_self_tree { &plan.protected_work_pids } else { &[] },
            protect_self_tree,
        ) {
            report.skipped.push((item.pid, reason));
            continue;
        }
        // 先打开句柄，后续所有核验和终止都针对这个句柄，消除 PID 复用窗口。
        let Ok(handle) = open_verified_handle(item) else {
            report.skipped.push((item.pid, "无法复核进程身份，跳过".into()));
            continue;
        };

        // 默认只执行无窗口崩溃上报；若未来用户手动加入窗口项，先请求正常关闭。
        if item.has_window {
            post_close(item.pid);
            let mut exited = false;
            for _ in 0..30 {
                std::thread::sleep(Duration::from_millis(100));
                if process_exited(handle) {
                    exited = true;
                    break;
                }
            }
            unsafe { CloseHandle(handle) };
            if exited {
                report.closed.push(item.pid);
                report.estimated_memory_bytes += item.memory_bytes;
            } else {
                report
                    .skipped
                    .push((item.pid, "窗口未响应关闭请求，未强制结束".into()));
            }
            continue;
        }
        match terminate_handle(handle) {
            Ok(()) => {
                // 等待句柄变为已退出，再计入释放量，避免把“已请求终止”当成已完成。
                let mut exited = false;
                for _ in 0..30 {
                    if process_exited(handle) {
                        exited = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                unsafe { CloseHandle(handle) };
                if exited {
                    report.closed.push(item.pid);
                    report.estimated_memory_bytes += item.memory_bytes;
                } else {
                    report
                        .failed
                        .push((item.pid, "终止请求已发送，但进程在等待时间内未退出".into()));
                }
            }
            Err(e) => {
                unsafe { CloseHandle(handle) };
                report.failed.push((item.pid, e));
            }
        }
    }
    report
}

/// 打开带终止权限的句柄，并核对 100ns 创建时间与可执行文件路径。
fn open_verified_handle(item: &crate::cleanup::CleanupItem) -> Result<windows_sys::Win32::Foundation::HANDLE, String> {
    unsafe {
        let handle = OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            item.pid,
        );
        if handle.is_null() {
            return Err("OpenProcess 拒绝".into());
        }
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
            CloseHandle(handle);
            return Err("GetProcessTimes 失败".into());
        }
        let started = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
        if started == 0 || item.creation_100ns == 0 || started != item.creation_100ns {
            CloseHandle(handle);
            return Err("完整创建时间不匹配（可能发生同秒 PID 复用）".into());
        }
        let Some(expected) = item.path.as_deref() else {
            CloseHandle(handle);
            return Err("进程路径不可读，无法复核身份，拒绝结束".into());
        };
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) == 0 {
            CloseHandle(handle);
            return Err("无法读取进程实际路径，拒绝结束".into());
        }
        let actual = String::from_utf16_lossy(&buf[..len as usize]);
        if !paths_equal(&actual, expected) {
            CloseHandle(handle);
            return Err("进程路径不匹配".into());
        }
        Ok(handle)
    }
}

/// 执行前重新枚举当前进程/窗口/服务与前台工作树。确认对话框打开期间
/// 新出现窗口、转为服务或进入前台关联树的目标都会被拒绝。
fn revalidate_current_state(
    item: &crate::cleanup::CleanupItem,
    scan_protected_work_pids: &[u32],
    protect_self_tree: bool,
) -> Result<(), String> {
    let processes = snapshot_processes_light();
    let current_pid = unsafe { GetCurrentProcessId() };
    let session = current_session_id();
    let services = service_pids();
    let windows = window_pids();
    let mut foreground = 0u32;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut foreground) };
    let mut roots = vec![foreground];
    if protect_self_tree {
        roots.push(current_pid);
    }
    let related = crate::cleanup::related_work_pids(&processes, &roots);

    let Some(live) = processes.iter().find(|p| p.pid == item.pid) else {
        return Err("进程已退出或不再可枚举，跳过".into());
    };
    let mut protected: HashSet<u32> = scan_protected_work_pids.iter().copied().collect();
    if protect_self_tree {
        protected.extend(related);
    }
    let (class, reason) = crate::cleanup::classify_with_path(
        live,
        windows.contains(&item.pid),
        current_pid,
        &protected,
        session,
        &services,
        item.path.clone(),
    );
    if class == crate::cleanup::CleanupClass::Protected {
        return Err(format!("执行前复核为受保护：{reason}"));
    }
    if class != crate::cleanup::CleanupClass::Suggested {
        return Err(format!("执行前需再次确认：{reason}"));
    }
    if windows.contains(&item.pid) {
        return Err("目标已有可见窗口，取消后台强制结束".into());
    }
    if protected.contains(&item.pid) {
        return Err("目标属于前台工作关联进程，取消清理".into());
    }
    Ok(())
}

/// Toolhelp 轻量快照，只填复核所需字段；不等待 sysinfo 完整采集。
fn snapshot_processes_light() -> Vec<ProcessBrief> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let len = entry
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            let mut session = 0u32;
            let _ = windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(
                entry.th32ProcessID,
                &mut session,
            );
            let identity = crate::util::process_identity(entry.th32ProcessID);
            out.push(ProcessBrief {
                pid: entry.th32ProcessID,
                parent_pid: Some(entry.th32ParentProcessID),
                name,
                exe: identity.as_ref().map(|i| i.path.clone()),
                start_time_unix: identity
                    .as_ref()
                    .map(|i| {
                        i.creation_100ns
                            .saturating_sub(11_644_473_600 * 10_000_000)
                            / 10_000_000
                    })
                    .unwrap_or(0),
                session_id: Some(session),
                ..Default::default()
            });
            ok = Process32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
    }
    out
}

fn paths_equal(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.trim()
            .trim_start_matches(r"\\?\")
            .replace('/', "\\")
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

fn process_exited(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    unsafe {
        let mut code = 0u32;
        if windows_sys::Win32::System::Threading::GetExitCodeProcess(handle, &mut code) != 0 {
            code != 259 // STILL_ACTIVE
        } else {
            true
        }
    }
}

fn terminate_handle(handle: windows_sys::Win32::Foundation::HANDLE) -> Result<(), String> {
    unsafe {
        if TerminateProcess(handle, 1) == 0 {
            Err(format!(
                "TerminateProcess 失败 {}",
                windows_sys::Win32::Foundation::GetLastError()
            ))
        } else {
            Ok(())
        }
    }
}

fn post_close(pid: u32) -> bool {
    unsafe extern "system" fn cb(hwnd: HWND, l: LPARAM) -> windows_sys::core::BOOL {
        let target = *(l as *const u32);
        let mut window_pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut window_pid);
        if window_pid == target && IsWindowVisible(hwnd) != 0 {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        1
    }
    unsafe {
        EnumWindows(Some(cb), &pid as *const u32 as isize);
    }
    true
}

/// 强制结束进程（进程行右侧按钮）。
///
/// 与一键清理不同：这是用户明确点名的单个进程，不再做"是否建议清理"的分类，
/// 但仍然完整核验身份（启动时间 + 实际路径），并拒绝结束会让系统蓝屏 / 注销 / 桌面失效的关键进程。
/// 句柄以面板当前权限（默认 SYSTEM）打开，并先启用 SeDebugPrivilege。
pub fn force_kill(
    pid: u32,
    name: &str,
    expected_path: Option<&str>,
    expected_start_unix: u64,
) -> Result<(), String> {
    let self_pid = unsafe { GetCurrentProcessId() };
    if pid == 0 || pid == 4 || pid == self_pid {
        return Err("拒绝结束系统关键进程或面板自身".into());
    }
    let lower = name.trim().to_ascii_lowercase();
    if CRITICAL_PROCESSES.iter().any(|c| *c == lower) {
        return Err(format!(
            "{name} 属于系统关键进程，结束它会导致蓝屏、注销或桌面失效，已拒绝"
        ));
    }
    super::power::enable_privilege("SeDebugPrivilege");
    unsafe {
        let handle = OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        if handle.is_null() {
            return Err(format!("OpenProcess 被拒绝（错误码 {}）", GetLastError()));
        }
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
            CloseHandle(handle);
            return Err("读取进程创建时间失败，已拒绝".into());
        }
        let started = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
        if expected_start_unix > 0 {
            let actual_unix =
                started.saturating_sub(11_644_473_600 * 10_000_000) / 10_000_000;
            if actual_unix != expected_start_unix {
                CloseHandle(handle);
                return Err("进程启动时间与列表不一致（PID 已被复用），已拒绝".into());
            }
        }
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) == 0 {
            CloseHandle(handle);
            return Err("无法读取进程实际路径，已拒绝".into());
        }
        let actual = String::from_utf16_lossy(&buf[..len as usize]);
        match expected_path {
            Some(expected) if !paths_equal(&actual, expected) => {
                CloseHandle(handle);
                return Err("进程路径与列表不一致（PID 已被复用），已拒绝".into());
            }
            None => {
                // 列表里拿不到路径时，至少要求可执行文件名一致。
                let file = actual.rsplit('\\').next().unwrap_or(&actual);
                if !file.eq_ignore_ascii_case(name.trim()) {
                    CloseHandle(handle);
                    return Err("进程名与列表不一致（PID 已被复用），已拒绝".into());
                }
            }
            _ => {}
        }
        let result = terminate_handle(handle);
        let mut exited = false;
        if result.is_ok() {
            for _ in 0..60 {
                if process_exited(handle) {
                    exited = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        CloseHandle(handle);
        match result {
            Ok(()) if exited => Ok(()),
            Ok(()) => Err("已发送终止请求，但进程在 3 秒内没有退出".into()),
            Err(e) => Err(e),
        }
    }
}

/// 强制关闭的审计记录（与一键清理共用 cleanup.log）。
pub fn append_force_kill_audit(pid: u32, name: &str, ok: bool, detail: &str) {
    let path = audit_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let _ = writeln!(
        f,
        "[{now}] mode=force-kill pid={pid} name={name} result={} reason={detail}",
        if ok { "closed" } else { "failed" }
    );
}

/// 结束后会让系统蓝屏、注销或桌面失效的关键进程，强制关闭一律拒绝。
const CRITICAL_PROCESSES: [&str; 14] = [
    "system",
    "registry",
    "memcompression",
    "secure system",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "lsm.exe",
    "winlogon.exe",
    "sihost.exe",
    "fontdrvhost.exe",
    "dwm.exe",
];

pub fn audit_path() -> PathBuf {
    let base = std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".into());
    PathBuf::from(base)
        .join("sysmon-panel")
        .join("cleanup.log")
}

/// 只记录 PID、名称、分类、结果和内存，不记录命令行或用户内容。
/// `mode` 为 confirmed / cancelled / dry-run；每个计划项都有明确去向。
pub fn append_audit(plan: &CleanupPlan, report: &CleanupReport, mode: &str) {
    let path = audit_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let _ = writeln!(
        f,
        "[{now}] mode={mode} suggested={} confirm={} protected={} closed={} failed={} skipped={} cancelled={} estimated_free={}",
        plan.suggested_count,
        plan.confirm_count,
        plan.protected_count,
        report.closed.len(),
        report.failed.len(),
        report.skipped.len(),
        report.cancelled.len(),
        report.estimated_memory_bytes
    );
    let name = |pid: u32| {
        plan.items
            .iter()
            .find(|i| i.pid == pid)
            .map(|i| i.name.as_str())
            .unwrap_or("?")
    };
    for pid in &report.closed {
        let _ = writeln!(f, "  CLOSED pid={pid} name={}", name(*pid));
    }
    for (pid, err) in &report.failed {
        let _ = writeln!(f, "  FAILED pid={pid} name={} reason={err}", name(*pid));
    }
    for (pid, reason) in &report.skipped {
        if reason != "未选中" {
            let _ = writeln!(f, "  SKIP pid={pid} name={} reason={reason}", name(*pid));
        }
    }
    let unselected = report
        .skipped
        .iter()
        .filter(|(_, reason)| reason == "未选中")
        .count();
    if unselected > 0 {
        let _ = writeln!(f, "  UNSELECTED count={unselected}");
    }
    for pid in &report.cancelled {
        let _ = writeln!(f, "  CANCELLED pid={pid} name={}", name(*pid));
    }
}

/// 从当前进程快照构建计划（供 UI 与 CLI 共用）。
#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup::{CleanupClass, CleanupItem, CleanupPlan};

    #[test]
    fn rejects_mismatched_creation_time_and_path_before_termination() {
        let pid = unsafe { GetCurrentProcessId() };
        let identity = crate::util::process_identity(pid).expect("own process identity");
        let base = CleanupItem {
            pid,
            parent_pid: None,
            started_at: 0,
            creation_100ns: identity.creation_100ns,
            name: "sysmon-core-test.exe".into(),
            path: Some(identity.path.clone()),
            memory_bytes: 0,
            class: CleanupClass::Suggested,
            reason: "selftest".into(),
            has_window: false,
            session_id: None,
        };
        let mut wrong_time = base.clone();
        wrong_time.creation_100ns = identity.creation_100ns ^ 1;
        let err = open_verified_handle(&wrong_time).expect_err("同秒 PID 复用必须拒绝");
        assert!(err.contains("创建时间"), "{err}");

        let mut wrong_path = base;
        wrong_path.path = Some(r"C:\Windows\System32\notepad.exe".into());
        let err = open_verified_handle(&wrong_path).expect_err("路径不匹配必须拒绝");
        assert!(err.contains("路径"), "{err}");
    }

    /// 只结束一个临时复制的无窗口测试进程；默认忽略，需显式运行。
    #[test]
    #[ignore = "会创建并结束一个专用测试进程，仅用于本地安全验证"]
    fn executes_only_the_explicit_test_process() {
        use std::os::windows::process::CommandExt;
        let temp = std::env::temp_dir().join("sysmon-cleanup-selftest");
        std::fs::create_dir_all(&temp).unwrap();
        let exe = temp.join("crashpad_handler.exe");
        std::fs::copy(r"C:\Windows\System32\ping.exe", &exe).unwrap();
        let mut child = std::process::Command::new(&exe)
            .args(["-n", "60", "127.0.0.1"])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
            .unwrap();
        let pid = child.id();
        std::thread::sleep(Duration::from_millis(500));

        let mut system = sysinfo::System::new_all().unwrap();
        system.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let identity = crate::util::process_identity(pid).expect("test process identity");
        let started_at = system
            .process(sysinfo::Pid::from_u32(pid))
            .expect("test process should be alive")
            .start_time();
        let plan = CleanupPlan {
            items: vec![CleanupItem {
                pid,
                parent_pid: None,
                started_at,
                creation_100ns: identity.creation_100ns,
                name: "crashpad_handler.exe".into(),
                path: Some(exe.to_string_lossy().into_owned()),
                memory_bytes: 4096,
                class: CleanupClass::Suggested,
                reason: "selftest".into(),
                has_window: false,
                session_id: Some(1),
            }],
            ..Default::default()
        };
        let selected = HashSet::from([pid]);
        let report = execute_without_self_tree_for_test(&plan, &selected);
        assert!(report.closed.contains(&pid), "report: {report:?}");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&exe);
    }
}

pub fn plan_from_processes(
    processes: &[ProcessBrief],
    current_pid: u32,
    protected_pids: &HashSet<u32>,
    current_session: u32,
    service_pids: &HashSet<u32>,
) -> CleanupPlan {
    crate::cleanup::build_plan(
        processes,
        &window_pids(),
        current_pid,
        protected_pids,
        current_session,
        service_pids,
    )
}

/// CLI dry-run 使用与面板完全一致的窗口、会话、服务和前台工作树保护。
pub fn scan_for_cli(processes: &[ProcessBrief], current_pid: u32) -> CleanupPlan {
    let mut foreground = 0u32;
    unsafe {
        GetWindowThreadProcessId(
            windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow(),
            &mut foreground,
        );
    }
    let protected = super::super::cleanup::related_work_pids(processes, &[foreground, current_pid]);
    let services = service_pids();
    plan_from_processes(
        processes,
        current_pid,
        &protected,
        current_session_id(),
        &services,
    )
}

/// 当前进程的终端服务会话 ID；SYSTEM 提权后仍位于用户会话。
pub fn current_session_id() -> u32 {
    let mut sid = 0u32;
    unsafe {
        if windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            windows_sys::Win32::System::Threading::GetCurrentProcessId(),
            &mut sid,
        ) != 0
        {
            sid
        } else {
            1
        }
    }
}

/// 通过 SCM 枚举承载服务的 PID。服务进程一律保护。
pub fn service_pids() -> HashSet<u32> {
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, ENUM_SERVICE_STATUS_PROCESSW, EnumServicesStatusExW,
        OpenSCManagerW, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_STATE_ALL,
    };
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), 0x0001); // SC_MANAGER_ENUMERATE_SERVICE
        if scm.is_null() {
            return HashSet::new();
        }
        let mut needed = 0u32;
        let mut count = 0u32;
        let mut resume = 0u32;
        let _ = EnumServicesStatusExW(
            scm,
            SC_ENUM_PROCESS_INFO,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            std::ptr::null_mut(),
            0,
            &mut needed,
            &mut count,
            &mut resume,
            std::ptr::null(),
        );
        let mut buf = vec![0u8; needed.max(1) as usize];
        let ok = EnumServicesStatusExW(
            scm,
            SC_ENUM_PROCESS_INFO,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut needed,
            &mut count,
            &mut resume,
            std::ptr::null(),
        );
        CloseServiceHandle(scm);
        let mut pids = HashSet::new();
        if ok != 0 {
            let rows = buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW;
            for i in 0..count as usize {
                pids.insert((*rows.add(i)).ServiceStatusProcess.dwProcessId);
            }
        }
        pids.retain(|pid| *pid != 0);
        pids
    }
}
