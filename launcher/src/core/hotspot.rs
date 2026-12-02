use windows::Networking::Connectivity::NetworkInformation;
use windows::Networking::NetworkOperators::{
    NetworkOperatorTetheringManager as Manager, NetworkOperatorTetheringOperationResult as Outcome, TetheringCapability as Capability,
    TetheringOperationStatus as Status, TetheringOperationalState as Operational,
};
use windows::core::HSTRING;

const LETTERS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
const GENERATED: usize = 12;
pub const NO_INTERNET: &str = "На компьютере нет подключения к интернету, поэтому Windows не может включить хот-спот";

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    On,
    #[default]
    Off,
    Changing,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    pub state: State,
    pub clients: u32,
    pub max: u32,
    pub ssid: String,
    pub password: Secret,
}

fn plain(e: windows::core::Error) -> String {
    let text = e.message();
    let text = text.trim();
    if text.is_empty() { format!("Windows вернула ошибку {:#010X}", e.code().0) } else { format!("Windows: {text}") }
}

fn capability_text(c: Capability) -> Option<&'static str> {
    Some(match c {
        Capability::Enabled => return None,
        Capability::DisabledByGroupPolicy => "Мобильный хот-спот запрещён настройками Windows на этом компьютере",
        Capability::DisabledByHardwareLimitation => "Wi-Fi адаптера нет, или он не умеет раздавать интернет",
        Capability::DisabledByOperator => "Мобильный оператор не разрешает раздавать интернет",
        Capability::DisabledBySku => "Эта версия Windows не поддерживает мобильный хот-спот",
        Capability::DisabledByRequiredAppNotInstalled => "Для хот-спота нужно приложение мобильного оператора",
        Capability::DisabledBySystemCapability => "Windows не разрешает программе управлять хот-спотом",
        _ => "Windows не может включить мобильный хот-спот и не говорит почему",
    })
}

fn status_text(s: Status) -> Option<&'static str> {
    Some(match s {
        Status::Success | Status::AlreadyOn => return None,
        Status::MobileBroadbandDeviceOff => "Модем мобильного интернета выключен",
        Status::WiFiDeviceOff => "Wi-Fi на компьютере выключен. Включите его и попробуйте ещё раз",
        Status::EntitlementCheckTimeout | Status::EntitlementCheckFailure => "Мобильный оператор не разрешил раздавать интернет",
        Status::OperationInProgress => "Windows ещё выполняет прошлое действие с хот-спотом. Подождите несколько секунд",
        Status::BluetoothDeviceOff => "Bluetooth на компьютере выключен",
        Status::NetworkLimitedConnectivity => "В сети, к которой подключён компьютер, нет доступа в интернет",
        Status::RadioRestriction => "Windows ограничила работу Wi-Fi. Проверьте режим «В самолёте»",
        Status::BandInterference => "Хот-споту мешает текущее подключение Wi-Fi. Попробуйте подключить компьютер к интернету кабелем",
        _ => "Windows не смогла изменить состояние хот-спота и не говорит почему",
    })
}

fn manager() -> Result<Manager, String> {
    let profile = NetworkInformation::GetInternetConnectionProfile().map_err(|_| NO_INTERNET.to_string())?;
    let capability = Manager::GetTetheringCapabilityFromConnectionProfile(&profile).map_err(plain)?;
    if let Some(text) = capability_text(capability) {
        return Err(text.into());
    }
    Manager::CreateFromConnectionProfile(&profile).map_err(plain)
}

fn state_of(m: &Manager) -> Result<State, String> {
    Ok(match m.TetheringOperationalState().map_err(plain)? {
        Operational::On => State::On,
        Operational::InTransition => State::Changing,
        _ => State::Off,
    })
}

fn view_of(m: &Manager) -> Result<View, String> {
    let state = state_of(m)?;
    let c = m.GetCurrentAccessPointConfiguration().map_err(plain)?;
    Ok(View {
        state,
        clients: m.ClientCount().unwrap_or(0),
        max: m.MaxClientCount().unwrap_or(0),
        ssid: c.Ssid().map_err(plain)?.to_string(),
        password: Secret(c.Passphrase().map_err(plain)?.to_string()),
    })
}

pub fn state() -> Result<State, String> {
    state_of(&manager()?)
}

pub fn is_on() -> bool {
    manager().and_then(|m| m.TetheringOperationalState().map_err(plain)).is_ok_and(|s| matches!(s, Operational::On | Operational::InTransition))
}

pub fn read() -> Result<View, String> {
    view_of(&manager()?)
}

fn finished(r: &Outcome) -> Result<(), String> {
    status_text(r.Status().map_err(plain)?).map_or(Ok(()), |t| Err(t.into()))
}

fn turn(m: &Manager, on: bool) -> Result<(), String> {
    let op = if on { m.StartTetheringAsync() } else { m.StopTetheringAsync() };
    finished(&op.map_err(plain)?.join().map_err(plain)?)
}

pub fn set(on: bool) -> Result<(), String> {
    let m = manager()?;
    let now = view_of(&m)?.state;
    if now == State::Changing {
        return Err(status_text(Status::OperationInProgress).unwrap_or_default().into());
    }
    if (now == State::On) == on { Ok(()) } else { turn(&m, on) }
}

fn steps(was_on: bool, mut stop: impl FnMut() -> Result<(), String>, mut write: impl FnMut() -> Result<(), String>, mut start: impl FnMut() -> Result<(), String>) -> Result<(), String> {
    if was_on {
        stop()?;
    }
    let saved = write();
    let started = if was_on { start() } else { Ok(()) };
    match (saved, started) {
        (Err(e), Err(s)) => Err(format!("{e}. Хот-спот после этого тоже не включился: {s}")),
        (Err(e), Ok(())) => Err(e),
        (Ok(()), Err(s)) => Err(format!("Имя и пароль сохранены, но хот-спот не включился: {s}")),
        (Ok(()), Ok(())) => Ok(()),
    }
}

pub fn save(ssid: &str, password: &Secret) -> Result<(), String> {
    check(ssid, password)?;
    let m = manager()?;
    let now = view_of(&m)?;
    if now.state == State::Changing {
        return Err(status_text(Status::OperationInProgress).unwrap_or_default().into());
    }
    if now.ssid == ssid && now.password == *password {
        return Ok(());
    }
    let write = || {
        let c = m.GetCurrentAccessPointConfiguration().map_err(plain)?;
        c.SetSsid(&HSTRING::from(ssid)).map_err(plain)?;
        c.SetPassphrase(&HSTRING::from(password.0.as_str())).map_err(plain)?;
        m.ConfigureAccessPointAsync(&c).map_err(plain)?.join().map_err(plain)
    };
    steps(now.state == State::On, || turn(&m, false), write, || turn(&m, true))
}

pub fn check(ssid: &str, password: &Secret) -> Result<(), String> {
    if ssid.trim().is_empty() {
        return Err("Введите имя сети".into());
    }
    if ssid.trim() != ssid || ssid.chars().any(char::is_control) {
        return Err("Уберите из имени сети пробелы по краям и скрытые знаки".into());
    }
    if ssid.len() > 32 {
        return Err("Имя слишком длинное. Сократите его".into());
    }
    let p = password.0.as_bytes();
    if !(8..=63).contains(&p.len()) || !p.iter().all(|b| (0x20..=0x7E).contains(b)) {
        return Err("Пароль: от 8 до 63 латинских букв, цифр или знаков".into());
    }
    Ok(())
}

pub fn new_password() -> Result<Secret, String> {
    let limit = 256 - 256 % LETTERS.len();
    let mut out = String::new();
    while out.len() < GENERATED {
        let mut buf = [0u8; 32];
        getrandom::fill(&mut buf).map_err(|_| "Windows не дала случайные числа, придумайте пароль сами".to_string())?;
        for b in buf {
            if out.len() < GENERATED && (b as usize) < limit {
                out.push(LETTERS[b as usize % LETTERS.len()] as char);
            }
        }
    }
    Ok(Secret(out))
}

pub fn wifi_code(ssid: &str, password: &Secret) -> String {
    let esc = |s: &str| {
        let mut o = String::with_capacity(s.len() + 4);
        for c in s.chars() {
            if matches!(c, '\\' | ';' | ',' | ':' | '"') {
                o.push('\\');
            }
            o.push(c);
        }
        o
    };
    format!("WIFI:T:WPA;S:{};P:{};;", esc(ssid), esc(&password.0))
}

pub fn report_lines(view: Option<&Result<View, String>>, live: Option<&super::ray::HotspotLive>) -> Vec<String> {
    let mut out = vec![match view {
        Some(Ok(v)) => format!(
            "В Windows: {}, устройств {} из {}",
            match v.state {
                State::On => "включён",
                State::Off => "выключен",
                State::Changing => "переключается",
            },
            v.clients,
            v.max
        ),
        Some(Err(e)) => format!("В Windows: недоступен, {e}"),
        None => "В Windows: состояние не проверялось".into(),
    }];
    out.push(format!("Обход для хот-спота: {}", if super::settings::ray_hotspot() { "разрешён" } else { "не включали" }));
    if let Some(l) = live {
        out.push(format!(
            "В движке: {}, хот-спот {}, устройств за 5 минут {}, пакетов не отправлено {}{}{}",
            if l.open { "обход работает" } else { "обход не работает" },
            if l.found { "найден" } else { "не найден" },
            l.guests.len(),
            l.failed,
            if l.looped { ", сработала защита от петли" } else { "" },
            l.error.as_ref().map(|e| format!(", ошибка: {e}")).unwrap_or_default()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(s: &str) -> Secret {
        Secret(s.into())
    }

    #[test]
    fn password_never_shows_up_in_debug_or_report() {
        let v = View { state: State::On, clients: 2, max: 8, ssid: "МояСеть".into(), password: secret("very-secret-1") };
        assert!(!format!("{v:?}").contains("very-secret"));
        let text = report_lines(Some(&Ok(v)), None).join("\n");
        assert!(text.contains("включён, устройств 2 из 8"), "{text}");
        assert!(!text.contains("very-secret") && !text.contains("МояСеть"), "{text}");
    }

    #[test]
    fn name_and_password_follow_wifi_rules() {
        let ok = secret("12345678");
        assert!(check("MyPC", &ok).is_ok() && check(&"a".repeat(32), &ok).is_ok() && check(&"я".repeat(16), &ok).is_ok());
        assert!(check("", &ok).is_err() && check("   ", &ok).is_err() && check(" a", &ok).is_err() && check("a\tb", &ok).is_err());
        assert!(check(&"a".repeat(33), &ok).is_err() && check(&"я".repeat(17), &ok).is_err(), "длина считается в байтах");
        assert!(check("a", &secret(&"x".repeat(63))).is_ok() && check("a", &secret("with space!~")).is_ok());
        for bad in ["1234567", "парольпароль", "12345678\n", &"x".repeat(64)] {
            assert!(check("a", &secret(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn generated_passwords_are_valid_and_differ() {
        let all: std::collections::HashSet<String> = (0..50).map(|_| new_password().unwrap().0).collect();
        assert_eq!(all.len(), 50);
        for p in &all {
            assert_eq!(p.len(), GENERATED);
            assert!(check("a", &secret(p)).is_ok() && p.bytes().all(|b| LETTERS.contains(&b)), "{p}");
        }
    }

    #[test]
    fn special_signs_are_escaped_in_the_qr_code() {
        assert_eq!(wifi_code("MyPC", &secret("12345678")), "WIFI:T:WPA;S:MyPC;P:12345678;;");
        assert_eq!(wifi_code("a;b,c:d", &secret("p\\q\"r;12")), "WIFI:T:WPA;S:a\\;b\\,c\\:d;P:p\\\\q\\\"r\\;12;;");
    }

    #[test]
    fn hotspot_is_turned_back_on_even_if_saving_failed() {
        use std::cell::RefCell;
        let run = |was_on: bool, stop: bool, write: bool, start: bool| {
            let log = RefCell::new(Vec::new());
            let step = |name: &'static str, ok: bool| {
                let log = &log;
                move || {
                    log.borrow_mut().push(name);
                    if ok { Ok(()) } else { Err(format!("{name} не вышло")) }
                }
            };
            let r = steps(was_on, step("стоп", stop), step("запись", write), step("старт", start));
            (r, log.into_inner())
        };
        assert_eq!(run(true, true, true, true), (Ok(()), vec!["стоп", "запись", "старт"]));
        assert_eq!(run(false, true, true, true), (Ok(()), vec!["запись"]));
        assert_eq!(run(true, true, false, true), (Err("запись не вышло".into()), vec!["стоп", "запись", "старт"]));
        assert_eq!(run(true, false, true, true), (Err("стоп не вышло".into()), vec!["стоп"]));
        let (r, _) = run(true, true, true, false);
        assert!(r.unwrap_err().starts_with("Имя и пароль сохранены"));
        let (r, _) = run(true, true, false, false);
        assert!(r.unwrap_err().contains("тоже не включился"));
    }

    #[test]
    fn every_refusal_is_explained() {
        assert!(capability_text(Capability::Enabled).is_none());
        assert!((1..=9).all(|i| capability_text(Capability(i)).is_some_and(|t| !t.is_empty())));
        assert!(status_text(Status::Success).is_none() && status_text(Status::AlreadyOn).is_none());
        assert!((1..=12).filter(|i| *i != 9).all(|i| status_text(Status(i)).is_some_and(|t| !t.is_empty())));
    }

    #[test]
    #[ignore]
    fn hotspot_is_read_live() {
        match read() {
            Ok(v) => println!("{:?}, устройств {} из {}, имя {} знаков, пароль {} знаков", v.state, v.clients, v.max, v.ssid.chars().count(), v.password.0.len()),
            Err(e) => println!("{e}"),
        }
    }
}
