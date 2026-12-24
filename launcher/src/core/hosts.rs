use super::net::{self, RAW_BASE};
use super::paths::Paths;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(super) fn hosts_file() -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    PathBuf::from(root).join(r"System32\drivers\etc\hosts")
}

fn parse_pair(line: &str) -> Option<(&str, &str)> {
    let mut it = line.split_whitespace();
    Some((it.next()?, it.next()?))
}

const RETIRED: [(&str, &str); 1] = [("45.155.204.190", "api.github.com")];

fn retired(line: &str) -> bool {
    let body = line.split('#').next().unwrap_or("");
    let mut it = body.split_whitespace();
    let (Some(ip), Some(name), None) = (it.next(), it.next(), it.next()) else { return false };
    RETIRED.iter().any(|(i, n)| *i == ip && n.eq_ignore_ascii_case(name))
}

fn without_retired(text: &str) -> Option<String> {
    if !text.lines().any(retired) {
        return None;
    }
    let mut out = text.lines().filter(|l| !retired(l)).collect::<Vec<_>>().join("\r\n");
    out.push_str("\r\n");
    Some(out)
}

pub fn drop_retired() -> bool {
    let hosts = hosts_file();
    let Ok(text) = fs::read_to_string(&hosts) else { return false };
    without_retired(&text).is_some_and(|out| fs::write(&hosts, out).is_ok())
}

pub fn download_list(paths: &Paths) -> anyhow::Result<()> {
    let text = net::get_text(&format!("{RAW_BASE}lists/hosts-list.txt"))?;
    fs::create_dir_all(paths.lists())?;
    fs::write(paths.lists().join("hosts-list.txt"), text)?;
    Ok(())
}

pub fn apply(paths: &Paths) -> anyhow::Result<Vec<String>> {
    let list = fs::read_to_string(paths.lists().join("hosts-list.txt"))?;
    let hosts = hosts_file();
    let mut log = Vec::new();

    let old_text = fs::read_to_string(&hosts).unwrap_or_default();
    if hosts.exists() {
        fs::copy(&hosts, hosts.with_extension("bak"))?;
    }

    let mut order: Vec<String> = Vec::new();
    let mut mappings: HashMap<String, (String, String)> = HashMap::new();
    for line in list.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        if let Some((ip, domain)) = parse_pair(line) {
            let key = domain.to_lowercase();
            if !mappings.contains_key(&key) {
                order.push(key.clone());
            }
            mappings.insert(key, (ip.to_string(), domain.to_string()));
        }
    }

    let mut updated: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut old_domains: HashSet<String> = HashSet::new();
    for line in old_text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            updated.push(line.to_string());
            continue;
        }
        if retired(line) {
            log.push(format!("Убрано: {t}"));
            continue;
        }
        match parse_pair(line) {
            Some((_, domain)) => {
                let key = domain.to_lowercase();
                old_domains.insert(key.clone());
                if mappings.contains_key(&key) || !seen.insert(key) {
                    continue;
                }
                updated.push(line.to_string());
            }
            None => updated.push(line.to_string()),
        }
    }

    for key in order {
        let (ip, domain) = &mappings[&key];
        if old_domains.contains(&key) {
            log.push(format!("Обновлено: {domain} → {ip}"));
        } else {
            log.push(format!("Добавлено: {ip} {domain}"));
        }
        updated.push(format!("{ip} {domain}"));
    }

    let mut out = updated.join("\r\n");
    out.push_str("\r\n");
    fs::write(&hosts, out)?;
    Ok(log)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    Unreadable,
    Ignored,
}

const USERS: &str = "S-1-5-32-545";
const DNS_SERVICE: [&str; 5] = [USERS, "S-1-1-0", "S-1-5-11", "S-1-5-20", "S-1-5-6"];

fn opens_for_dns(rules: &[(bool, u32, String)]) -> bool {
    const READ: u32 = 0x1 | 0x8000_0000 | 0x1000_0000;
    rules.iter().find(|(_, mask, sid)| mask & READ != 0 && DNS_SERVICE.contains(&sid.as_str())).is_some_and(|(allow, ..)| *allow)
}

fn rules(path: &Path) -> Option<Vec<(bool, u32, String)>> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, INHERIT_ONLY_ACE};
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut dacl, mut sd) = (std::ptr::null_mut::<ACL>(), std::ptr::null_mut());
    unsafe {
        if GetNamedSecurityInfoW(name.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, std::ptr::null_mut(), std::ptr::null_mut(), &mut dacl, std::ptr::null_mut(), &mut sd) != 0 {
            return None;
        }
        let mut out = (!dacl.is_null()).then(Vec::new);
        if let Some(out) = out.as_mut() {
            for i in 0..(*dacl).AceCount as u32 {
                let mut p = std::ptr::null_mut();
                if GetAce(dacl, i, &mut p) == 0 {
                    continue;
                }
                let head = *(p as *const ACE_HEADER);
                if head.AceType > 1 || head.AceFlags as u32 & INHERIT_ONLY_ACE != 0 {
                    continue;
                }
                let ace = p as *const ACCESS_ALLOWED_ACE;
                let mut text = std::ptr::null_mut();
                if ConvertSidToStringSidW(std::ptr::addr_of!((*ace).SidStart) as _, &mut text) != 0 {
                    let len = (0..).take_while(|n| *text.add(*n) != 0).count();
                    out.push((head.AceType == 0, (*ace).Mask, String::from_utf16_lossy(std::slice::from_raw_parts(text, len))));
                    LocalFree(text as _);
                }
            }
        }
        LocalFree(sd as _);
        out
    }
}

fn readable(path: &Path) -> bool {
    rules(path).is_none_or(|r| opens_for_dns(&r))
}

pub fn unreadable() -> bool {
    static SEEN: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    match *seen {
        Some((at, bad)) if at.elapsed() < Duration::from_secs(3) => bad,
        _ => {
            let bad = !readable(&hosts_file());
            *seen = Some((Instant::now(), bad));
            bad
        }
    }
}

fn verdict(found: &[IpAddr], ip: IpAddr, readable: bool) -> Option<Trouble> {
    match (!found.is_empty() && found.iter().all(|a| *a == ip), readable) {
        (true, _) => None,
        (_, false) => Some(Trouble::Unreadable),
        _ => Some(Trouble::Ignored),
    }
}

pub fn check(name: &str, ip: IpAddr) -> Option<Trouble> {
    let mut last = None;
    for i in 0..5 {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(300));
        }
        let found: Vec<IpAddr> = (name, 443u16).to_socket_addrs().map(|a| a.map(|a| a.ip()).collect()).unwrap_or_default();
        last = verdict(&found, ip, readable(&hosts_file()));
        if last != Some(Trouble::Ignored) {
            break;
        }
    }
    last
}

fn allow(path: &Path) -> bool {
    super::run_hidden("icacls", &[&path.to_string_lossy(), "/grant", &format!("*{USERS}:(RX)")]);
    readable(path)
}

pub fn allow_reading() -> Result<(), String> {
    let done = allow(&hosts_file());
    super::run_hidden("ipconfig", &["/flushdns"]);
    done.then_some(()).ok_or_else(|| "Windows не дала изменить права на файл hosts".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_closed_for_the_dns_service_is_noticed_and_opened() {
        let dir = std::env::temp_dir().join(format!("hz-acl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hosts");
        fs::write(&file, "x").unwrap();
        let me = format!("{}:(F)", std::env::var("USERNAME").unwrap());
        let (ok, text) = crate::core::run_hidden("icacls", &[&file.to_string_lossy(), "/inheritance:r", "/grant:r", &me, "*S-1-5-18:(F)", "*S-1-5-32-544:(F)"]);
        assert!(ok, "{text}");
        assert!(!readable(&file), "{:?}", rules(&file));
        assert!(allow(&file) && readable(&file), "{:?}", rules(&file));
        assert_eq!(fs::read(&file).unwrap(), b"x");
        fs::remove_dir_all(&dir).unwrap();
        assert!(readable(&file), "нет файла - нет и вопроса к правам");
    }

    #[test]
    fn rules_are_read_in_order() {
        let r = |allow, mask, sid: &str| (allow, mask, sid.to_string());
        assert!(!opens_for_dns(&[]));
        assert!(!opens_for_dns(&[r(true, 0x1F01FF, "S-1-5-18"), r(true, 0x1F01FF, "S-1-5-32-544")]));
        assert!(opens_for_dns(&[r(true, 0x1200A9, USERS)]) && opens_for_dns(&[r(true, 0x1000_0000, "S-1-1-0")]));
        assert!(!opens_for_dns(&[r(false, 0x1, "S-1-1-0"), r(true, 0x1200A9, USERS)]), "запрет сильнее");
        assert!(!opens_for_dns(&[r(true, 0x100000, USERS)]), "без чтения не считается");
    }

    #[test]
    fn record_works_only_when_windows_gives_that_address_alone() {
        let (a, b): (IpAddr, IpAddr) = ([1, 1, 1, 1].into(), [2, 2, 2, 2].into());
        assert_eq!(verdict(&[a, a], a, false), None);
        assert_eq!(verdict(&[a, b], a, false), Some(Trouble::Unreadable));
        assert_eq!(verdict(&[b], a, true), Some(Trouble::Ignored));
        assert_eq!(verdict(&[], a, true), Some(Trouble::Ignored));
    }

    #[test]
    fn dead_github_address_is_removed_and_the_rest_kept() {
        let text = "# x\r\n127.0.0.1 localhost\r\n45.155.204.190 api.github.com\r\n45.155.204.190 API.GitHub.com # old\r\n1.2.3.4 api.github.com\r\n45.155.204.190 api.individual.githubcopilot.com\r\n";
        let out = without_retired(text).unwrap();
        assert_eq!(out, "# x\r\n127.0.0.1 localhost\r\n1.2.3.4 api.github.com\r\n45.155.204.190 api.individual.githubcopilot.com\r\n");
        assert!(without_retired(&out).is_none());
    }
}
