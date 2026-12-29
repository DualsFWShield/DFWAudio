//! Icône de la zone de notification (zone système), menu enrichi,
//! raccourci clavier global (`Ctrl+Alt+M`), réveil d'instance unique et
//! arrêt Windows propre (`WM_QUERYENDSESSION` / `WM_ENDSESSION`).

use crate::icon;
use crate::single_instance;
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP, HBRUSH, HGDIOBJ,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
};
use windows::Win32::UI::Shell::{
    ITaskbarList, Shell_NotifyIconW, TaskbarList, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP,
    NIIF_ERROR, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows, GetCursorPos,
    GetMessageW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, KillTimer, LoadIconW,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetTimer, ShowWindow, TrackPopupMenuEx, TranslateMessage, HCURSOR, HICON, ICONINFO,
    IDI_APPLICATION, MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG,
    SW_MINIMIZE, SW_RESTORE, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION,
    WM_HOTKEY, WM_LBUTTONUP, WM_NULL, WM_QUERYENDSESSION, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
    WNDCLASS_STYLES,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    ToggleMasterMute,
    ToggleIsolation,
    SuspendSwitch,
    SelectProfile(String),
    Quit,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrayState {
    pub master_volume: f32,
    pub master_muted: bool,
    pub output_count: usize,
    pub isolated: bool,
    pub profiles: Vec<String>,
    pub active_profile: Option<String>,
    pub active_switch_label: Option<String>,
}

const TRAY_ICON_ID: u32 = 1;
const TRAY_CALLBACK_MESSAGE: u32 = WM_APP + 1;
const TRAY_UPDATE_TIP_MSG: u32 = WM_APP + 2;
const TRAY_HOTKEY_SYNC_MSG: u32 = WM_APP + 3;

const CMD_SHOW: usize = 1;
const CMD_MUTE: usize = 2;
const CMD_ISOLATE: usize = 3;
const CMD_QUIT: usize = 4;
const CMD_SUSPEND_SWITCH: usize = 5;
const CMD_PROFILE_BASE: usize = 1000;
const HOTKEY_MUTE_ID: i32 = 1;
const TRAY_RETRY_TIMER_ID: usize = 1;
const TRAY_RETRY_INTERVAL_MS: u32 = 1500;
const TRAY_RETRY_MAX: u32 = 20;

static ACTION_SINK: OnceLock<(
    Sender<TrayAction>,
    Arc<dyn Fn() + Send + Sync>,
    Arc<Mutex<TrayState>>,
)> = OnceLock::new();
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static ACTIVATE_MSG: AtomicU32 = AtomicU32::new(0);
static WINDOW_HANDLE: AtomicIsize = AtomicIsize::new(0);
static MAIN_WINDOW_HANDLE: AtomicIsize = AtomicIsize::new(0);
static ICON_HANDLE: AtomicIsize = AtomicIsize::new(0);
static HOTKEYS_WANTED: AtomicBool = AtomicBool::new(true);
static TRAY_RETRY_COUNT: AtomicU32 = AtomicU32::new(0);

/// Met à jour le handle de la fenêtre principale (ex. créée tardivement depuis le mode headless).
pub fn set_main_window(hwnd: isize) {
    MAIN_WINDOW_HANDLE.store(hwnd, Ordering::Release);
}

/// Retrouve la fenêtre principale d'egui du processus courant par son titre.
pub fn find_main_window() -> isize {
    let mut found: isize = 0;
    unsafe {
        let _ = EnumWindows(
            Some(enum_main_window),
            LPARAM(&mut found as *mut isize as isize),
        );
    }
    found
}

unsafe extern "system" fn enum_main_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != GetCurrentProcessId() {
        return true.into();
    }
    let mut title = [0u16; 128];
    let m = GetWindowTextW(hwnd, &mut title).clamp(0, title.len() as i32) as usize;
    if String::from_utf16_lossy(&title[..m]) == "DFW Audio Router" {
        *(lparam.0 as *mut isize) = hwnd.0 as isize;
        return false.into();
    }
    true.into()
}

pub fn minimize_window(hwnd: isize) {
    if hwnd != 0 {
        unsafe {
            let _ = ShowWindow(HWND(hwnd as _), SW_MINIMIZE);
        }
        hide_from_taskbar(hwnd);
    }
}

pub fn hide_from_taskbar(hwnd: isize) {
    with_taskbar(hwnd, |tb, hwnd| unsafe {
        let _ = tb.DeleteTab(hwnd);
    });
}

pub fn show_in_taskbar(hwnd: isize) {
    with_taskbar(hwnd, |tb, hwnd| unsafe {
        let _ = tb.AddTab(hwnd);
    });
}

pub fn focus_window(hwnd: isize) {
    if hwnd != 0 {
        unsafe {
            let _ = ShowWindow(HWND(hwnd as _), SW_RESTORE);
            let _ = SetForegroundWindow(HWND(hwnd as _));
        }
    }
}

fn with_taskbar(hwnd: isize, f: impl FnOnce(&ITaskbarList, HWND)) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let initialized = hr.is_ok();
        if let Ok(tb) = CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_ALL) {
            if tb.HrInit().is_ok() {
                f(&tb, HWND(hwnd as _));
            }
        }
        if initialized {
            CoUninitialize();
        }
    }
}

fn send_action(action: TrayAction) {
    if let Some((tx, wake, _)) = ACTION_SINK.get() {
        let hwnd = MAIN_WINDOW_HANDLE.load(Ordering::Acquire);
        if hwnd != 0 && matches!(action, TrayAction::Show) {
            unsafe {
                show_in_taskbar(hwnd);
                let _ = ShowWindow(HWND(hwnd as _), SW_RESTORE);
                let _ = SetForegroundWindow(HWND(hwnd as _));
            }
        }
        let _ = tx.send(action);
        wake();
    }
}

pub struct Tray {
    rx: Receiver<TrayAction>,
    state: Arc<Mutex<TrayState>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl Tray {
    pub fn start(wake: Arc<dyn Fn() + Send + Sync>, main_hwnd: isize, hotkeys_enabled: bool) -> Self {
        let (tx, rx) = unbounded();
        let state = Arc::new(Mutex::new(TrayState::default()));
        MAIN_WINDOW_HANDLE.store(main_hwnd, Ordering::Release);
        HOTKEYS_WANTED.store(hotkeys_enabled, Ordering::Relaxed);
        let state_t = state.clone();
        let join = thread::Builder::new()
            .name("dfw-tray".into())
            .spawn(move || thread_main(wake, tx, state_t))
            .ok();
        Self {
            rx,
            state,
            join: Mutex::new(join),
        }
    }

    pub fn try_recv(&self) -> Option<TrayAction> {
        self.rx.try_recv().ok()
    }

    pub fn update_state(&self, next: TrayState) {
        {
            let mut guard = self.state.lock();
            if *guard == next {
                return;
            }
            *guard = next;
        }
        let hwnd = WINDOW_HANDLE.load(Ordering::Relaxed);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as _)),
                    TRAY_UPDATE_TIP_MSG,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn set_hotkeys_enabled(&self, enabled: bool) {
        HOTKEYS_WANTED.store(enabled, Ordering::Relaxed);
        let hwnd = WINDOW_HANDLE.load(Ordering::Relaxed);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as _)),
                    TRAY_HOTKEY_SYNC_MSG,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    /// Affiche une notification discrète Windows (utilisée quand la fenêtre est cachée).
    pub fn notify(&self, title: &str, message: &str, is_error: bool) {
        let hwnd = WINDOW_HANDLE.load(Ordering::Relaxed);
        if hwnd == 0 {
            return;
        }
        unsafe {
            let mut nid = NOTIFYICONDATAW::default();
            fill_icon_fields(&mut nid, HWND(hwnd as _));
            nid.uFlags = NIF_INFO;
            nid.dwInfoFlags = if is_error { NIIF_ERROR } else { NIIF_INFO };
            copy_wide(title, &mut nid.szInfoTitle);
            copy_wide(message, &mut nid.szInfo);
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let hwnd = WINDOW_HANDLE.load(Ordering::Relaxed);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(join) = self.join.lock().take() {
            let _ = join.join();
        }
    }
}

fn copy_wide(text: &str, dst: &mut [u16]) {
    if dst.is_empty() {
        return;
    }
    dst.fill(0);
    let wide: Vec<u16> = text.encode_utf16().collect();
    let n = wide.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&wide[..n]);
}

fn build_tooltip(state: &TrayState) -> String {
    let vol = if state.master_muted {
        "muet".to_string()
    } else {
        format!("{:.0} %", (state.master_volume * 100.0).round())
    };
    let outs = if state.output_count == 1 {
        "1 sortie".to_string()
    } else {
        format!("{} sorties", state.output_count)
    };
    let mut tip = if state.isolated {
        format!("DFW Audio Router · {vol} · {outs} · isolé")
    } else {
        format!("DFW Audio Router · {vol} · {outs}")
    };
    if let Some(sw) = &state.active_switch_label {
        tip.push_str(&format!(" · Bascule : {sw}"));
    }
    tip
}

fn sync_hotkey(hwnd: HWND) {
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_MUTE_ID);
        if HOTKEYS_WANTED.load(Ordering::Relaxed) {
            let _ = RegisterHotKey(
                Some(hwnd),
                HOTKEY_MUTE_ID,
                MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                b'M' as u32,
            );
        }
    }
}

fn thread_main(
    wake: Arc<dyn Fn() + Send + Sync>,
    tx: Sender<TrayAction>,
    state: Arc<Mutex<TrayState>>,
) {
    let _ = ACTION_SINK.set((tx, wake, state));
    unsafe {
        let hinstance = GetModuleHandleW(None)
            .map(|m| HINSTANCE(m.0))
            .unwrap_or_default();
        let class_name = single_instance::TRAY_WINDOW_CLASS;
        let wc = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: HICON::default(),
            hCursor: HCURSOR::default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_name,
        };
        let _ = RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("DFW Audio Router Tray"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        ) else {
            return;
        };
        WINDOW_HANDLE.store(hwnd.0 as isize, Ordering::Relaxed);
        TASKBAR_CREATED_MSG.store(
            RegisterWindowMessageW(w!("TaskbarCreated")),
            Ordering::Relaxed,
        );
        ACTIVATE_MSG.store(single_instance::activate_message_id(), Ordering::Relaxed);
        TRAY_RETRY_COUNT.store(0, Ordering::Relaxed);
        if !add_icon(hwnd) {
            // Si la barre des tâches Explorer n'est pas encore prête au boot Windows,
            // réessaye périodiquement jusqu'à ce que l'icône apparaisse.
            let _ = SetTimer(Some(hwnd), TRAY_RETRY_TIMER_ID, TRAY_RETRY_INTERVAL_MS, None);
        }
        sync_hotkey(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_MUTE_ID);
        remove_icon(hwnd);
        let icon = ICON_HANDLE.swap(0, Ordering::Relaxed);
        if icon != 0 {
            let _ = DestroyIcon(HICON(icon as _));
        }
        WINDOW_HANDLE.store(0, Ordering::Relaxed);
    }
}

unsafe fn fill_icon_fields(nid: &mut NOTIFYICONDATAW, hwnd: HWND) {
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
}

unsafe fn add_icon(hwnd: HWND) -> bool {
    let mut icon = ICON_HANDLE.load(Ordering::Relaxed);
    if icon == 0 {
        let created = make_tray_icon()
            .or_else(|| LoadIconW(None, IDI_APPLICATION).ok())
            .unwrap_or_default();
        icon = created.0 as isize;
        ICON_HANDLE.store(icon, Ordering::Relaxed);
    }
    let tip = ACTION_SINK
        .get()
        .map(|(_, _, st)| build_tooltip(&st.lock()))
        .unwrap_or_else(|| "DFW Audio Router".to_string());
    let mut nid = NOTIFYICONDATAW::default();
    fill_icon_fields(&mut nid, hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = TRAY_CALLBACK_MESSAGE;
    nid.hIcon = HICON(icon as _);
    copy_wide(&tip, &mut nid.szTip);
    Shell_NotifyIconW(NIM_ADD, &nid).as_bool()
}

unsafe fn update_tip(hwnd: HWND) {
    let tip = ACTION_SINK
        .get()
        .map(|(_, _, st)| build_tooltip(&st.lock()))
        .unwrap_or_else(|| "DFW Audio Router".to_string());
    let mut nid = NOTIFYICONDATAW::default();
    fill_icon_fields(&mut nid, hwnd);
    nid.uFlags = NIF_TIP;
    copy_wide(&tip, &mut nid.szTip);
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn remove_icon(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW::default();
    fill_icon_fields(&mut nid, hwnd);
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

unsafe fn show_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let st = ACTION_SINK
        .get()
        .map(|(_, _, s)| s.lock().clone())
        .unwrap_or_default();

    let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW, w!("Ouvrir DFW Audio Router"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(
        menu,
        MF_STRING | if st.master_muted { MF_CHECKED } else { MF_UNCHECKED },
        CMD_MUTE,
        w!("Muet master (Ctrl+Alt+M)"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING | if st.isolated { MF_CHECKED } else { MF_UNCHECKED },
        CMD_ISOLATE,
        w!("Isolation anti-écho"),
    );
    if let Some(sw) = &st.active_switch_label {
        let label = format!("Revenir aux sorties normales ({sw})");
        let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = AppendMenuW(menu, MF_STRING, CMD_SUSPEND_SWITCH, PCWSTR(wide.as_ptr()));
    }

    if !st.profiles.is_empty() {
        if let Ok(sub) = CreatePopupMenu() {
            for (i, name) in st.profiles.iter().enumerate() {
                let checked = st.active_profile.as_deref() == Some(name.as_str());
                let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
                let _ = AppendMenuW(
                    sub,
                    MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED },
                    CMD_PROFILE_BASE + i,
                    PCWSTR(wide.as_ptr()),
                );
            }
            let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, w!("Profils"));
        }
    }

    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("Quitter"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let flags = TPM_RIGHTBUTTON.0 | TPM_BOTTOMALIGN.0 | TPM_LEFTALIGN.0;
    let _ = TrackPopupMenuEx(menu, flags, pt.x, pt.y, hwnd, None);
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if taskbar_msg != 0 && msg == taskbar_msg {
        let _ = KillTimer(Some(hwnd), TRAY_RETRY_TIMER_ID);
        TRAY_RETRY_COUNT.store(0, Ordering::Relaxed);
        if !add_icon(hwnd) {
            let _ = SetTimer(Some(hwnd), TRAY_RETRY_TIMER_ID, TRAY_RETRY_INTERVAL_MS, None);
        }
        let main = MAIN_WINDOW_HANDLE.load(Ordering::Acquire);
        if main != 0 && IsIconic(HWND(main as _)).as_bool() {
            hide_from_taskbar(main);
        }
        return LRESULT(0);
    }
    let activate_msg = ACTIVATE_MSG.load(Ordering::Relaxed);
    if activate_msg != 0 && msg == activate_msg {
        send_action(TrayAction::Show);
        return LRESULT(0);
    }
    match msg {
        TRAY_CALLBACK_MESSAGE => {
            let mouse = (lparam.0 & 0xFFFF) as u32;
            match mouse {
                WM_LBUTTONUP => send_action(TrayAction::Show),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        TRAY_UPDATE_TIP_MSG => {
            update_tip(hwnd);
            LRESULT(0)
        }
        TRAY_HOTKEY_SYNC_MSG => {
            sync_hotkey(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TRAY_RETRY_TIMER_ID {
                let tries = TRAY_RETRY_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                if add_icon(hwnd) || tries >= TRAY_RETRY_MAX {
                    let _ = KillTimer(Some(hwnd), TRAY_RETRY_TIMER_ID);
                }
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            if wparam.0 as i32 == HOTKEY_MUTE_ID {
                send_action(TrayAction::ToggleMasterMute);
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            // Autorise toujours l'arrêt/déconnexion Windows sans bloquer.
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                send_action(TrayAction::Quit);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            match cmd {
                CMD_SHOW => send_action(TrayAction::Show),
                CMD_MUTE => send_action(TrayAction::ToggleMasterMute),
                CMD_ISOLATE => send_action(TrayAction::ToggleIsolation),
                CMD_SUSPEND_SWITCH => send_action(TrayAction::SuspendSwitch),
                CMD_QUIT => send_action(TrayAction::Quit),
                c if c >= CMD_PROFILE_BASE => {
                    let idx = c - CMD_PROFILE_BASE;
                    if let Some((_, _, st)) = ACTION_SINK.get() {
                        if let Some(name) = st.lock().profiles.get(idx).cloned() {
                            send_action(TrayAction::SelectProfile(name));
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = KillTimer(Some(hwnd), TRAY_RETRY_TIMER_ID);
            remove_icon(hwnd);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn make_tray_icon() -> Option<HICON> {
    let size = icon::SIZE as i32;
    let hdc = GetDC(None);
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size,
        biHeight: -size,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    let mut bits: *mut core::ffi::c_void = ptr::null_mut();
    let color = match CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        Ok(b) => b,
        Err(_) => {
            ReleaseDC(None, hdc);
            return None;
        }
    };
    ReleaseDC(None, hdc);
    if bits.is_null() {
        let _ = DeleteObject(HGDIOBJ(color.0));
        return None;
    }
    let src = icon::rgba_slice();
    let dst = bits as *mut u8;
    for i in 0..(src.len() / 4) {
        let (r, g, b, a) = (src[i * 4], src[i * 4 + 1], src[i * 4 + 2], src[i * 4 + 3]);
        let o = i * 4;
        *dst.add(o) = ((b as u16 * a as u16 + 127) / 255) as u8;
        *dst.add(o + 1) = ((g as u16 * a as u16 + 127) / 255) as u8;
        *dst.add(o + 2) = ((r as u16 * a as u16 + 127) / 255) as u8;
        *dst.add(o + 3) = a;
    }
    let mask_bytes = vec![0u8; (((size + 15) / 16) * 2 * size) as usize];
    let mask = CreateBitmap(size, size, 1, 1, Some(mask_bytes.as_ptr().cast()));
    let info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let result = CreateIconIndirect(&info).ok();
    let _ = DeleteObject(HGDIOBJ(color.0));
    let _ = DeleteObject(HGDIOBJ(mask.0));
    let _: HBITMAP = color;
    result
}
