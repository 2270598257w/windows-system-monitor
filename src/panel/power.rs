//! 电源操作（关机 / 睡眠 / 关屏）、特权启用、自动提权。

use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, LUID};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_PRIVILEGE_ENABLED, SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_DUPLICATE, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenPrimary, TokenSessionId,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
    TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Power::SetSuspendState;
use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
use windows_sys::Win32::System::Shutdown::{
    EWX_FORCEIFHUNG, EWX_SHUTDOWN, ExitWindowsEx, SHTDN_REASON_MAJOR_APPLICATION,
    SHTDN_REASON_MINOR_OTHER,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessWithTokenW, GetCurrentProcess, GetCurrentProcessId, OpenProcess,
    OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION, PROCESS_TERMINATE,
    STARTUPINFOW, TerminateProcess,
};
use windows_sys::Win32::UI::Shell::{SHELLEXECUTEINFOW, ShellExecuteExW, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SC_MONITORPOWER, SW_SHOWNORMAL, SendMessageW, WM_SYSCOMMAND,
};

/// `MAXIMUM_ALLOWED`（0x02000000）：复制令牌时请求全部权限。
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

/// 以 SYSTEM 权限重新启动自身：从同会话的 winlogon.exe 复制 SYSTEM 令牌，再用它创建进程。/// 这样普通管理员和杀软都结束不掉面板（仍然可以用托盘菜单退出）。
pub fn relaunch_as_system(args: &[String]) -> Result<(), String> {
    // 打开 winlogon.exe 需要调试特权；用它的令牌建进程还需要模拟特权
    enable_privilege("SeDebugPrivilege");
    enable_privilege("SeImpersonatePrivilege");
    unsafe {
        // 目标会话必须是当前登录用户的交互会话（控制台会话），否则面板会跑到看不见的会话 0 里
        let mut our_session = WTSGetActiveConsoleSessionId();
        if our_session == 0xFFFF_FFFF {
            let mut sid = 0u32;
            if ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) != 0 {
                our_session = sid;
            } else {
                our_session = 1;
            }
        }

        // 1) 找 winlogon.exe（优先交互会话里的）
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() {
            return Err(format!("CreateToolhelp32Snapshot 失败 {}", GetLastError()));
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut target = 0u32;
        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let len = entry
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.eq_ignore_ascii_case("winlogon.exe") {
                let mut sid = 0u32;
                if ProcessIdToSessionId(entry.th32ProcessID, &mut sid) != 0 && sid == our_session {
                    target = entry.th32ProcessID;
                    break;
                }
            }
            ok = Process32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
        if target == 0 {
            return Err(format!("交互会话 {our_session} 里找不到 winlogon.exe"));
        }

        // 2) 复制它的令牌
        let hproc = OpenProcess(PROCESS_QUERY_INFORMATION, 0, target);
        if hproc.is_null() {
            return Err(format!("OpenProcess 失败 {}", GetLastError()));
        }
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(hproc, TOKEN_DUPLICATE | TOKEN_QUERY, &mut token) == 0 {
            CloseHandle(hproc);
            return Err(format!("OpenProcessToken 失败 {}", GetLastError()));
        }
        let mut dup: HANDLE = null_mut();
        let dres = DuplicateTokenEx(
            token,
            MAXIMUM_ALLOWED,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut dup,
        );
        CloseHandle(token);
        CloseHandle(hproc);
        if dres == 0 {
            return Err(format!("DuplicateTokenEx 失败 {}", GetLastError()));
        }

        // 令牌已经取自交互会话里的 winlogon；这里再显式设置一次会话，
        // 没有 SeIncreaseQuotaPrivilege 时设置会失败，但不影响创建进程（会话本来就是对的）
        let session = our_session;
        let _ = SetTokenInformation(
            dup,
            TokenSessionId,
            &session as *const u32 as *const std::ffi::c_void,
            size_of::<u32>() as u32,
        );

        // 3) 用 SYSTEM 令牌启动自身
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe_w = wide_nul(&exe.to_string_lossy());
        let mut cmd = format!("\"{}\"", exe.to_string_lossy());
        for a in args {
            cmd.push(' ');
            cmd.push_str(a);
        }
        let mut cmd_w = wide_nul(&cmd);
        let desktop = wide_nul("winsta0\\default");
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_ptr() as *mut u16;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let created = CreateProcessWithTokenW(
            dup,
            0,
            exe_w.as_ptr(),
            cmd_w.as_mut_ptr(),
            0,
            null(),
            null(),
            &si,
            &mut pi,
        );
        CloseHandle(dup);
        if created == 0 {
            return Err(format!("CreateProcessWithTokenW 失败 {}", GetLastError()));
        }
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
        Ok(())
    }
}

pub fn wide_nul(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

/// 为当前进程启用指定特权（例如 `SeShutdownPrivilege`、`SeDebugPrivilege`）。
pub fn enable_privilege(name: &str) -> bool {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return false;
        }
        let wide = wide_nul(name);
        let mut luid: LUID = std::mem::zeroed();
        let ok = LookupPrivilegeValueW(null(), wide.as_ptr(), &mut luid);
        if ok == 0 {
            CloseHandle(token);
            return false;
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let adjusted = AdjustTokenPrivileges(
            token,
            0,
            &tp,
            size_of::<TOKEN_PRIVILEGES>() as u32,
            null_mut(),
            null_mut(),
        );
        let err = GetLastError();
        CloseHandle(token);
        adjusted != 0 && err != 1300 // ERROR_NOT_ALL_ASSIGNED
    }
}

/// 关机（强制结束挂起的应用）。
pub fn shutdown() -> Result<(), String> {
    enable_privilege("SeShutdownPrivilege");
    unsafe {
        if ExitWindowsEx(
            EWX_SHUTDOWN | EWX_FORCEIFHUNG,
            SHTDN_REASON_MAJOR_APPLICATION | SHTDN_REASON_MINOR_OTHER,
        ) == 0
        {
            return Err(format!("关机失败，错误码 {}", GetLastError()));
        }
    }
    Ok(())
}

/// 睡眠（挂起到内存）。
pub fn sleep() -> Result<(), String> {
    enable_privilege("SeShutdownPrivilege");
    unsafe {
        if SetSuspendState(0, 0, 0) == 0 {
            return Err(format!("睡眠失败，错误码 {}", GetLastError()));
        }
    }
    Ok(())
}

/// 关闭显示器。
pub fn monitor_off() -> Result<(), String> {
    unsafe {
        SendMessageW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            SC_MONITORPOWER as usize,
            2, // 2 = 关闭显示器
        );
    }
    Ok(())
}

/// 强制结束一组进程（字幕"强制关闭"按钮用），返回（成功数, 失败明细）。
pub fn force_kill_pids(pids: &[u32]) -> (usize, String) {
    let mut ok = 0usize;
    let mut errs: Vec<String> = Vec::new();
    for &pid in pids {
        if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
            continue;
        }
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if h.is_null() {
                errs.push(format!("{pid}:{}", GetLastError()));
                continue;
            }
            let r = TerminateProcess(h, 1);
            let e = GetLastError();
            CloseHandle(h);
            if r != 0 {
                ok += 1;
            } else {
                errs.push(format!("{pid}:{e}"));
            }
        }
    }
    (ok, errs.join(","))
}

/// 查找本机可用的 Arke 文件管理器可执行文件。
///
/// 面板以 SYSTEM 身份运行，`%LOCALAPPDATA%` 指向系统账户，所以要额外枚举
/// `C:\Users\*\AppData\Local\...` 找到用户安装的 Arke。
fn find_arke() -> Option<String> {
    let mut cands: Vec<String> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("arke.exe").to_string_lossy().to_string());
        }
    }
    if let Ok(pf) = std::env::var("ProgramFiles") {
        cands.push(format!(r"{pf}\Arke\arke.exe"));
    }
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        cands.push(format!(r"{la}\Arke\arke.exe"));
        cands.push(format!(r"{la}\Programs\Arke\arke.exe"));
    }
    if let Ok(users) = std::fs::read_dir(r"C:\Users") {
        let mut dirs: Vec<_> = users.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for d in dirs {
            cands.push(
                d.join(r"AppData\Local\Arke\arke.exe")
                    .to_string_lossy()
                    .to_string(),
            );
            cands.push(
                d.join(r"AppData\Local\Programs\Arke\arke.exe")
                    .to_string_lossy()
                    .to_string(),
            );
        }
    }
    cands
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file())
}

/// 用 Arke 文件管理器打开文件夹或磁盘；找不到 Arke 时退回资源管理器。
pub fn open_path(path: &str) -> Result<(), String> {
    if let Some(arke) = find_arke() {
        let verb = wide_nul("open");
        let file = wide_nul(&arke);
        let params = wide_nul(&format!("\"{}\"", path.trim_matches('"')));
        unsafe {
            let inst = ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                params.as_ptr(),
                null(),
                SW_SHOWNORMAL,
            );
            if inst as isize > 32 {
                return Ok(());
            }
        }
    }
    open_path_explorer(path)
}

/// 回退方案：用资源管理器打开。
fn open_path_explorer(path: &str) -> Result<(), String> {
    let verb = wide_nul("open");
    let file = wide_nul("explorer.exe");
    let params = wide_nul(path);
    unsafe {
        let inst = ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            null(),
            SW_SHOWNORMAL,
        );
        if inst as isize <= 32 {
            return Err(format!("打开 {path} 失败，错误码 {}", GetLastError()));
        }
    }
    Ok(())
}

/// 直接启动一个程序（外部资源管理器）。
pub fn launch_program(path: &str) -> Result<(), String> {
    launch_program_args(path, "")
}

/// 启动一个程序并带上命令行参数（外部资源管理器定位到指定进程）。
pub fn launch_program_args(path: &str, args: &str) -> Result<(), String> {
    let verb = wide_nul("open");
    let file = wide_nul(path);
    let params = wide_nul(args);
    unsafe {
        let inst = ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            null(),
            SW_SHOWNORMAL,
        );
        if inst as isize <= 32 {
            return Err(format!("启动 {path} 失败，错误码 {}", GetLastError()));
        }
    }
    Ok(())
}

/// 计划任务名：用它以 SYSTEM 身份在交互会话里拉起面板。
pub const SYSTEM_TASK: &str = "SysMonPanelSystem";

/// 以 SYSTEM 权限重新启动自身（走计划任务）。
///
/// 普通管理员默认没有 `SeAssignPrimaryTokenPrivilege`，复制 winlogon 令牌建进程会被拒，
/// 所以改用计划任务：`/ru SYSTEM /it` 会让任务以 SYSTEM 身份跑在当前登录用户的交互会话里，
/// 面板能正常显示；这样普通管理员和杀软都结束不掉它（托盘菜单仍可退出）。
pub fn relaunch_as_system_task(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut tr = format!("\"{}\"", exe.to_string_lossy());
    for a in args {
        tr.push(' ');
        tr.push_str(a);
    }

    let create = std::process::Command::new("schtasks.exe")
        .args([
            "/create",
            "/tn",
            SYSTEM_TASK,
            "/tr",
            &tr,
            "/sc",
            "once",
            "/st",
            "00:00",
            "/ru",
            "SYSTEM",
            "/it",
            "/f",
        ])
        .output()
        .map_err(|e| format!("调用 schtasks 失败: {e}"))?;
    if !create.status.success() {
        let err = String::from_utf8_lossy(&create.stderr).trim().to_string();
        let out = String::from_utf8_lossy(&create.stdout).trim().to_string();
        return Err(format!("创建 SYSTEM 计划任务失败: {err} {out}"));
    }

    let run = std::process::Command::new("schtasks.exe")
        .args(["/run", "/tn", SYSTEM_TASK])
        .output()
        .map_err(|e| format!("调用 schtasks 失败: {e}"))?;
    if !run.status.success() {
        let err = String::from_utf8_lossy(&run.stderr).trim().to_string();
        return Err(format!("启动 SYSTEM 计划任务失败: {err}"));
    }
    Ok(())
}

/// 删除 SYSTEM 启动用的计划任务（由 SYSTEM 进程自己启动后清理）。
pub fn remove_system_task() {
    let _ = std::process::Command::new("schtasks.exe")
        .args(["/delete", "/tn", SYSTEM_TASK, "/f"])
        .output();
}

/// 以管理员权限重新启动本程序（UAC 提权），命令行参数为 `args`。
pub fn relaunch_elevated(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败: {e}"))?;
    let exe_w = wide_nul(&exe.to_string_lossy());
    let verb = wide_nul("runas");
    let joined = args.join(" ");
    let args_w = wide_nul(&joined);

    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.lpVerb = verb.as_ptr();
        info.lpFile = exe_w.as_ptr();
        info.lpParameters = if joined.is_empty() {
            null()
        } else {
            args_w.as_ptr()
        };
        info.nShow = SW_SHOWNORMAL as i32;
        if ShellExecuteExW(&mut info) == 0 {
            return Err(format!(
                "提权启动失败（可能已取消 UAC 授权），错误码 {}",
                GetLastError()
            ));
        }
    }
    Ok(())
}
