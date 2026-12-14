//! 高安全边界的“一键清理”。
//!
//! 设计原则：**宁可少结束，也不误杀**。
//! - Windows 系统目录、关键 PID、系统服务、驱动、输入法、安全软件、远程控制、
//!   资源管理器、音频/网络相关进程、面板自身与 Argus 全部保护。
//! - 浏览器、IDE、Office、终端、下载器、虚拟机、通讯软件和任何有可见窗口的程序
//!   默认只列为“需确认”，不会被一键结束。
//! - 只有明确属于崩溃上报、更新器、辅助后台且无窗口的第三方进程才进入建议结束。
//! - 所有操作先核对 PID + 启动时间，防止 PID 复用；dry-run 不调用任何结束 API。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::usage::ProcessBrief;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CleanupClass {
    /// 明确安全、可默认结束的后台。
    Suggested,
    /// 有窗口或无法确认风险，必须用户手动选择。
    Confirm,
    /// 系统/安全/工作相关，永不结束。
    Protected,
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanupItem {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub started_at: u64,
    /// 完整 FILETIME 创建时间（100ns，1601 纪元），用于识别同秒 PID 复用。
    pub creation_100ns: u64,
    pub name: String,
    pub path: Option<String>,
    pub memory_bytes: u64,
    pub class: CleanupClass,
    pub reason: String,
    /// 是否有可见顶层窗口（由调用方枚举后填入）。
    pub has_window: bool,
    /// 会话 ID；只允许清理当前交互会话。
    pub session_id: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CleanupPlan {
    pub items: Vec<CleanupItem>,
    pub suggested_count: usize,
    pub confirm_count: usize,
    pub protected_count: usize,
    pub suggested_memory_bytes: u64,
    /// 扫描时的前台工作树；执行前复核继续沿用，避免确认框切换前台后丢失保护。
    pub protected_work_pids: Vec<u32>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CleanupReport {
    pub closed: Vec<u32>,
    pub failed: Vec<(u32, String)>,
    pub skipped: Vec<(u32, String)>,
    /// 用户取消、关闭对话框或清空选择时记录，不与 dry-run 混用。
    pub cancelled: Vec<u32>,
    pub estimated_memory_bytes: u64,
}

/// 受保护的进程名（小写、含 .exe）。
const PROTECTED_NAMES: &[&str] = &[
    // Windows 核心 / 登录 / 会话
    "system",
    "system idle process",
    "registry",
    "memory compression",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "lsm.exe",
    "svchost.exe",
    "dwm.exe",
    "explorer.exe",
    "sihost.exe",
    "taskhostw.exe",
    "ctfmon.exe",
    "textinputhost.exe",
    "inputapp.exe",
    "tabtip.exe",
    "tabtip32.exe",
    "chsime.exe",
    "imebroker.exe",
    "runtimebroker.exe",
    "searchhost.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "applicationframehost.exe",
    "dllhost.exe",
    "wmiprvse.exe",
    "msiexec.exe",
    "trustedinstaller.exe",
    "tiworker.exe",
    "audiodg.exe",
    "spoolsv.exe",
    "fontdrvhost.exe",
    "conhost.exe",
    "powershell.exe",
    "pwsh.exe",
    "cmd.exe",
    "windows terminal.exe",
    "windowsterminal.exe",
    // 安全 / Defender / 防火墙
    "msmpeng.exe",
    "msmpengcp.exe",
    "nissrv.exe",
    "securityhealthservice.exe",
    "securityhealthsystray.exe",
    "securityhealthsetup.exe",
    "mssense.exe",
    "mssenseservice.exe",
    "senseir.exe",
    "mpdefendercoreservice.exe",
    "mpsvc.dll",
    "firewallapi.dll",
    // 远程控制 / 远控（默认保护，避免把用户锁在门外）
    "raylink.exe",
    "raylinkservice.exe",
    "raylinkcapturer.exe",
    "todesk.exe",
    "todeskservice.exe",
    "sunloginclient.exe",
    "sunloginservice.exe",
    "anydesk.exe",
    "teamviewer.exe",
    "teamviewer_service.exe",
    "rustdesk.exe",
    "mstsc.exe",
    "rdpclip.exe",
    // 面板与资源管理器
    "sysmon-panel.exe",
    "sysmon.exe",
    "argus.exe",
];

/// 明确不能自动结束的用户工作程序（即使路径不在 Windows 目录）。
const WORK_HINTS: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "trae cn.exe",
    "trae.exe",
    "code.exe",
    "devenv.exe",
    "idea64.exe",
    "pycharm64.exe",
    "webstorm64.exe",
    "clion64.exe",
    "cursor.exe",
    "windowsterminal.exe",
    "powershell.exe",
    "pwsh.exe",
    "cmd.exe",
    "windows terminal.exe",
    "notepad.exe",
    "notepad++.exe",
    "winword.exe",
    "excel.exe",
    "powerpnt.exe",
    "outlook.exe",
    "onenote.exe",
    "wps.exe",
    "et.exe",
    "wpp.exe",
    "acad.exe",
    "photoshop.exe",
    "premiere pro.exe",
    "obs64.exe",
    "obs.exe",
    "doubao.exe",
    "wechat.exe",
    "weixin.exe",
    "qq.exe",
    "tim.exe",
    "dingtalk.exe",
    "feishu.exe",
    "lark.exe",
    "telegram.exe",
    "discord.exe",
    "slack.exe",
    "qemu-system-x86_64.exe",
    "vmware-vmx.exe",
    "virtualboxvm.exe",
    "docker desktop.exe",
    "com.docker.backend.exe",
    "thunder.exe",
    "idman.exe",
    "qbittorrent.exe",
    "utorrent.exe",
    "baidunetdisk.exe",
    "alist.exe",
];

/// 可默认结束的后台特征；必须同时满足“无窗口 + 非保护路径 + 名称命中”。
const SAFE_BACKGROUND_HINTS: &[&str] = &[
    "crashpad_handler.exe",
    "crashpad_handler64.exe",
    "crashreporter.exe",
    "crashreport.exe",
    "breakpad.exe",
    "errorreport.exe",
];

fn lower_name(p: &ProcessBrief) -> String {
    p.name.to_ascii_lowercase()
}

fn windows_dir() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

fn program_files_dirs() -> Vec<PathBuf> {
    [
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
        "LOCALAPPDATA",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    .collect()
}

pub fn is_windows_path(path: Option<&str>) -> bool {
    let Some(path) = path else { return false };
    let p = Path::new(path);
    let win = windows_dir();
    p.starts_with(&win)
}

fn path_string(p: &ProcessBrief) -> Option<String> {
    p.exe
        .clone()
        .or_else(|| crate::util::process_image_path(p.pid))
}

/// 未知安全/远控软件的常见进程名片段。不能仅凭“不在白名单”就允许手动结束，
/// 否则可能切断远程连接或削弱防护；宁可漏清理，也不把这些暴露为可结束项。
const SECURITY_REMOTE_HINTS: &[&str] = &[
    "360", "huorong", "hips", "qqpcmgr", "qqh", "kxe", "kingsoft", "duba", "瑞星", "rav",
    "kav", "kis", "avp", "avguard", "avast", "avg", "mcafee", "norton", "symantec", "sep",
    "sophos", "kasper", "bitdefender", "eset", "ekrn", "malwarebytes", "mbam", "crowdstrike",
    "falcon", "sentinelone", "carbonblack", "cylance", "trellix", "tanium", "defender",
    "anydesk", "teamviewer", "rustdesk", "todesk", "sunlogin", "raylink", "parsec", "splashtop",
    "logmein", "gotomypc", "vnc", "ultraviewer", "anyviewer", "remoteutilities", "aeradmin",
    "awesun", "oray", "向日葵", "uu远程", "mstsc", "rdpclip",
];

/// 评估单个进程。`pid` 用于关键进程判断，`current_pid` 为面板自身。
pub fn classify(
    p: &ProcessBrief,
    has_window: bool,
    current_pid: u32,
    protected_pids: &HashSet<u32>,
    current_session: u32,
    service_pids: &HashSet<u32>,
) -> (CleanupClass, String) {
    classify_with_path(
        p,
        has_window,
        current_pid,
        protected_pids,
        current_session,
        service_pids,
        None,
    )
}

/// `known_path` 供批量扫描复用路径查询结果，避免每个进程重复 OpenProcess。
pub fn classify_with_path(
    p: &ProcessBrief,
    has_window: bool,
    current_pid: u32,
    protected_pids: &HashSet<u32>,
    current_session: u32,
    service_pids: &HashSet<u32>,
    known_path: Option<String>,
) -> (CleanupClass, String) {
    let name = lower_name(p);
    if p.pid == 0 || p.pid == 4 || p.pid == current_pid || p.pid == std::process::id() {
        return (CleanupClass::Protected, "系统关键 PID 或面板自身".into());
    }
    if protected_pids.contains(&p.pid) {
        return (CleanupClass::Protected, "受保护进程树/前台工作进程".into());
    }
    if service_pids.contains(&p.pid) {
        return (CleanupClass::Protected, "Windows 服务进程，禁止一键结束".into());
    }
    if p.session_id != Some(current_session) {
        return (CleanupClass::Protected, "其他会话/服务会话，禁止跨会话清理".into());
    }
    if p.start_time_unix == 0 {
        return (CleanupClass::Protected, "受保护系统进程或启动时间未知".into());
    }
    if PROTECTED_NAMES.iter().any(|n| name == *n || name.starts_with(&format!("{n}."))) {
        return (CleanupClass::Protected, "系统、输入法、安全、远程或面板保护名单".into());
    }
    if WORK_HINTS.iter().any(|n| name == *n || name.starts_with(&format!("{n}."))) {
        return (CleanupClass::Protected, "用户工作/通讯/下载/虚拟机程序".into());
    }
    if SECURITY_REMOTE_HINTS
        .iter()
        .any(|hint| name.contains(hint))
    {
        return (
            CleanupClass::Protected,
            "安全防护或远程控制软件（未完成可信发行者核验，默认保护）".into(),
        );
    }
    let path = known_path.or_else(|| path_string(p));
    if path.is_none() {
        return (CleanupClass::Confirm, "路径无法读取，需手动确认".into());
    }
    if is_windows_path(path.as_deref()) {
        return (CleanupClass::Protected, "位于 Windows 系统目录".into());
    }
    if has_window {
        return (CleanupClass::Confirm, "有可见窗口，可能有未保存工作".into());
    }
    if SAFE_BACKGROUND_HINTS.iter().any(|n| name == *n) {
        return (CleanupClass::Suggested, "明确的崩溃上报后台，无可见窗口且非服务".into());
    }
    // 其他第三方后台：不自动杀，交由用户在清单里手动确认。
    let in_program_files = path
        .as_deref()
        .map(|raw| {
            let p = Path::new(raw);
            program_files_dirs().iter().any(|d| p.starts_with(d))
        })
        .unwrap_or(false);
    if in_program_files {
        (CleanupClass::Confirm, "第三方常驻后台，需用户确认".into())
    } else {
        (CleanupClass::Confirm, "来源无法确认，默认不自动结束".into())
    }
}

/// 生成扫描计划。`window_pids` 是后台枚举到的可见顶层窗口进程。
pub fn build_plan(
    processes: &[ProcessBrief],
    window_pids: &HashSet<u32>,
    current_pid: u32,
    protected_pids: &HashSet<u32>,
    current_session: u32,
    service_pids: &HashSet<u32>,
) -> CleanupPlan {
    let mut plan = CleanupPlan::default();
    plan.protected_work_pids = protected_pids.iter().copied().collect();
    plan.protected_work_pids.sort_unstable();
    for p in processes {
        let has_window = window_pids.contains(&p.pid);
        // 每个进程只补查一次身份；路径与完整创建时间供清单和执行复核共用。
        // 即使 sysinfo 已给出秒级启动时间，也取完整 FILETIME，避免同秒 PID 复用。
        let identity = crate::util::process_identity(p.pid);
        let path = identity
            .as_ref()
            .map(|i| i.path.clone())
            .or_else(|| p.exe.clone());
        let creation_100ns = identity
            .as_ref()
            .map(|i| i.creation_100ns)
            .unwrap_or(0);
        let (class, reason) = classify_with_path(
            p,
            has_window,
            current_pid,
            protected_pids,
            current_session,
            service_pids,
            path.clone(),
        );
        match class {
            CleanupClass::Suggested => {
                plan.suggested_count += 1;
                plan.suggested_memory_bytes += p.memory_bytes;
            }
            CleanupClass::Confirm => plan.confirm_count += 1,
            CleanupClass::Protected => plan.protected_count += 1,
        }
        plan.items.push(CleanupItem {
            pid: p.pid,
            parent_pid: p.parent_pid,
            started_at: p.start_time_unix,
            creation_100ns,
            name: p.name.clone(),
            path,
            memory_bytes: p.memory_bytes,
            class,
            reason,
            has_window,
            session_id: p.session_id,
        });
    }
    plan.items.sort_by(|a, b| {
        let rank = |c: CleanupClass| match c {
            CleanupClass::Suggested => 0,
            CleanupClass::Confirm => 1,
            CleanupClass::Protected => 2,
        };
        rank(a.class)
            .cmp(&rank(b.class))
            .then_with(|| b.memory_bytes.cmp(&a.memory_bytes))
    });
    plan
}

/// 只保留用户明确选中的 Suggested 项；Confirm 项必须由调用方逐项加入。
pub fn selected_pids(plan: &CleanupPlan, include_confirm: bool) -> HashSet<u32> {
    plan.items
        .iter()
        .filter(|i| {
            i.class == CleanupClass::Suggested
                || (include_confirm && i.class == CleanupClass::Confirm)
        })
        .map(|i| i.pid)
        .collect()
}

/// 当前前台工作程序的关联进程：祖先、后代，以及共同祖先下的兄弟/辅助进程。
/// 只向会话内的用户进程扩展；宁可多保护，也不误杀 IDE/浏览器的崩溃上报辅助进程。
pub fn related_work_pids(processes: &[ProcessBrief], roots: &[u32]) -> HashSet<u32> {
    let mut set = HashSet::new();
    let mut ancestors: Vec<u32> = Vec::new();
    for root in roots.iter().copied().filter(|pid| *pid != 0) {
        set.insert(root);
        let mut cur = root;
        for _ in 0..6 {
            let Some(p) = processes.iter().find(|p| p.pid == cur) else {
                break;
            };
            let Some(parent) = p.parent_pid else { break };
            if parent == 0 || !set.insert(parent) {
                break;
            }
            ancestors.push(parent);
            cur = parent;
        }
    }

    // 共同祖先的直接子进程（兄弟进程）。若祖先是 explorer，这会保守地保护
    // 当前会话里由 shell 启动的用户应用，符合“不打断工作”的目标。
    for p in processes {
        if p.parent_pid.is_some_and(|pp| ancestors.contains(&pp)) {
            set.insert(p.pid);
        }
    }

    // 向下保护三层后代（渲染进程、语言服务、下载器等）。
    for _ in 0..3 {
        let mut changed = false;
        for p in processes {
            if p.parent_pid.is_some_and(|pp| set.contains(&pp)) && set.insert(p.pid) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, name: &str, exe: Option<&str>) -> ProcessBrief {
        ProcessBrief {
            pid,
            name: name.into(),
            exe: exe.map(str::to_string),
            start_time_unix: 123,
            ..Default::default()
        }
    }

    #[test]
    fn protects_critical_shell_ime_security_remote_and_work() {
        let cases = [
            p(4, "System", None),
            p(700, "lsass.exe", Some(r"C:\Windows\System32\lsass.exe")),
            p(701, "csrss.exe", Some(r"C:\Windows\System32\csrss.exe")),
            p(702, "services.exe", Some(r"C:\Windows\System32\services.exe")),
            p(703, "winlogon.exe", Some(r"C:\Windows\System32\winlogon.exe")),
            p(704, "explorer.exe", Some(r"C:\Windows\explorer.exe")),
            p(705, "ctfmon.exe", Some(r"C:\Windows\System32\ctfmon.exe")),
            p(706, "TextInputHost.exe", Some(r"C:\Windows\SystemApps\TextInputHost\TextInputHost.exe")),
            p(707, "SecurityHealthService.exe", None),
            p(708, "MsMpEng.exe", None),
            p(709, "RayLinkService.exe", None),
            p(710, "Trae CN.exe", Some(r"D:\Apps\Trae\Trae CN.exe")),
            p(711, "Argus.exe", Some(r"D:\Tools\Argus.exe")),
        ];
        for mut proc in cases {
            proc.session_id = Some(1);
            proc.start_time_unix = 123;
            let (class, _) = classify(&proc, false, 999, &HashSet::new(), 1, &HashSet::new());
            assert_eq!(class, CleanupClass::Protected, "{}", proc.name);
        }
    }

    #[test]
    fn unknown_third_party_is_confirm_not_suggested() {
        let mut proc = p(800, "mystery-helper.exe", Some(r"D:\Apps\Unknown\helper.exe"));
        proc.session_id = Some(1);
        let (class, _) = classify(&proc, false, 999, &HashSet::new(), 1, &HashSet::new());
        assert_eq!(class, CleanupClass::Confirm);
    }

    #[test]
    fn crashpad_without_window_can_be_suggested() {
        let mut proc = p(801, "crashpad_handler.exe", Some(r"D:\Apps\Chat\crashpad_handler.exe"));
        proc.session_id = Some(1);
        let (class, _) = classify(&proc, false, 999, &HashSet::new(), 1, &HashSet::new());
        assert_eq!(class, CleanupClass::Suggested);
        let (class, _) = classify(&proc, true, 999, &HashSet::new(), 1, &HashSet::new());
        assert_ne!(class, CleanupClass::Suggested);
    }

    #[test]
    fn protects_unknown_security_and_remote_names() {
        for name in ["360tray.exe", "360sd.exe", "huorong.exe", "hipsdaemon.exe", "todesk.exe", "rustdesk.exe"] {
            let mut proc = p(810, name, Some(r"C:\Program Files\Vendor\app.exe"));
            proc.session_id = Some(1);
            let (class, _) = classify(&proc, false, 999, &HashSet::new(), 1, &HashSet::new());
            assert_eq!(class, CleanupClass::Protected, "{name}");
        }
    }

    #[test]
    fn related_work_tree_includes_siblings_but_not_unrelated_apps() {
        let mut foreground = p(900, "code.exe", Some(r"D:\Apps\Code.exe"));
        foreground.parent_pid = Some(700);
        let mut sibling = p(901, "crashpad_handler.exe", Some(r"D:\Apps\crashpad.exe"));
        sibling.parent_pid = Some(700);
        let mut unrelated = p(902, "crashpad_handler.exe", Some(r"D:\Other\crashpad.exe"));
        unrelated.parent_pid = Some(777);
        let mut root = p(700, "explorer.exe", Some(r"C:\Windows\explorer.exe"));
        root.parent_pid = Some(4);
        let processes = vec![foreground, sibling, unrelated, root];
        let set = related_work_pids(&processes, &[900]);
        assert!(set.contains(&901), "同一父进程下的兄弟辅助进程必须保护");
        assert!(!set.contains(&902), "无共同祖先的进程不应被扩大保护");
    }

    #[test]
    fn dry_run_selection_never_includes_protected() {
        let processes = vec![
            p(4, "System", None),
            p(801, "crashpad_handler.exe", Some(r"D:\Apps\Chat\crashpad_handler.exe")),
            p(802, "code.exe", Some(r"D:\Apps\VSCode\Code.exe")),
        ];
        let mut processes = processes;
        for proc in &mut processes {
            proc.session_id = Some(1);
        }
        let plan = build_plan(&processes, &HashSet::new(), 999, &HashSet::new(), 1, &HashSet::new());
        let selected = selected_pids(&plan, true);
        assert!(!selected.contains(&4));
        assert!(!selected.contains(&802));
        assert!(selected.contains(&801));
    }
}
