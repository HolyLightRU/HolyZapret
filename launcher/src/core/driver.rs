use super::service::{self, ServiceState};
use super::{procs, run_hidden};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use winreg::RegKey;
use winreg::enums::HKEY_LOCAL_MACHINE;

const NAMES: [&str; 2] = ["WinDivert", "WinDivert14"];
const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    Unload,
    Keep,
    Blocked,
}

fn plan(file: Option<&Path>, root: Option<&Path>, users: &[String]) -> Plan {
    if users.is_empty() {
        return Plan::Unload;
    }
    match (file, root) {
        (Some(f), Some(r)) if !procs::under(f, r) => Plan::Keep,
        (_, Some(_)) => Plan::Blocked,
        (_, None) => Plan::Keep,
    }
}

fn clean(image: &str) -> PathBuf {
    let s = image.trim().trim_matches('"');
    PathBuf::from(s.strip_prefix(r"\??\").unwrap_or(s))
}

fn file(name: &str) -> Option<PathBuf> {
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(format!(r"System\CurrentControlSet\Services\{name}"))
        .ok()?
        .get_value::<String, _>("ImagePath")
        .ok()
        .map(|s| clean(&s))
}

pub fn release(root: Option<&Path>) -> Result<Option<String>, String> {
    let loaded: Vec<&str> = NAMES.into_iter().filter(|n| service::query(n) != ServiceState::NotInstalled).collect();
    if loaded.is_empty() {
        return Ok(None);
    }
    let users = procs::using_windivert(root);
    let who = users.join(", ");
    let mut kept = None;
    for name in loaded {
        match plan(file(name).as_deref(), root, &users) {
            Plan::Blocked => return Err(format!("Драйвер WinDivert нужен другой программе: {who}. Закройте её и повторите")),
            Plan::Keep => {
                kept = Some(format!("Драйвер WinDivert оставлен: им пользуется {who}"));
                continue;
            }
            Plan::Unload => {}
        }
        run_hidden("sc", &["stop", name]);
        run_hidden("sc", &["delete", name]);
        let until = Instant::now() + WAIT;
        while service::query(name) != ServiceState::NotInstalled {
            if Instant::now() >= until {
                if super::appcheck::active() {
                    return Err("Драйвер WinDivert нужен «Проверке программы». Остановите её и повторите".into());
                }
                return Err("Драйвер WinDivert не выгрузился: возможно, им пользуется другая программа. Закройте другие программы обхода и повторите".into());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_of_another_program_is_never_stopped() {
        let root = Some(Path::new(r"C:\HZ"));
        let ours = Some(Path::new(r"C:\HZ\bin\WinDivert64.sys"));
        let other = Some(Path::new(r"D:\Other\WinDivert64.sys"));
        let users = vec!["goodbyedpi.exe".to_string()];
        assert_eq!(plan(ours, root, &[]), Plan::Unload);
        assert_eq!(plan(other, root, &[]), Plan::Unload);
        assert_eq!(plan(ours, root, &users), Plan::Blocked);
        assert_eq!(plan(None, root, &users), Plan::Blocked);
        assert_eq!(plan(other, root, &users), Plan::Keep);
        assert_eq!(plan(ours, None, &users), Plan::Keep);
    }

    #[test]
    fn driver_path_is_read_from_the_service() {
        assert_eq!(clean(r"\??\C:\Моя папка\bin\WinDivert64.sys"), PathBuf::from(r"C:\Моя папка\bin\WinDivert64.sys"));
        assert_eq!(clean(r#""C:\HZ\WinDivert64.sys""#), PathBuf::from(r"C:\HZ\WinDivert64.sys"));
    }
}
