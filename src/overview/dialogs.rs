// SPDX-License-Identifier: GPL-3.0-or-later
use super::{view::px, wide};
use std::{ffi::OsString, io, mem::size_of, os::windows::ffi::OsStringExt, path::PathBuf};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    UI::{Controls::Dialogs::*, WindowsAndMessaging::*},
};

pub(super) enum FileChoice {
    Picture,
    AllHistory,
    Cycle,
    Diagnostics,
}

pub(super) fn choose_file(hwnd: HWND, choice: FileChoice) -> io::Result<Option<PathBuf>> {
    let (title, filter, file, ext, save) = match choice {
        FileChoice::Picture => (
            "选择本地鼠标图片",
            "图片 (*.png, *.jpg, *.jpeg, *.webp)\0*.png;*.jpg;*.jpeg;*.webp\0",
            "",
            "png",
            false,
        ),
        FileChoice::AllHistory => (
            "导出全部电池历史",
            "CSV 文件 (*.csv)\0*.csv\0",
            "ATK_Battery_History.csv",
            "csv",
            true,
        ),
        FileChoice::Cycle => (
            "导出本周期脱敏数据",
            "CSV 文件 (*.csv)\0*.csv\0",
            "ATK_Pulse_Cycle_Redacted.csv",
            "csv",
            true,
        ),
        FileChoice::Diagnostics => (
            "导出脱敏诊断包",
            "ZIP 文件 (*.zip)\0*.zip\0",
            "ATK_Pulse_Diagnostic_Redacted.zip",
            "zip",
            true,
        ),
    };
    let (title, filter, ext, file) = (wide(title), wide(filter), wide(ext), wide(file));
    let mut name = vec![0u16; 32768];
    name[..file.len()].copy_from_slice(&file);
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: name.as_mut_ptr(),
        nMaxFile: name.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | OFN_DONTADDTORECENT
            | if save { 0 } else { OFN_FILEMUSTEXIST },
        lpstrDefExt: ext.as_ptr(),
        ..OPENFILENAMEW::default()
    };
    let available = unsafe {
        if save {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        }
    };
    if available != 0 {
        let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        return Ok(Some(OsString::from_wide(&name[..len]).into()));
    }
    let error = unsafe { CommDlgExtendedError() };
    if error == 0 {
        Ok(None)
    } else {
        Err(io::Error::other(format!("文件选择器错误 {error:#x}")))
    }
}

pub(super) fn choose_menu(
    hwnd: HWND,
    entries: impl IntoIterator<Item = (usize, String)>,
) -> Option<usize> {
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return None;
    }
    for (id, text) in entries {
        unsafe {
            AppendMenuW(menu, MF_STRING, id, wide(&text.replace('&', "&&")).as_ptr());
        }
    }
    let mut point = POINT::default();
    unsafe {
        GetCursorPos(&mut point);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        (cmd != 0).then_some(cmd as usize)
    }
}

pub(super) fn choose_binding(
    hwnd: HWND,
    choices: &[crate::live::observe::ModelChoice],
    bindings: &std::collections::BTreeMap<String, String>,
) -> Option<(String, Option<String>)> {
    // Keep the UI tied to the current registry list. Offline entries permit removal only.
    let mut devices = std::collections::BTreeMap::new();
    for choice in choices {
        devices.insert(choice.uid.as_str(), Some(choice));
    }
    for uid in bindings.keys() {
        devices.entry(uid.as_str()).or_insert(None);
    }
    let labels = devices.iter().enumerate().map(|(i, (&uid, choice))| {
        let short = uid
            .chars()
            .skip(uid.chars().count().saturating_sub(8))
            .collect::<String>();
        let device = choice
            .map(|c| format!("{} · {}", c.vid_pid, if c.wired { "有线" } else { "无线" }))
            .unwrap_or_else(|| "已保存".into());
        let model = bindings.get(uid).map(String::as_str).unwrap_or("待确认");
        (i + 1, format!("{device} · {short} · {model}"))
    });
    let index = choose_menu(hwnd, labels)?.checked_sub(1)?;
    let (uid, choice) = devices.into_iter().nth(index)?;
    let mut actions = Vec::new();
    if let Some(c) = choice {
        for model in &c.candidates {
            let hint = if bindings.get(uid) == Some(&model.id) {
                "（已绑定）"
            } else if c.recommended_model_id.as_deref() == Some(model.id.as_str()) {
                "（建议）"
            } else {
                ""
            };
            actions.push((
                format!(
                    "{} · {}{hint}",
                    model.name,
                    super::view::tier_label(&model.tier)
                ),
                Some(model.id.clone()),
            ));
        }
    }
    if bindings.contains_key(uid) {
        actions.push(("解除型号绑定".to_string(), None));
    }
    let selected = choose_menu(
        hwnd,
        actions
            .iter()
            .enumerate()
            .map(|(i, (text, _))| (i + 1, text.clone())),
    )?
    .checked_sub(1)?;
    Some((uid.to_string(), actions.into_iter().nth(selected)?.1))
}

const POSITION_INPUT: usize = 501;
const OK_POSITION: usize = 1;
const CANCEL_POSITION: usize = 2;

struct PositionDialog {
    original: Option<i32>,
    result: std::cell::Cell<Option<Option<i32>>>,
    input: std::cell::Cell<HWND>,
}

unsafe extern "system" fn position_proc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    if msg == WM_NCCREATE {
        let creation = unsafe { &*(l as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, creation.lpCreateParams as isize);
        }
        return 1;
    }
    let state =
        unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PositionDialog).as_ref() };
    if let Some(state) = state
        && msg == WM_COMMAND
    {
        match w & 0xffff {
            OK_POSITION => {
                let mut text = [0u16; 16];
                let len = unsafe {
                    GetWindowTextW(state.input.get(), text.as_mut_ptr(), text.len() as i32)
                };
                let text = String::from_utf16_lossy(&text[..len.max(0) as usize]);
                let selected = if text.trim().is_empty() {
                    Some(None)
                } else {
                    text.parse::<i32>()
                        .ok()
                        .filter(|n| (0..=12000).contains(n))
                        .map(Some)
                };
                if let Some(position) = selected {
                    state.result.set(Some(position));
                    unsafe {
                        DestroyWindow(hwnd);
                    }
                } else {
                    unsafe {
                        MessageBoxW(
                            hwnd,
                            wide("偏移需为 0 到 12000 之间的整数。留空可恢复自动位置。").as_ptr(),
                            wide("调整贴片位置").as_ptr(),
                            MB_OK | MB_ICONINFORMATION,
                        );
                    }
                }
                return 0;
            }
            CANCEL_POSITION => {
                unsafe {
                    DestroyWindow(hwnd);
                }
                return 0;
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

pub(super) fn choose_position(
    owner: HWND,
    original: Option<i32>,
) -> io::Result<Option<Option<i32>>> {
    use windows_sys::Win32::{
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
        },
    };
    let state = PositionDialog {
        original,
        result: std::cell::Cell::new(None),
        input: std::cell::Cell::new(std::ptr::null_mut()),
    };
    let name = wide("ATKPulseBadgeOffset");
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class = WNDCLASSW {
        hInstance: instance,
        lpszClassName: name.as_ptr(),
        lpfnWndProc: Some(position_proc),
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        hbrBackground: (windows_sys::Win32::Graphics::Gdi::COLOR_WINDOW + 1) as _,
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0
        && unsafe { windows_sys::Win32::Foundation::GetLastError() }
            != windows_sys::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS
    {
        return Err(io::Error::last_os_error());
    }
    let dpi = unsafe { GetDpiForWindow(owner) }.max(96);
    let fonts = super::fonts::Fonts::new(dpi)?;
    let p = |n| px(n, dpi);
    let mut parent = RECT::default();
    unsafe {
        GetWindowRect(owner, &mut parent);
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            name.as_ptr(),
            wide("调整贴片位置").as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            parent.left + p(100),
            parent.top + p(100),
            p(370),
            p(172),
            owner,
            std::ptr::null_mut(),
            instance,
            (&state as *const PositionDialog).cast(),
        )
    };
    if hwnd.is_null() {
        return Err(io::Error::last_os_error());
    }
    let initial = state.original.map(|v| v.to_string()).unwrap_or_default();
    let controls = [
        (
            "STATIC",
            "水平偏移（逻辑像素，留空恢复自动）",
            WS_CHILD | WS_VISIBLE,
            0,
            (14, 14, 332, 22),
        ),
        (
            "EDIT",
            initial.as_str(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_NUMBER as u32,
            POSITION_INPUT,
            (14, 45, 332, 25),
        ),
        (
            "BUTTON",
            "保存",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            OK_POSITION,
            (178, 88, 80, 27),
        ),
        (
            "BUTTON",
            "取消",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            CANCEL_POSITION,
            (266, 88, 80, 27),
        ),
    ];
    for (class, text, style, id, (x, y, w, h)) in controls {
        match super::view::child(hwnd, instance, class, text, style, id) {
            Ok(child) => {
                unsafe {
                    MoveWindow(child, p(x), p(y), p(w), p(h), 0);
                    SendMessageW(
                        child,
                        WM_SETFONT,
                        match id {
                            OK_POSITION => fonts.primary,
                            0 => fonts.body,
                            _ => fonts.control,
                        } as usize,
                        0,
                    );
                }
                if id == POSITION_INPUT {
                    state.input.set(child);
                }
            }
            Err(e) => {
                unsafe {
                    DestroyWindow(hwnd);
                }
                return Err(e);
            }
        }
    }
    unsafe {
        EnableWindow(owner, 0);
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetFocus(state.input.get());
        let mut message = MSG::default();
        while IsWindow(hwnd) != 0 {
            let read = GetMessageW(&mut message, std::ptr::null_mut(), 0, 0);
            if read <= 0 {
                if read == 0 {
                    PostQuitMessage(message.wParam as i32);
                }
                break;
            }
            if IsDialogMessageW(hwnd, &message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
        EnableWindow(owner, 1);
        SetForegroundWindow(owner);
    }
    Ok(state.result.get())
}
