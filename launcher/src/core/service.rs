use super::paths::Paths;
use super::strategy::{self, Strategy};
use super::{kill_process, process_running, run_hidden};
use std::os::windows::process::CommandExt;
use std::process::Command;
use winreg::RegKey;
use winreg::enums::*;

pub const SERVICE: &str = "zapret";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceState {
    Running,
    Stopped,
    NotInstalled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owner {
    Ours,
    Foreign(std::path::PathBuf),
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub service: ServiceState,
    pub windivert: ServiceState,
    pub engine_running: bool,
    pub installed_strategy: Option<String>,
    pub game: super::gamefilter::GameFilter,
    pub owner: Owner,
    pub foreign_engines: Vec<std::path::PathBuf>,
}

impl Status {
    pub fn active_strategy(&self) -> Option<&str> {
        if self.service != ServiceState::NotInstalled && self.owner == Owner::Ours {
            self.installed_strategy.as_deref()
        } else {
            None
        }
    }

    pub fn foreign_dir(&self) -> Option<&std::path::Path> {
        match &self.owner {
            Owner::Foreign(d) if self.service != ServiceState::NotInstalled => Some(d),
            _ => None,
        }
    }
}

pub fn query(name: &str) -> ServiceState {
    let (ok, out) = run_hidden("sc", &["query", name]);
    if !ok {
        return ServiceState::NotInstalled;
    }
    if out.contains("RUNNING") { ServiceState::Running } else { ServiceState::Stopped }
}

pub fn status(paths: &Paths) -> Status {
    use super::procs;
    let key = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(r"System\CurrentControlSet\Services\zapret").ok();
    let installed_strategy = key.as_ref().and_then(|k| k.get_value::<String, _>("zapret-discord-youtube").ok());
    let image = key.as_ref().and_then(|k| k.get_value::<String, _>("ImagePath").ok());
    let service_exe = image.as_deref().and_then(procs::exe_from_command);
    let owner = match &service_exe {
        Some(p) if procs::under(p, &paths.root) => Owner::Ours,
        Some(p) => Owner::Foreign(procs::install_dir(p)),
        None => Owner::Unknown,
    };
    let running = procs::list(&procs::ENGINES);
    let mut foreign_engines: Vec<std::path::PathBuf> = Vec::new();
    for p in running.iter().filter_map(|p| p.path.as_ref()) {
        if !procs::under(p, &paths.root) {
            let d = procs::install_dir(p);
            if !foreign_engines.contains(&d) {
                foreign_engines.push(d);
            }
        }
    }
    let windivert = match query("WinDivert") {
        ServiceState::NotInstalled => query("WinDivert14"),
        s => s,
    };
    Status {
        service: query(SERVICE),
        windivert,
        engine_running: !running.is_empty(),
        installed_strategy,
        game: super::gamefilter::load(paths),
        owner,
        foreign_engines,
    }
}

pub fn stop_engines() {
    kill_process("HolyZapret.exe");
    kill_process("winws.exe");
    kill_process(super::ray::EXE);
}


pub fn apply_variant(s: &Strategy) {
    let Some((name, _)) = &s.ray else { return };
    super::settings::set_ray_experiment("adaptive");
    match name.strip_prefix("quic-") {
        Some(q) => super::settings::set_ray_quic(q),
        None => {
            super::settings::set_ray_start(if name == "adaptive" { "" } else { name });
            if super::settings::ray_quic().is_empty() || name == "adaptive" {
                super::settings::set_ray_quic("adaptive");
            }
        }
    }
}

fn command(paths: &Paths, _s: &Strategy) -> anyhow::Result<String> {
    super::ray::command(paths).ok_or_else(|| anyhow::anyhow!("нет {}", paths.bin().join(super::ray::EXE).display()))
}

fn installed_command() -> Option<String> {
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"System\CurrentControlSet\Services\zapret")
        .ok()?
        .get_value::<String, _>("ImagePath")
        .ok()
}

pub fn legacy_installed() -> bool {
    installed_command().is_some_and(|c| {
        let l = c.to_lowercase();
        l.contains("holyzapret.exe") || l.contains("winws.exe")
    }) || super::ray::installed()
}

pub fn stale(paths: &Paths) -> bool {
    match (installed_command(), super::ray::command(paths)) {
        (Some(old), Some(fresh)) => !same_command(&old, &fresh) || !super::ray::config_current(paths),
        _ => false,
    }
}

fn same_command(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    norm(a) == norm(b)
}

pub struct Paused {
    strategy: String,
    running: bool,
}

pub fn pause_ours(paths: &Paths) -> Option<Paused> {
    let st = status(paths);
    let strategy = st.active_strategy()?.to_string();
    let running = hold("обновление или сброс настроек");
    Some(Paused { strategy, running })
}

pub fn resume(paths: &Paths, p: Paused) -> anyhow::Result<String> {
    let Some(s) = strategy::discover(paths).into_iter().find(|s| s.id == p.strategy) else {
        if p.running {
            start()?;
        }
        anyhow::bail!("варианта «{}» больше нет, служба осталась прежней", p.strategy);
    };
    let fresh = command(paths, &s)?;
    super::ray::write_config(paths, &super::ray::new_stamp())?;
    if installed_command().is_some_and(|old| same_command(&old, &fresh)) {
        if p.running {
            start()?;
            return Ok(format!("Служба снова запущена с «{}»", s.name));
        }
        return Ok(format!("Настройки службы («{}») не изменились", s.name));
    }
    install(paths, &s)?;
    if !p.running {
        run_hidden("net", &["stop", SERVICE]);
    }
    Ok(format!("Служба переустановлена с «{}»", s.name))
}

pub fn resume_fitting(paths: &Paths, p: Paused) -> anyhow::Result<String> {
    let _op = exclusive();
    let engine = super::ray::exe(paths).ok_or_else(|| anyhow::anyhow!("не найден {}", super::ray::EXE))?;
    let args = super::ray::fitting_args(paths, &engine)?;
    super::ray::write_args(paths, &args, &super::ray::new_stamp())?;
    if !p.running {
        return Ok("Настройки службы готовы".into());
    }
    start()?;
    let mut steady = 0;
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(250));
        steady = if query(SERVICE) == ServiceState::Running { steady + 1 } else { 0 };
        if steady == 8 {
            return Ok("Защита снова включена".into());
        }
    }
    anyhow::bail!("служба не запустилась. Включите защиту на главной")
}

pub fn install_variant(paths: &Paths, s: &Strategy) -> anyhow::Result<String> {
    apply_variant(s);
    install(paths, s)
}

static OP: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn exclusive() -> std::sync::MutexGuard<'static, ()> {
    OP.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn install(paths: &Paths, s: &Strategy) -> anyhow::Result<String> {
    let _op = exclusive();
    super::lists::ensure_user_files(&paths.exp_lists())?;
    let command = command(paths, s)?;
    let exists = query(SERVICE) != ServiceState::NotInstalled;
    if exists {
        let out = sc_raw(&sc_args("config", &command))?;
        if !out.status.success() {
            anyhow::bail!("sc config: {}. Служба осталась прежней", String::from_utf8_lossy(&out.stdout).trim());
        }
        run_hidden("net", &["stop", SERVICE]);
    }
    super::ray::remove();
    stop_engines();
    super::ray::write_config(paths, &super::ray::new_stamp())?;
    super::rules::seed_memory(paths);
    if !exists {
        let out = sc_raw(&sc_args("create", &command))?;
        if !out.status.success() {
            anyhow::bail!("sc create: {}", String::from_utf8_lossy(&out.stdout).trim());
        }
    }
    run_hidden("sc", &["description", SERVICE, "HolyZapret: обход блокировок, движок RayOfLight"]);
    let (ok, o) = run_hidden("sc", &["start", SERVICE]);
    if !ok {
        anyhow::bail!("служба создана, но не запустилась: {o}");
    }
    let (_, _) = run_hidden(
        "reg",
        &[
            "add", r"HKLM\System\CurrentControlSet\Services\zapret", "/v", "zapret-discord-youtube",
            "/t", "REG_SZ", "/d", &s.id, "/f",
        ],
    );
    release();
    super::settings::set_last_strategy(&s.id);
    Ok(format!("Служба установлена: {}", super::ray::install_label(s)))
}

pub const APPLIED: &str = "Настройки применены, служба не перезапускалась";

fn apply_live(paths: &Paths) -> bool {
    let _op = exclusive();
    let Some(fresh) = super::ray::command(paths) else { return false };
    if query(SERVICE) != ServiceState::Running || !installed_command().is_some_and(|old| same_command(&old, &fresh)) {
        return false;
    }
    if super::lists::ensure_user_files(&paths.exp_lists()).is_err() {
        return false;
    }
    let stamp = super::ray::new_stamp();
    super::ray::write_config(paths, &stamp).is_ok() && super::ray::applied(paths, &stamp, std::time::Duration::from_secs(6))
}

pub fn refresh(paths: &Paths, s: &Strategy) -> anyhow::Result<String> {
    if apply_live(paths) {
        return Ok(APPLIED.into());
    }
    install(paths, s)
}

pub fn start() -> anyhow::Result<()> {
    let (ok, out) = run_hidden("sc", &["start", SERVICE]);
    if !ok {
        anyhow::bail!("{}", out.trim());
    }
    release();
    Ok(())
}

const HELD: &str = "service-held.txt";

fn held_file() -> Option<std::path::PathBuf> {
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("HolyZapret");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir.join(HELD))
}

pub fn hold(why: &str) -> bool {
    if query(SERVICE) != ServiceState::Running {
        return false;
    }
    if let Some(f) = held_file() {
        let _ = std::fs::write(f, why);
    }
    run_hidden("net", &["stop", SERVICE]);
    true
}

fn release() {
    if let Some(f) = held_file() {
        let _ = std::fs::remove_file(f);
    }
}

pub fn recover_held(paths: &Paths) -> Option<Result<String, String>> {
    let f = held_file()?;
    let why = std::fs::read_to_string(&f).ok()?;
    let _ = std::fs::remove_file(&f);
    let _op = exclusive();
    if status(paths).active_strategy().is_none() || query(SERVICE) != ServiceState::Stopped {
        return None;
    }
    stop_engines();
    Some(match start() {
        Ok(()) => Ok(format!("Защита снова включена: прошлый раз лаунчер остановил её ({}) и закрылся, не включив обратно", why.trim())),
        Err(e) => Err(format!("Не удалось снова включить защиту после прошлого запуска: {e}. Включите её на главной")),
    })
}

pub fn unload_windivert() -> anyhow::Result<()> {
    if process_running("HolyZapret.exe") || process_running("winws.exe") || process_running(super::ray::EXE) {
        anyhow::bail!("драйвер занят движком, сначала выключите защиту");
    }
    match super::driver::release(None) {
        Ok(None) => Ok(()),
        Ok(Some(why)) | Err(why) => anyhow::bail!("{why}"),
    }
}

pub fn restart() -> anyhow::Result<()> {
    run_hidden("net", &["stop", SERVICE]);
    start()
}

fn sc_args(verb: &str, command: &str) -> String {
    let bin_path = command.replace('"', "\\\"");
    format!("{verb} {SERVICE} binPath= \"{bin_path}\" DisplayName= \"HolyZapret\" start= auto")
}

fn sc_raw(raw: &str) -> std::io::Result<std::process::Output> {
    Command::new(crate::core::system_tool("sc")).raw_arg(raw).creation_flags(CREATE_NO_WINDOW).output()
}

fn remove_quiet() {
    run_hidden("net", &["stop", SERVICE]);
    run_hidden("sc", &["delete", SERVICE]);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dropped {
    Removed,
    Absent,
    Foreign(std::path::PathBuf),
    Stuck,
}

fn image(name: &str) -> Option<std::path::PathBuf> {
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(format!(r"System\CurrentControlSet\Services\{name}"))
        .ok()?
        .get_value::<String, _>("ImagePath")
        .ok()
        .and_then(|c| super::procs::exe_from_command(&c))
}

pub fn protecting(paths: &Paths) -> bool {
    image(SERVICE).is_some_and(|p| super::procs::under(&p, &paths.root)) && query(SERVICE) == ServiceState::Running
}

pub fn drop_ours(name: &str, root: &std::path::Path) -> Dropped {
    let _op = exclusive();
    if query(name) == ServiceState::NotInstalled {
        return Dropped::Absent;
    }
    match image(name) {
        Some(p) if super::procs::under(&p, root) => {}
        Some(p) => return Dropped::Foreign(super::procs::install_dir(&p)),
        None => return Dropped::Stuck,
    }
    run_hidden("net", &["stop", name]);
    run_hidden("sc", &["delete", name]);
    for _ in 0..20 {
        if query(name) == ServiceState::NotInstalled {
            return Dropped::Removed;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Dropped::Stuck
}

pub fn remove() -> Result<String, String> {
    release();
    let (text, driver) = remove_all(None)?;
    Ok(match driver {
        Ok(None) => text,
        Ok(Some(why)) | Err(why) => format!("{text}. {why}"),
    })
}

pub fn remove_fully(root: &std::path::Path) -> Result<String, String> {
    super::appcheck::unload(std::time::Duration::from_secs(3));
    let (text, driver) = remove_all(Some(root))?;
    driver.map(|_| text)
}

type Driver = Result<Option<String>, String>;

fn remove_all(root: Option<&std::path::Path>) -> Result<(String, Driver), String> {
    let _op = exclusive();
    let existed = query(SERVICE) != ServiceState::NotInstalled;
    remove_quiet();
    super::ray::remove();
    kill_process("HolyZapret.exe");
    kill_process("winws.exe");
    let driver = super::driver::release(root);
    if super::settings::ray_gateway() {
        let _ = super::gateway::apply(false);
    }
    if query(SERVICE) != ServiceState::NotInstalled || super::ray::installed() {
        return Err("Не удалось удалить службу: нужны права администратора. Запустите лаунчер от имени администратора".into());
    }
    let text = if existed { "Служба HolyZapret удалена" } else { "Служба не была установлена, процессы остановлены" };
    Ok((text.into(), driver))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_compare_ignores_spacing_and_case() {
        let a = r#""C:\HZ\bin\HolyZapret.exe"  --wf-tcp=80,443 --hostlist="C:\HZ\lists\a.txt""#;
        let b = r#""c:\hz\bin\HolyZapret.exe" --wf-tcp=80,443 --hostlist="C:\HZ\lists\a.txt" "#;
        assert!(same_command(a, b));
        assert!(!same_command(a, &a.replace("443", "443,2053")));
    }

    #[test]
    fn service_command_is_quoted_the_same_for_create_and_config() {
        let cmd = r#""C:\Hz\bin\RayOfLight.exe" --service --lists "C:\Hz\exp-list""#;
        let c = sc_args("create", cmd);
        assert_eq!(c, r#"create zapret binPath= "\"C:\Hz\bin\RayOfLight.exe\" --service --lists \"C:\Hz\exp-list\"" DisplayName= "HolyZapret" start= auto"#);
        assert_eq!(sc_args("config", cmd).strip_prefix("config"), c.strip_prefix("create"));
    }
}
