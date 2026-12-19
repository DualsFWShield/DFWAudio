//! Icône de la zone de notification (zone système) et son menu Ouvrir / Quitter.
//!
//! Un thread dédié crée une fenêtre cachée qui reçoit les clics et le menu
//! contextuel de l'icône. Les actions sont transmises à l'interface par un
//! canal ; le thread force aussi un repaint egui pour que l'application soit
//! réveillée même lorsque sa fenêtre est masquée.

use crate::icon;
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;
use std::ptr;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBRUSH, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    ITaskbarList, Shell_NotifyIconW, TaskbarList, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD,
    NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows, GetClassNameW,
    GetCursorPos, GetMessageW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, LoadIconW,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    ShowWindow, TrackPopupMenuEx, TranslateMessage, HCURSOR, HICON, ICONINFO, IDI_APPLICATION,
    MF_SEPARATOR, MF_STRING, MSG, SW_MINIMIZE, SW_RESTORE, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU,
    WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WNDCLASS_STYLES,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    /// Afficher / ramener la fenêtre principale.
    Show,
    /// Quitter réellement l'application.
    Quit,
}

const TRAY_ICON_ID: u32 = 1;
const TRAY_CALLBACK_MESSAGE: u32 = WM_APP + 1;
const CMD_SHOW: usize = 1;
const CMD_QUIT: usize = 2;

static ACTION_SINK: OnceLock<(Sender<TrayAction>, egui::Context, isize)> = OnceLock::new();
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static WINDOW_HANDLE: AtomicIsize = AtomicIsize::new(0);
static ICON_HANDLE: AtomicIsize = AtomicIsize::new(0);

/// Retrouve la fenêtre principale d'egui (classe et titre de winit) parmi les
/// fenêtres du processus courant. Retourne `0` si elle n'est pas trouvée.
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
    let mut class = [0u16; 64];
    let n = GetClassNameW(hwnd, &mut class).clamp(0, class.len() as i32) as usize;
    if String::from_utf16_lossy(&class[..n]) != "Window Class" {
        return true.into();
    }
    let mut title = [0u16; 64];
    let m = GetWindowTextW(hwnd, &mut title).clamp(0, title.len() as i32) as usize;
    if String::from_utf16_lossy(&title[..m]) == "DFW Audio Router" {
        *(lparam.0 as *mut isize) = hwnd.0 as isize;
        return false.into();
    }
    true.into()
}

/// Retire la fenêtre de la barre des tâches (elle n'apparaît plus que dans la
/// zone de notification / icônes cachées).
///
/// On minimise au niveau Win32 plutôt que de masquer la fenêtre
/// (`ShowWindow(SW_HIDE)` ou `ViewportCommand::Visible(false)`) : avec
/// eframe 0.31, une fenêtre invisible ne reçoit plus `WM_PAINT`, donc le
/// repaint programmé pour les VU-mètres déclenche `ControlFlow::Poll` et la
/// boucle d'événements tourne à vide (100 % d'un cœur). Une fenêtre réduite
/// reste visible au sens Win32 et continue de recevoir `WM_PAINT` ; comme
/// l'application ne demande plus de repaint tant qu'elle est en arrière-plan,
/// eframe se met en attente et ne consomme plus de CPU. `ITaskbarList`
/// `DeleteTab` la retire ensuite de la barre des tâches.
pub fn minimize_window(hwnd: isize) {
    if hwnd != 0 {
        unsafe {
            let _ = ShowWindow(HWND(hwnd as _), SW_MINIMIZE);
        }
        hide_from_taskbar(hwnd);
    }
}

/// Retire le bouton de la fenêtre de la barre des tâches.
pub fn hide_from_taskbar(hwnd: isize) {
    with_taskbar(hwnd, |tb, hwnd| unsafe {
        let _ = tb.DeleteTab(hwnd);
    });
}

/// Remet le bouton de la fenêtre dans la barre des tâches.
pub fn show_in_taskbar(hwnd: isize) {
    with_taskbar(hwnd, |tb, hwnd| unsafe {
        let _ = tb.AddTab(hwnd);
    });
}

fn with_taskbar(hwnd: isize, f: impl FnOnce(&ITaskbarList, HWND)) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        // Le thread UI peut déjà être dans un appartement COM (STA ou MTA) :
        // on initialise seulement si nécessaire et on ne désinitialise que
        // dans ce cas (`RPC_E_CHANGED_MODE` = déjà initialisé autrement).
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
    if let Some((tx, ctx, main_hwnd)) = ACTION_SINK.get() {
        let hwnd = *main_hwnd;
        if hwnd != 0 {
            unsafe {
                match action {
                    TrayAction::Show => {
                        // Restaure la fenêtre réduite, la remet dans la barre
                        // des tâches et la met au premier plan.
                        show_in_taskbar(hwnd);
                        let _ = ShowWindow(HWND(hwnd as _), SW_RESTORE);
                        let _ = SetForegroundWindow(HWND(hwnd as _));
                    }
                    TrayAction::Quit => {
                        // La fenêtre réduite reçoit encore WM_PAINT : le
                        // repaint demandé ci-dessous réveille `update`, qui
                        // traite la fermeture sans réafficher la fenêtre.
                    }
                }
            }
        }
        let _ = tx.send(action);
        // Réveille la boucle d'événements egui.
        ctx.request_repaint();
    }
}

/// Zone de notification de l'application. Le `Drop` retire l'icône et arrête
/// le thread.
pub struct Tray {
    rx: Receiver<TrayAction>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl Tray {
    /// Installe l'icône et le menu. `ctx` sert à réveiller l'interface et
    /// `main_hwnd` est le handle de la fenêtre principale (0 si inconnu).
    pub fn start(ctx: egui::Context, main_hwnd: isize) -> Self {
        let (tx, rx) = unbounded();
        let join = thread::Builder::new()
            .name("dfw-tray".into())
            .spawn(move || thread_main(ctx, tx, main_hwnd))
            .ok();
        Self {
            rx,
            join: Mutex::new(join),
        }
    }

    pub fn try_recv(&self) -> Option<TrayAction> {
        self.rx.try_recv().ok()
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

fn thread_main(ctx: egui::Context, tx: Sender<TrayAction>, main_hwnd: isize) {
    let _ = ACTION_SINK.set((tx, ctx, main_hwnd));
    unsafe {
        let hinstance = GetModuleHandleW(None)
            .map(|m| HINSTANCE(m.0))
            .unwrap_or_default();
        let class_name = w!("DFWAudioRouterTrayWindow");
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
            w!("DFW Audio Router"),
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
        add_icon(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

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

unsafe fn add_icon(hwnd: HWND) {
    let mut icon = ICON_HANDLE.load(Ordering::Relaxed);
    if icon == 0 {
        let created = make_tray_icon()
            .or_else(|| LoadIconW(None, IDI_APPLICATION).ok())
            .unwrap_or_default();
        icon = created.0 as isize;
        ICON_HANDLE.store(icon, Ordering::Relaxed);
    }
    let mut nid = NOTIFYICONDATAW::default();
    fill_icon_fields(&mut nid, hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = TRAY_CALLBACK_MESSAGE;
    nid.hIcon = HICON(icon as _);
    let tip: Vec<u16> = "DFW Audio Router".encode_utf16().collect();
    let n = tip.len().min(nid.szTip.len() - 1);
    nid.szTip[..n].copy_from_slice(&tip[..n]);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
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
    let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW, w!("Ouvrir DFW Audio Router"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("Quitter"));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let flags = TPM_RIGHTBUTTON.0 | TPM_BOTTOMALIGN.0 | TPM_LEFTALIGN.0;
    let _ = TrackPopupMenuEx(menu, flags, pt.x, pt.y, hwnd, None);
    // Nécessaire pour que le menu se ferme correctement au clic ailleurs.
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
        // L'explorateur a redémarré : l'icône a disparu, on la recrée et on
        // retire à nouveau de la barre des tâches la fenêtre réduite.
        add_icon(hwnd);
        if let Some((_, _, main_hwnd)) = ACTION_SINK.get() {
            let main = *main_hwnd;
            if main != 0 && unsafe { IsIconic(HWND(main as _)) }.as_bool() {
                hide_from_taskbar(main);
            }
        }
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
        WM_COMMAND => {
            match wparam.0 & 0xFFFF {
                CMD_SHOW => send_action(TrayAction::Show),
                CMD_QUIT => send_action(TrayAction::Quit),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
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

/// Construit l'icône de la zone de notification à partir du pixel art de
/// l'application (bitmap 32 bits avec canal alpha).
unsafe fn make_tray_icon() -> Option<HICON> {
    let size = icon::SIZE as i32;
    let hdc = GetDC(None);
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size,
        biHeight: -size, // hauteur négative : lignes de haut en bas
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
    // RGBA -> BGRA prémultiplié (format attendu par les icônes 32 bits).
    let src = icon::rgba();
    let dst = bits as *mut u8;
    for i in 0..(src.len() / 4) {
        let (r, g, b, a) = (src[i * 4], src[i * 4 + 1], src[i * 4 + 2], src[i * 4 + 3]);
        let o = i * 4;
        *dst.add(o) = ((b as u16 * a as u16 + 127) / 255) as u8;
        *dst.add(o + 1) = ((g as u16 * a as u16 + 127) / 255) as u8;
        *dst.add(o + 2) = ((r as u16 * a as u16 + 127) / 255) as u8;
        *dst.add(o + 3) = a;
    }
    // Masque monochrome vide (l'alpha du bitmap couleur fait le détourage).
    let mask_bytes = vec![0u8; (((size * 1 + 15) / 16) * 2 * size) as usize];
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
