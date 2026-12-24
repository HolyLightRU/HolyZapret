use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

const LEAST: u32 = 500;
const MOST: u32 = 51_000;
const PORTABLE: [&str; 2] = ["portable_mode.txt", "obs_portable_mode.txt"];

fn value(path: &Path, section: &str, key: &str) -> Option<String> {
    let mut here = false;
    for line in BufReader::new(std::fs::File::open(path).ok()?).lines() {
        let line = line.ok()?;
        let line = line.trim_start_matches('\u{feff}').trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            here = name == section;
        } else if here && let Some((k, v)) = line.split_once('=') && k.trim() == key {
            return Some(v.trim().to_string());
        }
    }
    None
}

fn config_dir(exe: Option<&Path>, appdata: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(root) = exe.and_then(|e| e.ancestors().nth(3)).filter(|r| PORTABLE.iter().any(|f| r.join(f).is_file())) {
        return Some(root.join("config").join("obs-studio"));
    }
    appdata.map(|d| d.join("obs-studio"))
}

fn profile(dir: &Path) -> Option<PathBuf> {
    let all = dir.join("basic").join("profiles");
    match ["user.ini", "global.ini"].iter().find_map(|f| value(&dir.join(f), "Basic", "ProfileDir")).filter(|n| !n.is_empty()) {
        Some(name) => {
            let mut parts = Path::new(&name).components();
            matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None)).then(|| all.join(&name))
        }
        None => {
            let mut dirs = std::fs::read_dir(all).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_dir());
            dirs.next().filter(|_| dirs.next().is_none())
        }
    }
}

fn advanced(dir: &Path) -> Option<u32> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("streamEncoder.json")).ok()?).ok()?;
    let steady = v.get("rate_control").and_then(|r| r.as_str()).is_none_or(|r| ["CBR", "VBR", "ABR"].iter().any(|k| r.eq_ignore_ascii_case(k)));
    v.get("bitrate").filter(|_| steady)?.as_u64()?.try_into().ok()
}

fn read(dir: &Path) -> Option<u32> {
    let p = profile(dir)?;
    let ini = p.join("basic.ini");
    let kbit = match value(&ini, "Output", "Mode").as_deref() {
        Some("Advanced") => advanced(&p),
        _ => value(&ini, "SimpleOutput", "VBitrate").and_then(|v| v.parse().ok()),
    };
    kbit.filter(|k| *k >= LEAST).map(|k| k.min(MOST))
}

pub fn bitrate(exe: Option<&Path>) -> Option<u32> {
    read(&config_dir(exe, std::env::var_os("APPDATA").map(PathBuf::from))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Obs(PathBuf);

    impl Obs {
        fn new(name: &str, files: &[(&str, &str)]) -> Obs {
            let dir = std::env::temp_dir().join(format!("hz-obs-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            for (f, text) in files {
                let p = dir.join(f);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, text).unwrap();
            }
            Obs(dir)
        }
    }

    impl Drop for Obs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SIMPLE: &str = "\u{feff}[General]\r\nName=Мой\r\n\r\n[Output]\r\nMode=Simple\r\n\r\n[AdvOut]\r\nVBitrate=1\r\n[SimpleOutput]\r\nFilePath=C:\\\\x\r\nVBitrate=20000\r\nABitrate=160\r\n";

    #[test]
    fn bitrate_comes_from_the_chosen_profile() {
        let o = Obs::new("simple", &[
            ("global.ini", "\u{feff}[Basic]\r\nProfile=Мой\r\nProfileDir=Мой профиль\r\n"),
            ("basic/profiles/Мой профиль/basic.ini", SIMPLE),
            ("basic/profiles/Другой/basic.ini", "[SimpleOutput]\nVBitrate=6000\n"),
        ]);
        assert_eq!(read(&o.0), Some(20000));
        fs::write(o.0.join("user.ini"), "[Basic]\nProfileDir=Другой\n").unwrap();
        assert_eq!(read(&o.0), Some(6000), "новые версии OBS пишут профиль в user.ini");
        fs::write(o.0.join("user.ini"), "[Basic]\nProfileDir=..\\profiles\\Другой\n").unwrap();
        assert_eq!(read(&o.0), None, "чужие папки не читаем");
    }

    #[test]
    fn advanced_mode_has_its_own_file() {
        let ini = "[Output]\nMode=Advanced\n[SimpleOutput]\nVBitrate=2500\n";
        let o = Obs::new("advanced", &[("basic/profiles/a/basic.ini", ini)]);
        let json = o.0.join("basic/profiles/a/streamEncoder.json");
        assert_eq!(read(&o.0), None, "битрейт простого режима тут не действует");
        for (text, want) in [
            (r#"{"bitrate":12000}"#, Some(12000)),
            (r#"{"bitrate":4500,"rate_control":"cbr"}"#, Some(4500)),
            (r#"{"bitrate":4500,"rate_control":"CQP","cqp":20}"#, None),
            (r#"{"rate_control":"CBR"}"#, None),
            (r#"{"bitrate":90000}"#, Some(MOST)),
            ("{", None),
        ] {
            fs::write(&json, text).unwrap();
            assert_eq!(read(&o.0), want, "{text}");
        }
    }

    #[test]
    fn unclear_settings_leave_the_choice_to_the_person() {
        let two = Obs::new("two", &[("basic/profiles/a/basic.ini", SIMPLE), ("basic/profiles/b/basic.ini", SIMPLE)]);
        assert_eq!(read(&two.0), None, "профилей два, какой выбран, неизвестно");
        let bare = Obs::new("bare", &[("basic/profiles/a/basic.ini", "[SimpleOutput]\nABitrate=160\n")]);
        assert_eq!(read(&bare.0), None, "значение по умолчанию OBS в файл не пишет");
        assert_eq!(read(Path::new("нет-такой-папки")), None);
        let low = Obs::new("low", &[("basic/profiles/a/basic.ini", "[SimpleOutput]\nVBitrate=40\n")]);
        assert_eq!(read(&low.0), None);
    }

    #[test]
    fn portable_obs_keeps_settings_next_to_itself() {
        let o = Obs::new("portable", &[("bin/64bit/obs64.exe", "")]);
        let exe = o.0.join("bin").join("64bit").join("obs64.exe");
        let home = Some(PathBuf::from("дом"));
        assert_eq!(config_dir(Some(&exe), home.clone()), Some(Path::new("дом").join("obs-studio")));
        fs::write(o.0.join("portable_mode.txt"), "").unwrap();
        assert_eq!(config_dir(Some(&exe), home), Some(o.0.join("config").join("obs-studio")));
        assert_eq!(config_dir(None, None), None);
    }

    #[test]
    #[ignore]
    fn own_obs_live() {
        println!("битрейт из OBS: {:?}", bitrate(None));
    }
}
