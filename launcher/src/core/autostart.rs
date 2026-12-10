use super::run_hidden;
use std::path::{Path, PathBuf};

pub const TASK: &str = "HolyZapret Launcher";
pub const TRAY_ARG: &str = "--tray";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn task_xml(exe: &Path, user: &str) -> String {
    let exe = xml_escape(&exe.display().to_string());
    let user = xml_escape(user);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Запуск лаунчера HolyZapret в трее при входе в Windows</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>{TRAY_ARG}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

fn user() -> String {
    let name = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(d) if !d.is_empty() => format!("{d}\\{name}"),
        _ => name,
    }
}

pub fn enabled() -> bool {
    run_hidden("schtasks", &["/Query", "/TN", TASK]).0
}

fn command_of(xml: &str) -> Option<PathBuf> {
    let text = xml.split("<Command>").nth(1)?.split("</Command>").next()?.trim();
    let text = text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&amp;", "&");
    let text = text.trim_matches('"');
    (!text.is_empty()).then(|| PathBuf::from(text))
}

pub fn target() -> Option<PathBuf> {
    let dir = std::env::var_os("SystemRoot").map(PathBuf::from)?;
    let bytes = std::fs::read(dir.join("System32").join("Tasks").join(TASK)).ok()?;
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        String::from_utf16_lossy(&bytes[2..].chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect::<Vec<_>>())
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    command_of(&text)
}

pub fn set(on: bool) -> anyhow::Result<()> {
    set_exe(on, &std::env::current_exe()?)
}

pub fn set_exe(on: bool, exe: &Path) -> anyhow::Result<()> {
    if !on {
        let (ok, out) = run_hidden("schtasks", &["/Delete", "/TN", TASK, "/F"]);
        if !ok && enabled() {
            anyhow::bail!("{}", out.trim());
        }
        return Ok(());
    }
    let xml = task_xml(exe, &user());
    let dir = super::fresh_temp("holyzapret-autostart")?;
    let path = dir.join("task.xml");
    let mut bytes = vec![0xFF, 0xFE];
    for u in xml.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(&path, bytes)?;
    let p = path.display().to_string();
    let (ok, out) = run_hidden("schtasks", &["/Create", "/TN", TASK, "/XML", &p, "/F"]);
    let _ = std::fs::remove_dir_all(&dir);
    if !ok {
        anyhow::bail!("{}", out.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_has_safe_settings() {
        let x = task_xml(Path::new(r"C:\A & B\HolyZapret Launcher.exe"), r"PC\user");
        assert!(x.contains(r"<Command>C:\A &amp; B\HolyZapret Launcher.exe</Command>"));
        assert!(x.contains("<Arguments>--tray</Arguments>"));
        assert_eq!(command_of(&x), Some(PathBuf::from(r"C:\A & B\HolyZapret Launcher.exe")));
        assert_eq!(command_of("<Task></Task>"), None);
        assert!(x.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(x.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(x.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(x.contains(r"<UserId>PC\user</UserId>"));
    }
}

