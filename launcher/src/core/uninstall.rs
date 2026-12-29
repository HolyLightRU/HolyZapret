use super::paths::Paths;
use super::service::{self, Dropped};
use super::{appcheck, autostart, driver, gateway, hotspot, procs, relocate, run_hidden, settings, warpauto, warpgate};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const REG: &str = r"Software\HolyZapret";
const FILES: [&str; 2] = ["last-pick.tsv", "crash.txt"];

static WIPE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub ok: bool,
    pub text: String,
}

impl Note {
    fn ok(text: impl Into<String>) -> Note {
        Note { ok: true, text: text.into() }
    }

    fn left(text: impl Into<String>) -> Note {
        Note { ok: false, text: text.into() }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Done {
    pub notes: Vec<Note>,
    pub recycled: bool,
    pub others: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice {
    pub recycle: bool,
    pub settings: bool,
}

pub fn can_recycle(root: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const FIXED: u32 = 3;
    if super::selfupdate::is_source(root) {
        return false;
    }
    let text = root.to_string_lossy();
    let drive = text.trim_start_matches(r"\\?\");
    if drive.as_bytes().get(1) != Some(&b':') {
        return false;
    }
    let wide: Vec<u16> = Path::new(&format!("{}\\", &drive[..2])).as_os_str().encode_wide().chain([0]).collect();
    unsafe { GetDriveTypeW(wide.as_ptr()) == FIXED }
}

fn firewall(foreign: bool) -> Result<(), String> {
    let mut rules = vec![super::lanproxy::control::RULE, super::tgproxy::control::RULE];
    if !foreign {
        rules.push(rayoflight::warp::RULE);
    }
    for rule in rules {
        let name = format!("name={rule}");
        run_hidden("netsh", &["advfirewall", "firewall", "delete", "rule", &name]);
        if run_hidden("netsh", &["advfirewall", "firewall", "show", "rule", &name]).0 {
            return Err(format!("Не удалось удалить правило брандмауэра «{rule}»"));
        }
    }
    Ok(())
}

pub fn run(paths: &Paths, choice: Choice, stage: impl Fn(&str)) -> Result<Done, Vec<String>> {
    let root = &paths.root;
    let mut notes = Vec::new();
    let mut errors = Vec::new();

    stage("Выключаю защиту");
    super::lanproxy::control::shutdown();
    super::tgproxy::control::stop();
    super::remote::stop();
    super::stream::stop();
    super::remote::remove_rule();
    let mut foreign = None;
    for name in [service::SERVICE, super::ray::SERVICE] {
        match service::drop_ours(name, root) {
            Dropped::Removed | Dropped::Absent => {}
            Dropped::Foreign(dir) => foreign = Some(dir),
            Dropped::Stuck => errors.push(format!("Служба {name} не удалилась. Закройте окно «Службы», если оно открыто, и повторите")),
        }
    }
    if errors.is_empty() {
        match &foreign {
            None => notes.push(Note::ok("Служба удалена")),
            Some(dir) => notes.push(Note::left(format!("Служба из другой папки не тронута: {}", dir.display()))),
        }
    }
    if !procs::kill_under(&procs::ENGINES, root) {
        errors.push("Не удалось остановить движок".into());
    }

    if errors.is_empty() {
        stage("Выгружаю драйвер");
        if !appcheck::unload(Duration::from_secs(3)) {
            errors.push("Проверка программы ещё не остановилась. Подождите немного и повторите".into());
        } else {
            match driver::release(Some(root)) {
                Ok(None) => notes.push(Note::ok("Драйвер WinDivert выгружен")),
                Ok(Some(why)) => notes.push(Note::left(why)),
                Err(e) => errors.push(e),
            }
        }
    }

    stage("Убираю настройки из Windows");
    if foreign.is_none() && settings::ray_gateway() && !hotspot::is_on() {
        match gateway::iface() {
            Some(_) => {
                if let Err(e) = gateway::apply(false) {
                    errors.push(format!("Не удалось выключить пересылку для шлюза: {e}"));
                }
            }
            None => notes.push(Note::left("Нет сети, поэтому пересылка для шлюза не проверена")),
        }
    }
    warpgate::stop();
    warpauto::on_exit();
    let mut clean = true;
    if autostart::enabled() {
        match autostart::target().filter(|exe| !procs::under(exe, root)) {
            Some(exe) => {
                clean = false;
                notes.push(Note::left(format!("Автозапуск относится к другой папке и остался: {}", procs::install_dir(&exe).display())));
            }
            None => {
                if let Err(e) = autostart::set(false) {
                    errors.push(format!("Не удалось убрать автозапуск: {e}"));
                }
            }
        }
    }
    match firewall(foreign.is_some()) {
        Ok(()) if clean => notes.push(Note::ok("Автозапуск и правила брандмауэра убраны")),
        Ok(()) => notes.push(Note::ok("Правила брандмауэра убраны")),
        Err(e) => errors.push(e),
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    super::stream::close();

    let mut done = Done { notes, ..Done::default() };
    if choice.settings {
        if foreign.is_some() || !clean {
            done.notes.push(Note::left("Настройки остались: ими может пользоваться HolyZapret из другой папки"));
        } else {
            WIPE.store(true, Ordering::SeqCst);
            done.notes.push(Note::ok("Настройки удалятся при выходе"));
        }
    }
    let exe = std::env::current_exe().unwrap_or_default();
    if choice.recycle && can_recycle(root) {
        stage("Отправляю файлы в корзину");
        let failed: Vec<String> = relocate::removable(root, &exe)
            .iter()
            .filter(|p| !relocate::recycle(p))
            .map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
            .collect();
        if failed.is_empty() {
            done.recycled = true;
            done.notes.push(Note::ok("Файлы отправлены в корзину"));
        } else {
            done.notes.push(Note::left(format!("Не удалось отправить в корзину: {}", failed.join(", "))));
        }
    }
    done.others = relocate::has_others(root, &exe);
    Ok(done)
}

fn wipe_files(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_lowercase();
        if e.file_type().is_ok_and(|t| t.is_file()) && (name.starts_with("rayoflight") || FILES.contains(&name.as_str())) {
            let _ = fs::remove_file(e.path());
        }
    }
    let _ = fs::remove_dir(dir);
}

pub fn before_exit() {
    if !WIPE.load(Ordering::SeqCst) {
        return;
    }
    let _ = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER).delete_subkey_all(REG);
    if let Some(d) = std::env::var_os("LOCALAPPDATA") {
        wipe_files(&PathBuf::from(d).join("HolyZapret"));
    }
}

fn explorer_arg(root: &Path, exe: Option<&Path>, others: bool) -> String {
    match exe.filter(|e| procs::under(e, root)) {
        _ if !others => format!("/select,\"{}\"", root.display()),
        Some(e) => format!("/select,\"{}\"", e.display()),
        None => format!("\"{}\"", root.display()),
    }
}

pub fn show(root: &Path, others: bool) {
    use std::os::windows::process::CommandExt;
    let arg = explorer_arg(root, std::env::current_exe().ok().as_deref(), others);
    let dir = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let _ = std::process::Command::new(dir.join("explorer.exe")).raw_arg(arg).current_dir(&dir).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_settings_files_are_deleted() {
        let dir = std::env::temp_dir().join(format!("hz-wipe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("rayoflight-folder")).unwrap();
        for f in ["rayoflight-memory.tsv", "RayOfLight.log", "last-pick.tsv", "crash.txt", "my notes.txt"] {
            fs::write(dir.join(f), "x").unwrap();
        }
        wipe_files(&dir);
        let mut left: Vec<String> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["my notes.txt", "rayoflight-folder"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folder_with_foreign_files_is_never_selected_as_a_whole() {
        let root = Path::new(r"C:\Загрузки");
        let exe = Path::new(r"c:\загрузки\HolyZapret Launcher.exe");
        assert_eq!(explorer_arg(root, Some(exe), false), "/select,\"C:\\Загрузки\"");
        assert_eq!(explorer_arg(root, Some(exe), true), "/select,\"c:\\загрузки\\HolyZapret Launcher.exe\"");
        assert_eq!(explorer_arg(root, Some(Path::new(r"D:\x.exe")), true), "\"C:\\Загрузки\"");
        assert_eq!(explorer_arg(root, None, true), "\"C:\\Загрузки\"");
    }

    #[test]
    fn nothing_is_wiped_until_removal_succeeds() {
        assert!(!WIPE.load(Ordering::SeqCst));
        before_exit();
    }

    #[test]
    fn files_go_to_the_bin_only_from_a_local_disk_and_never_from_sources() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        assert!(!can_recycle(repo));
        assert!(!can_recycle(Path::new(r"\\server\share\HolyZapret")));
        assert!(!can_recycle(Path::new("HolyZapret")));
        assert!(can_recycle(&std::env::temp_dir()));
    }
}
