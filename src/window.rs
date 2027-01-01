use crate::{
    collector::{Collector, Coverage, Snapshot, Sources, Usage, needs_scan},
    data_dir,
};
mod preferences;
mod widget;
use chrono::Local;
use notify::{RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, OnceCell, RefCell},
    ffi::OsStr,
    fs, mem,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};
use widget::{Period, apply_visual, make_font, paint};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{LibraryLoader::*, Registry::*, SystemInformation::*, Threading::*},
    UI::{HiDpi::*, Input::KeyboardAndMouse::SetFocus, Shell::*, WindowsAndMessaging::*},
};

const WIDTH: i32 = 356;
const HEIGHT: i32 = 280;
const PANEL: &str = "Token Monitor";
const TRAY: u32 = WM_APP + 1;
const UPDATED: u32 = WM_APP + 2;
const LOW_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const LOW_INTERVAL: Duration = Duration::from_secs(10);
const RESCAN: Duration = Duration::from_secs(900);
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const SYSTEM_THEME: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
enum Theme {
    Light,
    #[default]
    Dark,
    System,
}

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
enum Material {
    #[default]
    Tint,
    Acrylic,
    Mica,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    location: Option<(i32, i32)>,
    theme: Theme,
    topmost: bool,
    exit_on_close: bool,
    paused: bool,
    material: Material,
    opacity: u8,
    period: Period,
    full_numbers: bool,
    hide_taskbar: bool,
    interval: u32,
    low_resource: bool,
    snap_edges: bool,
    clients_visible: [bool; 4],
    model: Option<String>,
    // Independent retained-only scope; old four-source preferences stay intact.
    opencode_scope: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            location: None,
            theme: Theme::Dark,
            topmost: false,
            exit_on_close: false,
            paused: false,
            material: Material::Tint,
            opacity: 92,
            period: Period::Today,
            full_numbers: false,
            hide_taskbar: true,
            interval: 60,
            low_resource: true,
            snap_edges: true,
            clients_visible: [true; 4],
            model: None,
            opencode_scope: false,
        }
    }
}

struct Runtime {
    paused: AtomicBool,
    stopping: AtomicBool,
    low_resource: AtomicBool,
    interval: AtomicU32,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Status {
    #[default]
    Importing,
    Updated,
    Manual,
    Low,
    Error,
}

#[derive(Clone, Default, Eq, PartialEq)]
struct Screen {
    data: Snapshot,
    status: Status,
    updated: String,
}

enum Command {
    Refresh,
    Settings,
    Stop,
}

struct State {
    settings: RefCell<Settings>,
    screen: RefCell<Screen>,
    received: Arc<Mutex<Screen>>,
    sender: Sender<Command>,
    runtime: Arc<Runtime>,
    taskbar: u32,
    tray_ok: Cell<bool>,
    dpi: Cell<u32>,
    icon: HICON,
    startup: Cell<bool>,
    widget: Cell<HWND>,
    preferences: Cell<HWND>,
    full_override: Cell<bool>,
    glass: Cell<bool>,
    opencode_configured: bool,
}

thread_local! {
    static STATE: OnceCell<State> = const { OnceCell::new() };
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

pub fn run() {
    unsafe {
        let no = wide("Local\\TokenMonitor.Native");
        let mutex = CreateMutexW(null(), 0, no.as_ptr());
        if mutex.is_null() {
            return;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let class = wide("TokenMonitor.Window");
            let existing = FindWindowW(class.as_ptr(), null());
            if !existing.is_null() {
                restore(existing);
            }
            CloseHandle(mutex);
            return;
        }
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let dir = data_dir();
        let settings: Settings = fs::read(dir.join("settings.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let (sender, receiver) = mpsc::channel();
        let runtime = Arc::new(Runtime {
            paused: AtomicBool::new(settings.paused),
            stopping: AtomicBool::new(false),
            low_resource: AtomicBool::new(settings.low_resource),
            interval: AtomicU32::new(settings.interval.clamp(30, 600)),
        });
        let shared = Arc::new(Mutex::new(Screen::default()));
        let icon = make_icon();
        let class = wide("TokenMonitor.Window");
        let instance = GetModuleHandleW(null());
        let window_class = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hIcon: icon,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..mem::zeroed()
        };
        let taskbar = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        STATE.with(|state| {
            let _ = state.set(State {
                settings: RefCell::new(settings.clone()),
                screen: RefCell::new(Screen::default()),
                received: shared.clone(),
                sender,
                runtime: runtime.clone(),
                taskbar,
                tray_ok: Cell::new(false),
                dpi: Cell::new(GetDpiForSystem().max(96)),
                icon,
                startup: Cell::new(reg_string(RUN_KEY, PANEL).is_some()),
                widget: Cell::new(null_mut()),
                preferences: Cell::new(null_mut()),
                full_override: Cell::new(false),
                glass: Cell::new(false),
                opencode_configured: Sources::local().opencode.is_some(),
            });
        });
        if RegisterClassW(&window_class) == 0 {
            CloseHandle(mutex);
            return;
        }
        let (x, y) = startup_location(settings.location, GetDpiForSystem().max(96));
        let dpi = GetDpiForSystem().max(96);
        let hwnd = CreateWindowExW(
            (if settings.hide_taskbar {
                WS_EX_TOOLWINDOW
            } else {
                WS_EX_APPWINDOW
            }) | if settings.topmost { WS_EX_TOPMOST } else { 0 },
            class.as_ptr(),
            wide(PANEL).as_ptr(),
            WS_POPUP,
            x,
            y,
            px(WIDTH, dpi),
            px(HEIGHT, dpi),
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            CloseHandle(mutex);
            return;
        }
        STATE.with(|state| {
            let state = state.get().unwrap();
            state.widget.set(hwnd);
            let dpi = GetDpiForWindow(hwnd).max(96);
            state.dpi.set(dpi);
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                px(WIDTH, dpi),
                px(HEIGHT, dpi),
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            state.tray_ok.set(tray(hwnd, state.icon, NIM_ADD));
            apply_visual(hwnd, state);
        });
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        UpdateWindow(hwnd);
        let hwnd_id = hwnd as usize;
        let worker = thread::Builder::new()
            .name("token-collector".into())
            .spawn(move || {
                worker(hwnd_id, &dir, receiver, runtime, shared);
            });
        if worker.is_err() {
            STATE.with(|state| state.get().unwrap().screen.borrow_mut().status = Status::Error);
            InvalidateRect(hwnd, null(), 0);
        }

        let mut message = mem::zeroed::<MSG>();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            let preferences = STATE.with(|cell| cell.get().unwrap().preferences.get());
            if !preferences.is_null() && IsDialogMessageW(preferences, &message) != 0 {
                continue;
            }
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        if let Ok(worker) = worker {
            let _ = worker.join();
        }
        if !icon.is_null() {
            DestroyIcon(icon);
        }
        CloseHandle(mutex);
    }
}

unsafe fn startup_location(saved: Option<(i32, i32)>, dpi: u32) -> (i32, i32) {
    unsafe {
        let mut work = mem::zeroed::<RECT>();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0);
        if let Some((x, y)) = saved {
            let corner = POINT {
                x: x + 16,
                y: y + 16,
            };
            let monitor = MonitorFromPoint(corner, MONITOR_DEFAULTTONULL);
            if !monitor.is_null() {
                return (x, y);
            }
        }
        (work.right - px(WIDTH + 22, dpi), work.top + px(38, dpi))
    }
}

fn px(value: i32, dpi: u32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

unsafe fn make_icon() -> HICON {
    unsafe {
        let mut mask = [0xffu8; 32];
        let mut pixels = [0u32; 256];
        for y in 2..14 {
            for x in 2..14 {
                if (x == 2 || x == 13) && (y == 2 || y == 13) {
                    continue;
                }
                mask[y * 2 + x / 8] &= !(128 >> (x % 8));
                let white = (4..=11).contains(&x) && y == 5
                    || (7..=8).contains(&x) && (6..=11).contains(&y);
                pixels[y * 16 + x] = if white { 0xfff8fbff } else { 0xff325cd1 };
            }
        }
        CreateIcon(
            GetModuleHandleW(null()),
            16,
            16,
            1,
            32,
            mask.as_ptr(),
            pixels.as_ptr().cast(),
        )
    }
}

unsafe fn tray(hwnd: HWND, icon: HICON, action: u32) -> bool {
    unsafe {
        let mut data = mem::zeroed::<NOTIFYICONDATAW>();
        data.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.hIcon = icon;
        data.uCallbackMessage = TRAY;
        let tip = wide("Token Monitor");
        data.szTip[..tip.len()].copy_from_slice(&tip);
        Shell_NotifyIconW(action, &data) != 0
    }
}

unsafe fn restore(hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(hwnd);
        InvalidateRect(hwnd, null(), 0);
    }
}

fn save(settings: &Settings) {
    let dir = data_dir();
    if fs::create_dir_all(&dir).is_ok() {
        let file = dir.join("settings.tmp");
        if let Ok(contents) = serde_json::to_vec(settings) {
            if fs::write(&file, contents).is_ok() {
                let _ = fs::rename(file, dir.join("settings.json"));
            }
        }
    }
}

unsafe fn save_window(hwnd: HWND, state: &State) {
    unsafe {
        let mut rect = mem::zeroed::<RECT>();
        if GetWindowRect(hwnd, &mut rect) != 0 {
            let mut settings = state.settings.borrow_mut();
            settings.location = Some((rect.left, rect.top));
            save(&settings);
        }
    }
}

unsafe fn close(hwnd: HWND, state: &State) {
    unsafe {
        save_window(hwnd, state);
        if !state.settings.borrow().exit_on_close && state.tray_ok.get() {
            ShowWindow(hwnd, SW_HIDE);
        } else {
            DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        STATE.with(|cell| {
            let Some(state) = cell.get() else {
                return DefWindowProcW(hwnd, msg, w, l);
            };
            if state.taskbar != 0 && msg == state.taskbar {
                state.tray_ok.set(tray(hwnd, state.icon, NIM_ADD));
                if !state.tray_ok.get() && IsWindowVisible(hwnd) == 0 {
                    restore(hwnd);
                }
                return 0;
            }
            match msg {
                WM_NCCALCSIZE => 0,
                WM_NCHITTEST => {
                    let mut point = point(l);
                    ScreenToClient(hwnd, &mut point);
                    if point.y >= 0
                        && point.y < px(44, state.dpi.get())
                        && point.x < px(WIDTH - 82, state.dpi.get())
                    {
                        HTCAPTION as isize
                    } else {
                        HTCLIENT as isize
                    }
                }
                WM_NCLBUTTONDBLCLK => 0,
                WM_ERASEBKGND => 1,
                WM_EXITSIZEMOVE => {
                    save_window(hwnd, state);
                    0
                }
                WM_MOVING if l != 0 && state.settings.borrow().snap_edges => {
                    snap_to_edge(&mut *(l as *mut RECT), state.dpi.get());
                    1
                }
                WM_DPICHANGED => {
                    let rect = &*(l as *const RECT);
                    let dpi = (w & 0xffff) as u32;
                    state.dpi.set(dpi);
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        rect.left,
                        rect.top,
                        px(WIDTH, dpi),
                        px(HEIGHT, dpi),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    apply_visual(hwnd, state);
                    InvalidateRect(hwnd, null(), 0);
                    0
                }
                WM_PAINT => {
                    paint(hwnd, state);
                    0
                }
                UPDATED => {
                    if let Ok(incoming) = state.received.lock() {
                        let mut current = state.screen.borrow_mut();
                        if *current != *incoming {
                            *current = incoming.clone();
                            if IsWindowVisible(hwnd) != 0 {
                                InvalidateRect(hwnd, null(), 0);
                            }
                        }
                    }
                    0
                }
                WM_THEMECHANGED | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE => {
                    apply_visual(hwnd, state);
                    InvalidateRect(hwnd, null(), 0);
                    0
                }
                WM_LBUTTONUP => {
                    let mouse = point(l);
                    let dpi = state.dpi.get();
                    if mouse.y < px(44, dpi) && mouse.x >= px(WIDTH - 45, dpi) {
                        close(hwnd, state);
                    } else if mouse.y < px(44, dpi) && mouse.x >= px(WIDTH - 82, dpi) {
                        preferences::show(hwnd, state);
                    } else if let Some(period) = widget::period_hit(mouse, dpi) {
                        select_period(hwnd, state, period);
                    } else if (px(83, dpi)..px(226, dpi)).contains(&mouse.y) {
                        state.full_override.set(!state.full_override.get());
                        InvalidateRect(hwnd, null(), 0);
                    }
                    0
                }
                WM_CONTEXTMENU => {
                    menu(hwnd, state, None);
                    0
                }
                WM_COMMAND if l == 0 => {
                    apply_menu(hwnd, state, w & 0xffff);
                    0
                }
                WM_SYSCOMMAND if w & 0xfff0 == SC_CLOSE as usize => {
                    close(hwnd, state);
                    0
                }
                WM_CLOSE => {
                    close(hwnd, state);
                    0
                }
                WM_KEYDOWN if w == 0x1b => {
                    close(hwnd, state);
                    0
                }
                WM_KEYDOWN if w == 0x79 => {
                    menu(hwnd, state, None);
                    0
                }
                WM_KEYDOWN if (0x31..=0x34).contains(&w) => {
                    select_period(hwnd, state, Period::ALL[w - 0x31]);
                    0
                }
                WM_SYSKEYDOWN if w == 0x79 => {
                    menu(hwnd, state, None);
                    0
                }
                TRAY => {
                    match l as u32 {
                        WM_LBUTTONUP => toggle_widget(hwnd),
                        WM_RBUTTONUP | WM_CONTEXTMENU => {
                            let mut at = POINT { x: 0, y: 0 };
                            GetCursorPos(&mut at);
                            menu(hwnd, state, Some(at));
                        }
                        _ => (),
                    }
                    0
                }
                WM_DESTROY => {
                    let preferences = state.preferences.get();
                    if !preferences.is_null() {
                        DestroyWindow(preferences);
                    }
                    state.runtime.stopping.store(true, Ordering::Relaxed);
                    let _ = state.sender.send(Command::Stop);
                    tray(hwnd, state.icon, NIM_DELETE);
                    PostQuitMessage(0);
                    0
                }
                _ => DefWindowProcW(hwnd, msg, w, l),
            }
        })
    }
}

fn point(l: LPARAM) -> POINT {
    POINT {
        x: (l as u16 as i16) as i32,
        y: ((l >> 16) as u16 as i16) as i32,
    }
}

const OPEN: usize = 1;
const REFRESH: usize = 2;
const PAUSE: usize = 3;
const TOP: usize = 4;
const EXIT: usize = 11;
const PREFERENCES: usize = 12;
const PERIOD_START: usize = 20;

unsafe fn toggle_widget(hwnd: HWND) {
    unsafe {
        if IsWindowVisible(hwnd) == 0 {
            restore(hwnd);
        } else {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

unsafe fn set_topmost(hwnd: HWND, enabled: bool) {
    unsafe {
        SetWindowPos(
            hwnd,
            if enabled {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            },
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

unsafe fn snap_to_edge(rect: &mut RECT, dpi: u32) {
    unsafe {
        let monitor = MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST);
        let mut info = mem::zeroed::<MONITORINFO>();
        info.cbSize = mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return;
        }
        let limit = px(14, dpi);
        let gap = px(8, dpi);
        let offset = |from, to| {
            let delta: i32 = to - from;
            (delta.abs() <= limit).then_some(delta)
        };
        if let Some(dx) = offset(rect.left, info.rcWork.left + gap)
            .or_else(|| offset(rect.right, info.rcWork.right - gap))
        {
            rect.left += dx;
            rect.right += dx;
        }
        if let Some(dy) = offset(rect.top, info.rcWork.top + gap)
            .or_else(|| offset(rect.bottom, info.rcWork.bottom - gap))
        {
            rect.top += dy;
            rect.bottom += dy;
        }
    }
}

unsafe fn select_period(hwnd: HWND, state: &State, period: Period) {
    unsafe {
        let mut settings = state.settings.borrow_mut();
        if settings.period == period {
            return;
        }
        settings.period = period;
        state.full_override.set(false);
        save(&settings);
        InvalidateRect(hwnd, null(), 0);
    }
}

unsafe fn menu(hwnd: HWND, state: &State, at: Option<POINT>) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let append = |which, id, name: &str, checked| {
            AppendMenuW(
                which,
                MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED },
                id,
                wide(name).as_ptr(),
            );
        };
        append(
            menu,
            OPEN,
            if IsWindowVisible(hwnd) != 0 {
                "隐藏挂件"
            } else {
                "显示挂件"
            },
            false,
        );
        append(menu, PREFERENCES, "设置…", false);
        append(menu, REFRESH, "立即刷新", false);
        {
            let settings = state.settings.borrow();
            append(
                menu,
                PAUSE,
                if settings.paused {
                    "恢复统计"
                } else {
                    "暂停统计"
                },
                false,
            );
            append(menu, TOP, "窗口置顶", settings.topmost);
            let periods = CreatePopupMenu();
            if !periods.is_null() {
                for (index, (&label, &period)) in
                    Period::LABELS.iter().zip(Period::ALL.iter()).enumerate()
                {
                    append(
                        periods,
                        PERIOD_START + index,
                        label,
                        period == settings.period,
                    );
                }
                if AppendMenuW(menu, MF_POPUP, periods as usize, wide("统计周期").as_ptr()) == 0
                {
                    DestroyMenu(periods);
                }
            }
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        append(menu, EXIT, "退出", false);
        let at = at.unwrap_or_else(|| {
            let mut at = POINT {
                x: px(WIDTH - 55, state.dpi.get()),
                y: px(41, state.dpi.get()),
            };
            ClientToScreen(hwnd, &mut at);
            at
        });
        SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_RIGHTALIGN,
            at.x,
            at.y,
            0,
            hwnd,
            null(),
        ) as usize;
        DestroyMenu(menu);
        PostMessageW(hwnd, WM_NULL, 0, 0);
        apply_menu(hwnd, state, command);
    }
}

unsafe fn apply_menu(hwnd: HWND, state: &State, command: usize) {
    unsafe {
        match command {
            OPEN => toggle_widget(hwnd),
            PREFERENCES => preferences::show(hwnd, state),
            REFRESH => {
                let _ = state.sender.send(Command::Refresh);
            }
            PAUSE => {
                let mut settings = state.settings.borrow_mut();
                settings.paused = !settings.paused;
                state
                    .runtime
                    .paused
                    .store(settings.paused, Ordering::Relaxed);
                let _ = state.sender.send(Command::Settings);
                save(&settings);
            }
            TOP => {
                let enabled = {
                    let mut settings = state.settings.borrow_mut();
                    settings.topmost = !settings.topmost;
                    save(&settings);
                    settings.topmost
                };
                set_topmost(hwnd, enabled);
            }
            EXIT => {
                save_window(hwnd, state);
                DestroyWindow(hwnd);
            }
            period if (PERIOD_START..PERIOD_START + Period::ALL.len()).contains(&period) => {
                select_period(hwnd, state, Period::ALL[period - PERIOD_START]);
            }
            _ => (),
        }
    }
}

unsafe fn reg_string(key: &str, name: &str) -> Option<String> {
    unsafe {
        let mut length = 0;
        let key = wide(key);
        let name = wide(name);
        if RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut length,
        ) != ERROR_SUCCESS
            || length > 65_536
            || length % 2 != 0
        {
            return None;
        }
        let mut value = vec![0u16; (length / 2) as usize];
        (RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            value.as_mut_ptr().cast(),
            &mut length,
        ) == ERROR_SUCCESS)
            .then(|| {
                String::from_utf16_lossy(&value)
                    .trim_end_matches('\0')
                    .to_string()
            })
    }
}

unsafe fn set_startup(enabled: bool) -> bool {
    unsafe {
        let name = wide(PANEL);
        let mut key = null_mut();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut key,
        ) != ERROR_SUCCESS
        {
            return false;
        }
        let result = if enabled {
            std::env::current_exe().ok().map(|exe| {
                let mut command = std::ffi::OsString::from("\"");
                command.push(exe);
                command.push("\"");
                let contents = wide(command);
                RegSetValueExW(
                    key,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    contents.as_ptr().cast(),
                    (contents.len() * 2) as u32,
                )
            }) == Some(ERROR_SUCCESS)
        } else {
            matches!(
                RegDeleteValueW(key, name.as_ptr()),
                ERROR_SUCCESS | ERROR_FILE_NOT_FOUND
            )
        };
        RegCloseKey(key);
        result
    }
}

unsafe fn system_dark() -> bool {
    unsafe {
        let mut value = 1u32;
        let mut size = 4;
        let result = RegGetValueW(
            HKEY_CURRENT_USER,
            wide(SYSTEM_THEME).as_ptr(),
            wide("AppsUseLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut value as *mut u32).cast(),
            &mut size,
        );
        result == ERROR_SUCCESS && value == 0
    }
}

struct MemoryGate {
    last: Cell<Option<Instant>>,
    low: Cell<bool>,
    available: fn() -> Option<u64>,
}

impl MemoryGate {
    fn new(available: fn() -> Option<u64>) -> Self {
        Self {
            last: Cell::new(None),
            low: Cell::new(false),
            available,
        }
    }

    fn check(&self, force: bool) -> bool {
        if force
            || self
                .last
                .get()
                .is_none_or(|stamp| stamp.elapsed() >= Duration::from_millis(350))
        {
            self.low
                .set((self.available)().is_some_and(|memory| memory < LOW_LIMIT));
            self.last.set(Some(Instant::now()));
        }
        self.low.get()
    }
}

fn physical_available() -> Option<u64> {
    unsafe {
        let mut state = mem::zeroed::<MEMORYSTATUSEX>();
        state.dwLength = mem::size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut state) != 0).then_some(state.ullAvailPhys)
    }
}

fn watch(sources: &Sources, changed: Arc<AtomicBool>) -> Option<notify::RecommendedWatcher> {
    let opencode_files = sources.opencode.as_ref().map(|path| {
        ["", "-wal", "-shm", "-journal"].map(|suffix| {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            std::path::PathBuf::from(name)
        })
    });
    let opencode_parent = sources
        .opencode
        .as_ref()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf);
    let legacy_roots: Vec<_> = sources
        .codex
        .iter()
        .flat_map(|home| [home.join("sessions"), home.join("archived_sessions")])
        .chain(
            sources
                .agy
                .iter()
                .flat_map(|home| [home.join("brain"), home.join("conversations")]),
        )
        .chain(sources.claude.iter().cloned())
        .chain(sources.gemini.iter().cloned())
        .collect();
    let parent_for_filter = opencode_parent.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.as_ref().map_or(true, |event| {
            event.need_rescan()
                || (!event.kind.is_access()
                    && event.paths.iter().any(|path| {
                        opencode_files
                            .as_ref()
                            .is_some_and(|files| files.iter().any(|file| file == path))
                            || (needs_scan(path)
                                && (parent_for_filter
                                    .as_ref()
                                    .is_none_or(|parent| path.parent() != Some(parent))
                                    || legacy_roots.iter().any(|root| path.starts_with(root))))
                    }))
        }) {
            changed.store(true, Ordering::Relaxed);
        }
    })
    .ok()?;
    let mut watched = 0;
    let mut watched_roots = Vec::new();
    for (homes, children) in [
        (&sources.codex, ["sessions", "archived_sessions"]),
        (&sources.agy, ["brain", "conversations"]),
    ] {
        for home in homes {
            for child in children {
                let path = home.join(child);
                if path.is_dir() && watcher.watch(&path, RecursiveMode::Recursive).is_ok() {
                    watched += 1;
                    watched_roots.push(path);
                }
            }
        }
    }
    for path in sources.claude.iter().chain(&sources.gemini) {
        if path.is_dir() && watcher.watch(path, RecursiveMode::Recursive).is_ok() {
            watched += 1;
            watched_roots.push(path.clone());
        }
    }
    // Watch only the explicitly configured source's parent, non-recursively.
    // SQLite's WAL/SHM creation and removal can change whether a scan is safe.
    if let Some(parent) = opencode_parent {
        if !watched_roots.iter().any(|root| parent.starts_with(root))
            && parent.is_dir()
            && watcher.watch(&parent, RecursiveMode::NonRecursive).is_ok()
        {
            watched += 1;
        }
    }
    (watched > 0).then_some(watcher)
}

fn worker(
    hwnd: usize,
    dir: &Path,
    receiver: Receiver<Command>,
    runtime: Arc<Runtime>,
    shared: Arc<Mutex<Screen>>,
) {
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
    let gate = MemoryGate::new(physical_available);
    let sources = Sources::local();
    let changed = Arc::new(AtomicBool::new(true));
    let mut watcher = watch(&sources, changed.clone());
    let mut collector = None;
    let mut screen = Screen::default();
    let mut last_scan = Instant::now();
    let mut force = true;
    let mut needs_retry = false;
    let publish = |screen: &Screen| {
        if let Ok(mut current) = shared.lock() {
            if &*current == screen {
                return;
            }
            *current = screen.clone();
        }
        unsafe {
            PostMessageW(hwnd as HWND, UPDATED, 0, 0);
        }
    };
    loop {
        if runtime.stopping.load(Ordering::Relaxed) {
            break;
        }
        if collector.is_none() {
            collector = Collector::open(dir, sources.clone()).ok();
            if let Some(core) = &collector {
                if let Ok(snapshot) = core.snapshot(false) {
                    screen.data = snapshot;
                }
            }
        }
        let low = runtime.low_resource.load(Ordering::Relaxed) && gate.check(true);
        let manual = runtime.paused.load(Ordering::Relaxed);
        if manual || low {
            screen.status = if manual { Status::Manual } else { Status::Low };
            force = true;
        } else if let Some(core) = &mut collector {
            let periodic = last_scan.elapsed() >= RESCAN;
            if periodic {
                watcher = watch(&sources, changed.clone());
            }
            let newly_changed = changed.swap(false, Ordering::Relaxed);
            if force || needs_retry || watcher.is_none() || periodic || newly_changed {
                let first = screen.status == Status::Importing;
                if first {
                    publish(&screen);
                }
                let active = || {
                    !runtime.stopping.load(Ordering::Relaxed)
                        && !runtime.paused.load(Ordering::Relaxed)
                        && !(runtime.low_resource.load(Ordering::Relaxed) && gate.check(false))
                };
                match core.refresh(active) {
                    Ok(data) if data.interrupted => {
                        screen.status = if runtime.paused.load(Ordering::Relaxed) {
                            Status::Manual
                        } else {
                            Status::Low
                        };
                        force = true;
                    }
                    Ok(data) => {
                        screen.data = data;
                        screen.status = Status::Updated;
                        screen.updated = Local::now().format("%H:%M").to_string();
                        force = false;
                        needs_retry = data_needs_retry(&screen.data);
                        last_scan = Instant::now();
                    }
                    Err(_) => {
                        screen.status = Status::Error;
                        needs_retry = true;
                    }
                }
            } else if let Ok(data) = core.snapshot(false) {
                screen.data = data;
            } else {
                screen.status = Status::Error;
                needs_retry = true;
            }
        } else {
            screen.status = Status::Error;
        }
        if runtime.stopping.load(Ordering::Relaxed) {
            break;
        }
        publish(&screen);
        let wait = if screen.status == Status::Low {
            LOW_INTERVAL
        } else {
            Duration::from_secs(u64::from(runtime.interval.load(Ordering::Relaxed)))
        };
        match receiver.recv_timeout(wait) {
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Command::Refresh | Command::Settings) => force = true,
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
    }
}

fn data_needs_retry(snapshot: &Snapshot) -> bool {
    // OpenCode is always retained-only/Partial, even following a successful scan.
    // Its explicit source watcher and periodic scan handle refreshes instead.
    snapshot.codex.coverage == Coverage::Partial
        || snapshot.antigravity.coverage == Coverage::Partial
        || snapshot.claude.coverage == Coverage::Partial
        || snapshot.gemini.coverage == Coverage::Partial
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn legacy_settings_keep_four_source_preferences() {
        let settings: Settings = serde_json::from_str(
            r#"{"clients_visible":[false,true,false,true],"period":"Month","model":"legacy","interval":120}"#,
        ).unwrap();
        assert_eq!(settings.clients_visible, [false, true, false, true]);
        assert_eq!(settings.period, Period::Month);
        assert_eq!(settings.model.as_deref(), Some("legacy"));
        assert_eq!(settings.interval, 120);
        assert!(!settings.opencode_scope);
    }

    #[test]
    fn retained_partial_does_not_force_permanent_global_retry() {
        let mut snapshot = Snapshot::default();
        snapshot.opencode.coverage = Coverage::Partial;
        assert!(!data_needs_retry(&snapshot));
        snapshot.codex.coverage = Coverage::Partial;
        assert!(data_needs_retry(&snapshot));
    }

    #[test]
    fn memory_gate_pauses_below_two_gib_and_resumes_at_threshold() {
        static AVAILABLE: AtomicU64 = AtomicU64::new(LOW_LIMIT + 1);
        let gate = MemoryGate::new(|| Some(AVAILABLE.load(Ordering::Relaxed)));
        assert!(!gate.check(true));
        AVAILABLE.store(LOW_LIMIT - 1, Ordering::Relaxed);
        assert!(gate.check(true));
        assert!(gate.check(false));
        AVAILABLE.store(LOW_LIMIT, Ordering::Relaxed);
        assert!(!gate.check(true));
    }
}
