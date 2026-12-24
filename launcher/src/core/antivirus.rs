pub const MISSING: &str = "Нет файла bin\\RayOfLight.exe. Скорее всего, его удалил антивирус: верните файл из карантина или скачайте HolyZapret заново";
pub const SHORT: &str = "Нет файла bin\\RayOfLight.exe: скорее всего, его удалил антивирус";
pub const GUIDE: &str = "https://github.com/HolyLightRU/HolyZapret#defender";
const SECURITY: &str = "windowsdefender://threat";

pub fn open_security() {
    let _ = std::process::Command::new(super::system_tool("explorer.exe")).arg(SECURITY).spawn();
}
