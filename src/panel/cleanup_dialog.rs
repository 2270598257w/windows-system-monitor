//! 一键清理的可选清单。
//!
//! 只展示“建议结束”和“需确认”两项；受保护项不可勾选。建议项默认勾选，
//! 需确认项（包括有窗口的应用）默认不选。用户可以逐项取消或展开确认。

use std::collections::HashSet;
use std::mem::size_of;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    ICC_LISTVIEW_CLASSES, INITCOMMONCONTROLSEX, LVCF_TEXT, LVCF_WIDTH, LVCOLUMNW, LVIF_STATE,
    LVIF_TEXT, LVITEMW, LVM_GETITEMSTATE, LVM_INSERTCOLUMNW, LVM_INSERTITEMW,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMSTATE, LVM_SETITEMTEXTW, LVN_ITEMCHANGED,
    LVN_ITEMCHANGING,
    LVS_EX_CHECKBOXES, LVS_EX_FULLROWSELECT, LVS_REPORT, LVS_SINGLESEL, LVIS_STATEIMAGEMASK,
    NMHDR, NMLISTVIEW, WC_BUTTONW, WC_LISTVIEWW, WC_STATICW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, GetDlgItem, GetMessageW, GetWindowLongPtrW, HWND_TOP, IDYES, IsDialogMessageW,
    IsWindow, LoadCursorW, LoadIconW, IDC_ARROW, IDI_APPLICATION, MB_ICONWARNING, MB_YESNO,
    MessageBoxW, MSG, PostQuitMessage, RegisterClassExW, SendMessageW, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, SW_SHOW, TranslateMessage, WNDCLASSEXW, WM_COMMAND, WM_CREATE,
    WM_DESTROY, WM_NOTIFY, WM_QUIT, WM_SIZE, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_CLIENTEDGE, WS_EX_TOPMOST, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

use crate::cleanup::{CleanupClass, CleanupItem, CleanupPlan};
use crate::panel::power::wide_nul;

const CLASS: &str = "SysMonCleanupDialog";
const ID_LIST: usize = 1001;
const ID_OK: usize = 1002;
const ID_CANCEL: usize = 1003;
const ID_SELECT_SAFE: usize = 1004;
const ID_SELECT_NONE: usize = 1005;

struct DialogState {
    plan: CleanupPlan,
    /// ListView 行号 -> plan.items 下标（只含 Suggested / Confirm）。
    row_item: Vec<usize>,
    list: HWND,
    /// 当前勾选的 PID；随 LVN_ITEMCHANGED 同步，取消时也能还原用户实际选择。
    checked: HashSet<u32>,
    result: Option<HashSet<u32>>,
    font: usize,
}

/// 清单结果：确认执行 / 取消（附用户实际勾选集合）。
pub enum ModalOutcome {
    Confirmed(HashSet<u32>),
    Cancelled(HashSet<u32>),
}

unsafe fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    SendMessageW(hwnd, msg, w, l)
}

unsafe fn set_checked(list: HWND, row: i32, checked: bool) {
    let mut item = LVITEMW {
        mask: LVIF_STATE,
        iItem: row,
        state: if checked { 0x2000 } else { 0x1000 }, // INDEXTOSTATEIMAGEMASK(2/1)
        stateMask: LVIS_STATEIMAGEMASK,
        ..Default::default()
    };
    send(
        list,
        LVM_SETITEMSTATE,
        row as usize,
        &mut item as *mut LVITEMW as isize,
    );
}

unsafe fn insert_row(list: HWND, row: i32, first: &[u16]) {
    let mut text = first.to_vec();
    let mut item = LVITEMW {
        mask: LVIF_TEXT,
        iItem: row,
        iSubItem: 0,
        pszText: text.as_mut_ptr(),
        cchTextMax: first.len() as i32,
        ..Default::default()
    };
    send(
        list,
        LVM_INSERTITEMW,
        0,
        &mut item as *mut LVITEMW as isize,
    );
}

unsafe fn set_subitem(list: HWND, row: i32, col: i32, text: &mut [u16]) {
    let mut item = LVITEMW {
        mask: LVIF_TEXT,
        iItem: row,
        iSubItem: col,
        pszText: text.as_mut_ptr(),
        cchTextMax: text.len() as i32,
        ..Default::default()
    };
    send(
        list,
        LVM_SETITEMTEXTW,
        row as usize,
        &mut item as *mut LVITEMW as isize,
    );
}

fn short_path(path: Option<&str>, max: usize) -> String {
    let Some(path) = path else {
        return "路径未知".into();
    };
    if path.chars().count() <= max {
        return path.to_string();
    }
    let tail: String = path.chars().rev().take(max.saturating_sub(3)).collect::<String>();
    format!("…{}", tail.chars().rev().collect::<String>())
}

unsafe fn build_list(state: &mut DialogState) {
    let list = state.list;
    send(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, (LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT) as isize);

    let columns = [("进程", 180), ("分类", 104), ("内存", 78), ("路径 / 保护原因", 430)];
    for (i, (name, width)) in columns.iter().enumerate() {
        let mut text = wide_nul(name);
        let mut col = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH,
            cx: *width,
            pszText: text.as_mut_ptr(),
            ..Default::default()
        };
        send(
            list,
            LVM_INSERTCOLUMNW,
            i,
            &mut col as *mut LVCOLUMNW as isize,
        );
    }

    for (row, item_index) in state.row_item.iter().enumerate() {
        let item: &CleanupItem = &state.plan.items[*item_index];
        let first = wide_nul(&item.name);
        insert_row(list, row as i32, &first);

        let class = match item.class {
            CleanupClass::Suggested => "建议",
            CleanupClass::Confirm => "需确认·不执行",
            CleanupClass::Protected => "受保护",
        };
        let mem = if item.memory_bytes >= 1024 * 1024 {
            format!("{:.0} MB", item.memory_bytes as f64 / 1_048_576.0)
        } else {
            format!("{:.0} KB", item.memory_bytes as f64 / 1024.0)
        };
        let detail = if item.path.is_some() {
            format!("{} · {}", short_path(item.path.as_deref(), 64), item.reason)
        } else {
            item.reason.clone()
        };
        for (col, value) in [(1, class.to_string()), (2, mem), (3, detail)] {
            let mut text = wide_nul(&value);
            set_subitem(list, row as i32, col, &mut text);
        }
        set_checked(list, row as i32, item.class == CleanupClass::Suggested);
        if item.class == CleanupClass::Suggested {
            state.checked.insert(item.pid);
        }
    }
}

unsafe fn selected_pids(state: &DialogState) -> HashSet<u32> {
    // 以控件里的实际勾选状态为准：程序化勾选（仅选建议项 / 全部不选）即使没有触发
    // LVN_ITEMCHANGED，执行集合也必须和用户看到的复选框一致。
    // 没有真实控件时（单元测试）退回 checked 集合。
    // 另外只允许 Suggested 进入执行集合；Confirm 行即使被程序化勾选也不会生效。
    let live = !state.list.is_null() && IsWindow(state.list) != 0;
    let mut out = HashSet::new();
    for (row, idx) in state.row_item.iter().enumerate() {
        let item = &state.plan.items[*idx];
        if item.class != CleanupClass::Suggested {
            continue;
        }
        let checked = if live {
            let bits = send(
                state.list,
                LVM_GETITEMSTATE,
                row,
                LVIS_STATEIMAGEMASK as isize,
            );
            bits & 0x2000 != 0
        } else {
            state.checked.contains(&item.pid)
        };
        if checked {
            out.insert(item.pid);
        }
    }
    out
}

unsafe fn layout_controls(hwnd: HWND) {
    let mut rc = RECT::default();
    if GetClientRect(hwnd, &mut rc) == 0 {
        return;
    }
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    let margin = 12;
    let button_h = 30;
    let button_w = 110;
    let list_h = (h - 108).max(120);
    if let Some(list) = child(hwnd, ID_LIST) {
        SetWindowPos(list, HWND_TOP, margin, 42, w - margin * 2, list_h, 0x0004);
    }
    let y = h - 46;
    let mut x = w - margin - button_w;
    for id in [ID_OK, ID_CANCEL] {
        if let Some(btn) = child(hwnd, id) {
            SetWindowPos(btn, HWND_TOP, x, y, button_w, button_h, 0x0004);
        }
        x -= button_w + 8;
    }
    if let Some(btn) = child(hwnd, ID_SELECT_SAFE) {
        SetWindowPos(btn, HWND_TOP, margin, y, 118, button_h, 0x0004);
    }
    if let Some(btn) = child(hwnd, ID_SELECT_NONE) {
        SetWindowPos(btn, HWND_TOP, margin + 126, y, 96, button_h, 0x0004);
    }
}

unsafe fn child(parent: HWND, id: usize) -> Option<HWND> {
    let h = GetDlgItem(parent, id as i32);
    if h.is_null() { None } else { Some(h) }
}

unsafe fn create_control(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: u32,
    id: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> HWND {
    let hinst = GetModuleHandleW(null_mut());
    let text = wide_nul(text);
    CreateWindowExW(
        0,
        class,
        text.as_ptr(),
        (WS_CHILD | WS_VISIBLE | style) as u32,
        x,
        y,
        w,
        h,
        parent,
        id as *mut core::ffi::c_void,
        hinst,
        null_mut(),
    )
}

type PCWSTR = *const u16;

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(l as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW);
            let state = cs.lpCreateParams as *mut DialogState;
            SetWindowLongPtrW(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA, state as isize);
            let st = &mut *state;

            create_control(hwnd, WC_STATICW,
                "建议项可勾选/取消；需确认项仅展示，本版本不执行。受保护项不在列表。",
                0, 0, 12, 12, 780, 24);

            st.list = create_control(hwnd, WC_LISTVIEWW, "", WS_BORDER | WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL,
                ID_LIST, 12, 42, 720, 380);
            // WS_EX_CLIENTEDGE 是扩展样式，不能混进普通 style；补上真正的 3D 边框。
            let ex = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(st.list, windows_sys::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE);
            windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(st.list, windows_sys::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE, ex | WS_EX_CLIENTEDGE as isize);
            SendMessageW(st.list, windows_sys::Win32::UI::WindowsAndMessaging::WM_SETFONT, st.font, 1);

            create_control(hwnd, WC_BUTTONW,
                "仅选建议项", WS_TABSTOP, ID_SELECT_SAFE, 12, 440, 118, 30);
            create_control(hwnd, WC_BUTTONW,
                "全部不选", WS_TABSTOP, ID_SELECT_NONE, 138, 440, 96, 30);
            create_control(hwnd, WC_BUTTONW,
                "结束所选进程", WS_TABSTOP, ID_OK, 500, 440, 110, 30);
            create_control(hwnd, WC_BUTTONW,
                "取消", WS_TABSTOP, ID_CANCEL, 618, 440, 110, 30);

            build_list(st);
            layout_controls(hwnd);
            0
        }
        WM_SIZE => {
            layout_controls(hwnd);
            0
        }
        WM_COMMAND => {
            let id = (w & 0xFFFF) as usize;
            let code = ((w >> 16) & 0xFFFF) as u32;
            if code == BN_CLICKED || id == IDOK || id == IDCANCEL {
                let state_ptr = GetWindowLongPtrW(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA) as *mut DialogState;
                if !state_ptr.is_null() {
                    let state = &mut *state_ptr;
                    match id {
                        ID_OK | IDOK => {
                            let selected = selected_pids(state);
                            if selected.is_empty() {
                                let prompt = wide_nul(
                                    "当前没有勾选可执行的建议项。\n\n“需确认”项本版本不执行；若需要，请先在清单中等待或换用建议项。",
                                );
                                let title = wide_nul("一键清理");
                                MessageBoxW(hwnd, prompt.as_ptr(), title.as_ptr(), 0);
                                return 0;
                            }
                            let prompt = wide_nul(&format!(
                                "将结束 {} 个勾选的建议项。\n\n“需确认”项本版本不会执行；系统服务、会话外进程、前台工作树和受保护程序会被拒绝。\n\n确定继续吗？",
                                selected.len()
                            ));
                            let title = wide_nul("二次确认");
                            if MessageBoxW(hwnd, prompt.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONWARNING) == IDYES
                            {
                                state.result = Some(selected);
                                DestroyWindow(hwnd);
                            }
                        }
                        ID_CANCEL | IDCANCEL => {
                            DestroyWindow(hwnd);
                        }
                        ID_SELECT_SAFE => {
                            // 程序化改勾选时同步维护 checked，取消时的审计才不会和界面不一致。
                            state.checked.clear();
                            for (row, idx) in state.row_item.iter().enumerate() {
                                let item = &state.plan.items[*idx];
                                let suggested = item.class == CleanupClass::Suggested;
                                set_checked(state.list, row as i32, suggested);
                                if suggested {
                                    state.checked.insert(item.pid);
                                }
                            }
                        }
                        ID_SELECT_NONE => {
                            for row in 0..state.row_item.len() as i32 {
                                set_checked(state.list, row, false);
                            }
                            state.checked.clear();
                        }
                        _ => {}
                    }
                }
            }
            0
        }
        WM_NOTIFY => {
            let hdr = &*(l as *const NMHDR);
            if hdr.idFrom == ID_LIST {
                let state_ptr = GetWindowLongPtrW(
                    hwnd,
                    windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                ) as *mut DialogState;
                if state_ptr.is_null() {
                    return 0;
                }
                let state = &mut *state_ptr;
                let nmlv = &*(l as *const NMLISTVIEW);
                let row = nmlv.iItem;
                let new_checked = (nmlv.uNewState & LVIS_STATEIMAGEMASK) == 0x2000;
                let old_checked = (nmlv.uOldState & LVIS_STATEIMAGEMASK) == 0x2000;
                if row >= 0 {
                    if hdr.code == LVN_ITEMCHANGING && new_checked && !old_checked {
                        // 需确认项不可勾选，避免“勾选了却不会执行”的误导。
                        if let Some(idx) = state.row_item.get(row as usize) {
                            if state.plan.items[*idx].class != CleanupClass::Suggested {
                                return 1;
                            }
                        }
                    }
                    if hdr.code == LVN_ITEMCHANGED && new_checked != old_checked {
                        if let Some(idx) = state.row_item.get(row as usize) {
                            let pid = state.plan.items[*idx].pid;
                            if new_checked {
                                state.checked.insert(pid);
                            } else {
                                state.checked.remove(&pid);
                            }
                        }
                    }
                }
            }
            0
        }
        WM_DESTROY => {
            let state_ptr = GetWindowLongPtrW(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA) as *mut DialogState;
            if !state_ptr.is_null() {
                // Box 的所有权在 show_modal 中回收；这里只清除窗口关联。
                SetWindowLongPtrW(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA, 0);
            }
            // 不能 PostQuitMessage：那会把 WM_QUIT 留给面板主消息循环，导致清理后退出面板。
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

const IDOK: usize = 1;
const IDCANCEL: usize = 2;

/// 模态显示清单；返回用户确认执行或取消（附实际勾选集合）。
pub fn show_modal(plan: &CleanupPlan) -> ModalOutcome {
    let mut icc = INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_LISTVIEW_CLASSES,
    };
    unsafe { windows_sys::Win32::UI::Controls::InitCommonControlsEx(&mut icc) };

    let row_item: Vec<usize> = plan
        .items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.class != CleanupClass::Protected)
        .map(|(idx, _)| idx)
        .collect();
    if row_item.is_empty() {
        return ModalOutcome::Cancelled(HashSet::new());
    }

    let hinst = unsafe { GetModuleHandleW(null_mut()) };
    let class = wide_nul(CLASS);
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst,
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hIcon: unsafe { LoadIconW(null_mut(), IDI_APPLICATION) },
        hbrBackground: (windows_sys::Win32::Graphics::Gdi::COLOR_WINDOW as usize + 1)
            as *mut core::ffi::c_void,
        lpszClassName: class.as_ptr(),
        ..Default::default()
    };
    unsafe { RegisterClassExW(&wc) };

    let mut state = Box::new(DialogState {
        plan: plan.clone(),
        row_item,
        list: null_mut(),
        checked: HashSet::new(),
        result: None,
        font: 0,
    });
    let state_ptr = &mut *state as *mut DialogState;
    let title = wide_nul("一键清理 · 可选清单");
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            class.as_ptr(),
            title.as_ptr(),
            (WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN) as u32,
            0x8000_0000u32 as i32, // CW_USEDEFAULT
            0x8000_0000u32 as i32,
            840,
            540,
            null_mut(),
            null_mut(),
            hinst,
            state_ptr as *mut core::ffi::c_void,
        )
    };
    if hwnd.is_null() {
        return ModalOutcome::Cancelled(state.checked.clone());
    }
    unsafe { ShowWindow(hwnd, SW_SHOW) };

    let mut msg = MSG::default();
    let mut quit_received = false;
    unsafe {
        loop {
            // GetMessage 取到 WM_QUIT 时返回 0，但 msg.message 仍是 WM_QUIT，
            // 必须显式识别并重投，否则面板主循环永远收不到退出消息。
            let ret = GetMessageW(&mut msg, null_mut(), 0, 0);
            if ret <= 0 {
                if ret == 0 && msg.message == WM_QUIT {
                    quit_received = true;
                }
                break;
            }
            if IsDialogMessageW(hwnd, &mut msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if IsWindow(hwnd) == 0 {
                break;
            }
        }
        if quit_received {
            PostQuitMessage(0);
        }
        // 退出路径下对话框可能仍然存在，必须销毁并解除 USERDATA，
        // 否则 show_modal 返回后 Box 释放，窗口仍持有悬垂指针。
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
        SetWindowLongPtrW(
            hwnd,
            windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            0,
        );
    }
    match state.result.take() {
        Some(selected) => ModalOutcome::Confirmed(selected),
        None => ModalOutcome::Cancelled(state.checked.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup::{CleanupClass, CleanupItem, CleanupPlan};

    fn item(pid: u32, class: CleanupClass) -> CleanupItem {
        CleanupItem {
            pid,
            parent_pid: None,
            started_at: 1,
            creation_100ns: 1,
            name: format!("p{pid}.exe"),
            path: Some(format!(r"D:\Apps\p{pid}.exe")),
            memory_bytes: 1024,
            class,
            reason: "test".into(),
            has_window: false,
            session_id: Some(1),
        }
    }

    #[test]
    fn confirm_and_protected_never_enter_execution_set() {
        let plan = CleanupPlan {
            items: vec![
                item(11, CleanupClass::Suggested),
                item(12, CleanupClass::Confirm),
                item(13, CleanupClass::Protected),
            ],
            ..Default::default()
        };
        let state = DialogState {
            plan,
            row_item: vec![0, 1],
            list: std::ptr::null_mut(),
            // 模拟“程序化勾选了全部行”：只有 Suggested 能真正进入执行集合。
            checked: HashSet::from([11, 12, 13]),
            result: None,
            font: 0,
        };
        let selected = unsafe { selected_pids(&state) };
        assert_eq!(selected, HashSet::from([11]));
    }
}
