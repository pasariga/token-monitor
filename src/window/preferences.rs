use super::*;
use windows_sys::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};

const CLASS: &str = "TokenMonitor.Preferences";
const SAVE: usize = 1;
const CANCEL: usize = 2;
const THEME: usize = 101;
const MATERIAL: usize = 102;
const OPACITY: usize = 103;
const PERIOD: usize = 104;
const INTERVAL: usize = 105;
const FULL: usize = 106;
const TOPMOST: usize = 107;
const TASKBAR: usize = 108;
const STARTUP: usize = 109;
const LOW_RESOURCE: usize = 110;
const SNAP: usize = 111;
const EXIT_ON_CLOSE: usize = 112;
const CLIENT_FIRST: usize = 113;
const MODEL: usize = 117;
const OPENCODE_SCOPE: usize = 118;

const OPACITIES: [u8; 5] = [82, 88, 92, 96, 100];
const INTERVALS: [u32; 5] = [30, 60, 120, 300, 600];

pub(super) unsafe fn show(widget: HWND, state: &State) {
    unsafe {
        let existing = state.preferences.get();
        if !existing.is_null() {
            restore(existing);
            return;
        }
        let class = wide(CLASS);
        let instance = GetModuleHandleW(null());
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..mem::zeroed()
        });
        let dpi = state.dpi.get();
        let style = WS_CAPTION | WS_SYSMENU;
        let ex = WS_EX_TOOLWINDOW | WS_EX_CONTROLPARENT;
        let mut size = RECT {
            left: 0,
            top: 0,
            right: px(384, dpi),
            bottom: px(538, dpi),
        };
        AdjustWindowRectExForDpi(&mut size, style, 0, ex, dpi);
        let mut monitor = mem::zeroed::<MONITORINFO>();
        monitor.cbSize = mem::size_of::<MONITORINFO>() as u32;
        let display = MonitorFromWindow(widget, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(display, &mut monitor);
        let work = monitor.rcWork;
        let width = size.right - size.left;
        let height = size.bottom - size.top;
        let x = work.left + (work.right - work.left - width).max(0) / 2;
        let y = work.top + (work.bottom - work.top - height).max(0) / 2;
        let hwnd = CreateWindowExW(
            ex,
            class.as_ptr(),
            wide("Token Monitor 设置").as_ptr(),
            style,
            x,
            y,
            width,
            height,
            null_mut(),
            null_mut(),
            instance,
            widget.cast(),
        );
        if !hwnd.is_null() {
            state.preferences.set(hwnd);
            ShowWindow(hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(hwnd);
            SetFocus(GetDlgItem(hwnd, THEME as i32));
        }
    }
}

unsafe fn control(
    parent: HWND,
    class: &str,
    title: &str,
    id: usize,
    style: u32,
    bounds: (i32, i32, i32, i32),
    dpi: u32,
) -> HWND {
    unsafe {
        let (x, y, w, h) = bounds;
        let control = CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide(title).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            px(x, dpi),
            px(y, dpi),
            px(w, dpi),
            px(h, dpi),
            parent,
            id as HMENU,
            GetModuleHandleW(null()),
            null(),
        );
        let font = GetWindowLongPtrW(parent, GWLP_USERDATA);
        SendMessageW(control, WM_SETFONT, font as usize, 0);
        control
    }
}

unsafe fn populate(parent: HWND, state: &State) {
    unsafe {
        let dpi = GetDpiForWindow(parent).max(96);
        let font = make_font(px(14, dpi), 400, ANTIALIASED_QUALITY);
        SetWindowLongPtrW(parent, GWLP_USERDATA, font as isize);
        let settings = state.settings.borrow();
        let combo = |id, title, y, options: &[&str], selected| {
            control(parent, "STATIC", title, 0, 0, (20, y + 4, 134, 24), dpi);
            let input = control(
                parent,
                "COMBOBOX",
                "",
                id,
                CBS_DROPDOWNLIST as u32 | WS_TABSTOP | WS_VSCROLL,
                (156, y, 203, 150),
                dpi,
            );
            for item in options {
                SendMessageW(input, CB_ADDSTRING, 0, wide(item).as_ptr() as isize);
            }
            SendMessageW(input, CB_SETCURSEL, selected, 0);
        };
        combo(
            THEME,
            "主题",
            16,
            &["浅色", "深色", "跟随系统"],
            settings.theme as usize,
        );
        combo(
            MATERIAL,
            "背景效果",
            52,
            &["轻量透明", "Acrylic 模糊", "Mica 云母"],
            settings.material as usize,
        );
        combo(
            OPACITY,
            "轻量模式不透明度",
            88,
            &["82%", "88%", "92%", "96%", "100%"],
            OPACITIES
                .iter()
                .position(|&value| value == settings.opacity)
                .unwrap_or(2),
        );
        combo(
            PERIOD,
            "启动时统计周期",
            124,
            &Period::LABELS,
            settings.period as usize,
        );
        combo(
            INTERVAL,
            "刷新间隔",
            160,
            &["30 秒", "60 秒", "2 分钟", "5 分钟", "10 分钟"],
            INTERVALS
                .iter()
                .position(|&value| value == settings.interval)
                .unwrap_or(1),
        );
        let check = |id, name, checked, x, y| {
            let input = control(
                parent,
                "BUTTON",
                name,
                id,
                BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
                (x, y, 176, 26),
                dpi,
            );
            SendMessageW(
                input,
                BM_SETCHECK,
                if checked { BST_CHECKED } else { BST_UNCHECKED } as usize,
                0,
            );
        };
        check(FULL, "默认显示完整数字", settings.full_numbers, 20, 204);
        check(TOPMOST, "窗口置顶", settings.topmost, 196, 204);
        check(TASKBAR, "隐藏任务栏图标", settings.hide_taskbar, 20, 235);
        check(STARTUP, "开机启动", state.startup.get(), 196, 235);
        check(
            LOW_RESOURCE,
            "自动低资源模式",
            settings.low_resource,
            20,
            266,
        );
        check(SNAP, "拖动时贴边吸附", settings.snap_edges, 196, 266);
        check(
            EXIT_ON_CLOSE,
            "关闭时退出程序",
            settings.exit_on_close,
            20,
            297,
        );
        for (i, label) in ["Codex", "Antigravity", "Claude Code", "Gemini CLI"]
            .into_iter()
            .enumerate()
        {
            check(
                CLIENT_FIRST + i,
                label,
                settings.clients_visible[i],
                if i % 2 == 0 { 20 } else { 196 },
                335 + 31 * (i as i32 / 2),
            );
        }
        let screen = state.screen.borrow();
        let mut labels: Vec<&str> = vec!["全部模型", "未知模型"];
        labels.extend(
            screen
                .data
                .models
                .keys()
                .map(String::as_str)
                .filter(|key| !key.is_empty()),
        );
        if let Some(model) = settings
            .model
            .as_deref()
            .filter(|m| !m.is_empty() && !labels.contains(m))
        {
            labels.push(model);
        }
        let selected = match settings.model.as_deref() {
            Some("") => 1,
            Some(model) => labels.iter().position(|name| *name == model).unwrap_or(0),
            None => 0,
        };
        combo(MODEL, "四源模型筛选", 410, &labels, selected);
        let opencode_scope = control(
            parent,
            "BUTTON",
            "独立显示 OpenCode（仅保留数据）",
            OPENCODE_SCOPE,
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
            (20, 449, 339, 26),
            dpi,
        );
        SendMessageW(
            opencode_scope,
            BM_SETCHECK,
            if settings.opencode_scope {
                BST_CHECKED
            } else {
                BST_UNCHECKED
            } as usize,
            0,
        );
        control(
            parent,
            "BUTTON",
            "取消",
            CANCEL,
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            (197, 490, 74, 28),
            dpi,
        );
        control(
            parent,
            "BUTTON",
            "保存",
            SAVE,
            BS_DEFPUSHBUTTON as u32 | WS_TABSTOP,
            (285, 490, 74, 28),
            dpi,
        );
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        STATE.with(|cell| {
            let Some(state) = cell.get() else {
                return DefWindowProcW(hwnd, msg, w, l);
            };
            match msg {
                WM_CREATE => {
                    populate(hwnd, state);
                    0
                }
                WM_COMMAND => {
                    match w & 0xffff {
                        SAVE => {
                            save_changes(hwnd, state);
                        }
                        CANCEL => {
                            DestroyWindow(hwnd);
                        }
                        _ => (),
                    }
                    0
                }
                WM_CLOSE => {
                    DestroyWindow(hwnd);
                    0
                }
                WM_DESTROY => {
                    state.preferences.set(null_mut());
                    let font = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as HFONT;
                    if !font.is_null() {
                        DeleteObject(font);
                    }
                    0
                }
                _ => DefWindowProcW(hwnd, msg, w, l),
            }
        })
    }
}

unsafe fn save_changes(hwnd: HWND, state: &State) {
    unsafe {
        let selected = |id| SendDlgItemMessageW(hwnd, id as i32, CB_GETCURSEL, 0, 0) as usize;
        let checked =
            |id| SendDlgItemMessageW(hwnd, id as i32, BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
        let widget = state.widget.get();
        if widget.is_null() {
            return;
        }
        let startup = checked(STARTUP);
        if startup != state.startup.get() {
            if !set_startup(startup) {
                MessageBoxW(
                    hwnd,
                    wide("无法保存开机启动设置。").as_ptr(),
                    wide(PANEL).as_ptr(),
                    MB_OK | MB_ICONWARNING,
                );
                return;
            }
            state.startup.set(startup);
        }
        let new_topmost = checked(TOPMOST);
        let (topmost_changed, collector_changed) = {
            let mut settings = state.settings.borrow_mut();
            let interval = INTERVALS
                .get(selected(INTERVAL))
                .copied()
                .unwrap_or(settings.interval);
            let low_resource = checked(LOW_RESOURCE);
            let collector_changed =
                settings.interval != interval || settings.low_resource != low_resource;
            let topmost_changed = settings.topmost != new_topmost;
            settings.theme = [Theme::Light, Theme::Dark, Theme::System]
                .get(selected(THEME))
                .copied()
                .unwrap_or(settings.theme);
            settings.material = [Material::Tint, Material::Acrylic, Material::Mica]
                .get(selected(MATERIAL))
                .copied()
                .unwrap_or(settings.material);
            settings.opacity = OPACITIES
                .get(selected(OPACITY))
                .copied()
                .unwrap_or(settings.opacity);
            settings.period = Period::ALL
                .get(selected(PERIOD))
                .copied()
                .unwrap_or(settings.period);
            settings.interval = interval;
            settings.low_resource = low_resource;
            settings.full_numbers = checked(FULL);
            settings.topmost = new_topmost;
            settings.hide_taskbar = checked(TASKBAR);
            settings.snap_edges = checked(SNAP);
            settings.exit_on_close = checked(EXIT_ON_CLOSE);
            settings.clients_visible = std::array::from_fn(|i| checked(CLIENT_FIRST + i));
            settings.opencode_scope = checked(OPENCODE_SCOPE);
            let model_index = selected(MODEL);
            settings.model = match model_index {
                0 => None,
                1 => Some(String::new()),
                index => {
                    let length = SendDlgItemMessageW(hwnd, MODEL as i32, CB_GETLBTEXTLEN, index, 0);
                    if (1..=120).contains(&length) {
                        let mut label = vec![0u16; length as usize + 1];
                        SendDlgItemMessageW(
                            hwnd,
                            MODEL as i32,
                            CB_GETLBTEXT,
                            index,
                            label.as_mut_ptr() as isize,
                        );
                        String::from_utf16(&label[..length as usize]).ok()
                    } else {
                        settings.model.clone()
                    }
                }
            };
            state.runtime.interval.store(interval, Ordering::Relaxed);
            state
                .runtime
                .low_resource
                .store(low_resource, Ordering::Relaxed);
            save(&settings);
            (topmost_changed, collector_changed)
        };
        state.full_override.set(false);
        if topmost_changed {
            set_topmost(widget, new_topmost);
        }
        apply_visual(widget, state);
        if collector_changed {
            let _ = state.sender.send(Command::Settings);
        }
        InvalidateRect(widget, null(), 0);
        DestroyWindow(hwnd);
    }
}
