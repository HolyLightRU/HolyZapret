use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
const DWMSBT_NONE: i32 = 1;
const CORNER_ROUND: i32 = 2;
const ACRYLIC_SMOOTH_FROM: u32 = 22621;
const WCA_ACCENT_POLICY: u32 = 19;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;
const GLASS_TINT: (u8, u8, u8, u8) = (12, 9, 18, 150);

#[repr(C)]
struct AccentPolicy {
    state: u32,
    flags: u32,
    color: u32,
    animation: u32,
}

#[repr(C)]
struct CompositionData {
    attribute: u32,
    data: *mut core::ffi::c_void,
    size: usize,
}

type SetComposition = unsafe extern "system" fn(isize, *mut CompositionData) -> i32;

fn set_attr(hwnd: isize, attr: u32, value: i32) {
    unsafe {
        DwmSetWindowAttribute(hwnd as _, attr, &value as *const i32 as _, 4);
    }
}

fn glass(hwnd: isize, (r, g, b, a): (u8, u8, u8, u8)) -> bool {
    let name: Vec<u16> = "user32.dll\0".encode_utf16().collect();
    unsafe {
        let module = GetModuleHandleW(name.as_ptr());
        if module.is_null() {
            return false;
        }
        let Some(proc) = GetProcAddress(module, b"SetWindowCompositionAttribute\0".as_ptr()) else {
            return false;
        };
        let set: SetComposition = std::mem::transmute(proc);
        let mut policy = AccentPolicy {
            state: ACCENT_ENABLE_ACRYLICBLURBEHIND,
            flags: 2,
            color: (a as u32) << 24 | (b as u32) << 16 | (g as u32) << 8 | r as u32,
            animation: 0,
        };
        let mut data = CompositionData {
            attribute: WCA_ACCENT_POLICY,
            data: &mut policy as *mut AccentPolicy as *mut _,
            size: std::mem::size_of::<AccentPolicy>(),
        };
        set(hwnd, &mut data) != 0
    }
}

const FIRST_WIN10: u32 = 10240;

pub fn legacy() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
        let build = crate::core::picker::windows_build();
        std::env::var("HZ_LEGACY").is_ok_and(|v| v == "1") || (build > 0 && build < FIRST_WIN10)
    })
}

fn note_file() -> std::path::PathBuf {
    std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir).join("HolyZapret").join("startup.txt")
}

pub fn note(line: &str) {
    if !legacy() {
        return;
    }
    use std::io::Write;
    let path = note_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let fresh = !NOTED.swap(true, std::sync::atomic::Ordering::Relaxed);
    let file = if fresh { std::fs::File::create(&path) } else { std::fs::OpenOptions::new().append(true).open(&path) };
    if let Ok(mut f) = file {
        if fresh {
            let _ = f.write_all("\u{feff}".as_bytes());
        }
        let _ = writeln!(f, "{} {line}", crate::log::now_hms());
    }
}

static NOTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn plain_window(hwnd: isize) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, InvalidateRect};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowLongPtrW, GetWindowRect, SetClassLongPtrW, GCLP_HBRBACKGROUND, GWL_EXSTYLE, GWL_STYLE};
    unsafe {
        let brush = CreateSolidBrush(0x000E_0809);
        SetClassLongPtrW(hwnd as _, GCLP_HBRBACKGROUND, brush as isize);
        InvalidateRect(hwnd as _, std::ptr::null(), 1);
        let mut w: RECT = std::mem::zeroed();
        let mut c: RECT = std::mem::zeroed();
        GetWindowRect(hwnd as _, &mut w);
        GetClientRect(hwnd as _, &mut c);
        let style = GetWindowLongPtrW(hwnd as _, GWL_STYLE);
        let ex = GetWindowLongPtrW(hwnd as _, GWL_EXSTYLE);
        note(&format!(
            "окно {}×{} в {},{}; внутренняя часть {}×{}; стиль {:#x}, доп. стиль {:#x}",
            w.right - w.left,
            w.bottom - w.top,
            w.left,
            w.top,
            c.right - c.left,
            c.bottom - c.top,
            style,
            ex
        ));
    }
}

unsafe extern "system" fn shield_one(h: windows_sys::Win32::Foundation::HWND, hide: isize) -> i32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_MONITOR, WDA_NONE};
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(h, &mut pid);
        if pid != std::process::id() {
            return 1;
        }
        if hide == 0 {
            SetWindowDisplayAffinity(h, WDA_NONE);
        } else if SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE) == 0 {
            SetWindowDisplayAffinity(h, WDA_MONITOR);
        }
    }
    1
}

pub fn shield(hide: bool) {
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows(Some(shield_one), hide as isize) };
}

pub fn popup_backdrop(hwnd: isize) {
    if legacy() {
        return;
    }
    set_attr(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
    set_attr(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, CORNER_ROUND);
    if crate::core::picker::windows_build() >= ACRYLIC_SMOOTH_FROM {
        set_attr(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_NONE);
        glass(hwnd, GLASS_TINT);
    }
}

pub fn apply_backdrop(frame: &impl raw_window_handle::HasWindowHandle, hwnd: isize) {
    if legacy() {
        plain_window(hwnd);
        return;
    }
    set_attr(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
    set_attr(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, CORNER_ROUND);
    let tint = Some((6, 6, 10, 215));
    if crate::core::picker::windows_build() >= ACRYLIC_SMOOTH_FROM {
        set_attr(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_NONE);
        if !glass(hwnd, GLASS_TINT) {
            let _ = window_vibrancy::apply_acrylic(frame, tint);
        }
    } else {
        let _ = window_vibrancy::apply_blur(frame, tint);
    }
}
