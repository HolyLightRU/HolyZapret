use super::paths::Paths;
use std::cmp::Ordering;
use std::fmt;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const API: &str = "https://api.github.com/repos/HolyLightRU/HolyZapret/releases/latest";
const ALL: &str = "https://api.github.com/repos/HolyLightRU/HolyZapret/releases?per_page=30";
const PAGES: &str = "https://github.com/HolyLightRU/HolyZapret/releases";
const TMP_DIR: &str = ".update.tmp";
const SKIP_DIRS: [&str; 4] = ["launcher", ".git", ".idea", TMP_DIR];
const LOCKING: [&str; 2] = ["HolyZapret.exe", "winws.exe"];
const MAX_DOWNLOAD: u64 = 200 * 1024 * 1024;
const MAX_UNPACKED: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub zip_url: String,
    pub sha_url: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub version: String,
    pub updated: usize,
    pub added: usize,
    pub unchanged: usize,
    pub preserved: usize,
    pub moved: usize,
    pub self_replaced: bool,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Версия {}: обновлено файлов — {}, новых — {}, без изменений — {}, сохранено ваших — {}",
            self.version, self.updated, self.added, self.unchanged, self.preserved
        )?;
        if self.moved > 0 {
            write!(f, ". Батники переехали в папку scripts, старые копии из корня убраны — {}", self.moved)?;
        }
        if self.self_replaced {
            write!(f, ". Лаунчер обновлён и сейчас перезапустится")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    Replace,
    Keep,
    Skip,
}

fn agent(secs: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(secs)))
        .user_agent("HolyZapret-Launcher")
        .build()
        .into()
}

fn strip_v(tag: &str) -> &str {
    let t = tag.trim();
    t.strip_prefix(['v', 'V']).unwrap_or(t)
}

#[cfg(test)]
fn parse_release(json: &str) -> anyhow::Result<Release> {
    release_of(&serde_json::from_str(json)?)
}

fn parse_stable(json: &str) -> anyhow::Result<Release> {
    let v: serde_json::Value = serde_json::from_str(json)?;
    let rel = release_of(&v)?;
    if v["prerelease"].as_bool() == Some(true) || is_test(&rel.version) {
        anyhow::bail!("GitHub предложил тестовую версию {} вместо обычного релиза", rel.version);
    }
    Ok(rel)
}

fn parse_newest(json: &str) -> anyhow::Result<Release> {
    let v: serde_json::Value = serde_json::from_str(json)?;
    let list = v.as_array().ok_or_else(|| anyhow::anyhow!("в ответе GitHub нет списка релизов"))?;
    let mut best: Option<(Version, Release)> = None;
    for r in list {
        if r["draft"].as_bool() != Some(false) {
            continue;
        }
        let Some(pre) = r["prerelease"].as_bool() else { continue };
        let Ok(rel) = release_of(r) else { continue };
        let Some(ver) = Version::parse(&rel.version).filter(|v| !pre || v.is_test()) else { continue };
        if rel.sha_url.is_some() && best.as_ref().is_none_or(|(b, _)| ver > *b) {
            best = Some((ver, rel));
        }
    }
    best.map(|(_, rel)| rel).ok_or_else(|| anyhow::anyhow!("на GitHub нет подходящих версий"))
}

fn release_of(v: &serde_json::Value) -> anyhow::Result<Release> {
    let tag = v["tag_name"].as_str().ok_or_else(|| anyhow::anyhow!("в ответе GitHub нет версии"))?;
    let version = strip_v(tag).to_string();
    if version.is_empty() {
        anyhow::bail!("в ответе GitHub пустая версия");
    }
    let assets: Vec<(String, String)> = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let url = a["browser_download_url"].as_str()?;
            let name = a["name"].as_str().unwrap_or(url.rsplit('/').next().unwrap_or(url));
            Some((name.to_lowercase(), url.to_string()))
        })
        .collect();
    let zips: Vec<&(String, String)> = assets.iter().filter(|(name, _)| name.ends_with(".zip")).collect();
    let (zip_name, zip_url) = zips
        .iter()
        .find(|(name, _)| name.starts_with("holy-zapret"))
        .or_else(|| zips.first())
        .map(|(n, url)| (n.clone(), url.clone()))
        .ok_or_else(|| anyhow::anyhow!("в релизе {version} нет zip-архива"))?;
    let sha_url = assets.iter().find(|(name, _)| *name == format!("{zip_name}.sha256")).map(|(_, url)| url.clone());
    Ok(Release { version, zip_url, sha_url })
}

pub fn latest(test: bool) -> anyhow::Result<Release> {
    let url = if test { ALL } else { API };
    let api = super::fetch::with_retry(2, || {
        let json = agent(20).get(url).header("Accept", "application/vnd.github+json").call()?.body_mut().read_to_string()?;
        if test { parse_newest(&json) } else { parse_stable(&json) }
    });
    match api {
        Ok(rel) => Ok(rel),
        Err(e) => from_pages(test).map_err(|_| e),
    }
}

fn from_pages(test: bool) -> anyhow::Result<Release> {
    let tag = if test {
        let atom = agent(20).get(&format!("{PAGES}.atom")).call()?.body_mut().read_to_string()?;
        newest_tag(&atom).ok_or_else(|| anyhow::anyhow!("на GitHub нет подходящих версий"))?
    } else {
        let quiet: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .user_agent("HolyZapret-Launcher")
            .max_redirects(0)
            .build()
            .into();
        let resp = quiet.get(&format!("{PAGES}/latest")).call()?;
        let place = resp.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or("");
        tag_in(place).ok_or_else(|| anyhow::anyhow!("GitHub не назвал последнюю версию"))?
    };
    let rel = release_by_tag(&tag).ok_or_else(|| anyhow::anyhow!("непонятная версия на GitHub"))?;
    if !test && is_test(&rel.version) {
        anyhow::bail!("GitHub предложил тестовую версию {} вместо обычного релиза", rel.version);
    }
    Ok(rel)
}

fn tag_in(text: &str) -> Option<String> {
    let rest = &text[text.find("/releases/tag/")? + "/releases/tag/".len()..];
    let tag: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-').collect();
    (!tag.is_empty() && tag.len() <= 40 && Version::parse(&tag).is_some()).then_some(tag)
}

fn newest_tag(atom: &str) -> Option<String> {
    atom.match_indices("/releases/tag/")
        .filter_map(|(i, _)| tag_in(&atom[i..]))
        .filter_map(|t| Version::parse(&t).map(|v| (v, t)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, t)| t)
}

fn release_by_tag(tag: &str) -> Option<Release> {
    let version = strip_v(tag).to_string();
    Version::parse(&version)?;
    let zip_url = format!("{PAGES}/download/{tag}/Holy-Zapret-{version}.zip");
    Some(Release { sha_url: Some(format!("{zip_url}.sha256")), version, zip_url })
}

pub fn notes(version: &str) -> anyhow::Result<String> {
    let url = format!("https://api.github.com/repos/HolyLightRU/HolyZapret/releases/tags/v{}", strip_v(version));
    let json = agent(15).get(&url).header("Accept", "application/vnd.github+json").call()?.body_mut().read_to_string()?;
    let v: serde_json::Value = serde_json::from_str(&json)?;
    let body = v["body"].as_str().unwrap_or("").trim().to_string();
    if body.is_empty() {
        anyhow::bail!("у релиза {version} нет описания");
    }
    Ok(body)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Mark {
    Number(u64),
    Word(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Version {
    numbers: Vec<u64>,
    marks: Vec<Mark>,
}

impl Version {
    fn parse(text: &str) -> Option<Version> {
        let text = strip_v(text);
        let text = text.split_once('+').map_or(text, |(v, _)| v);
        let (main, tail) = text.split_once('-').map_or((text, None), |(m, t)| (m, Some(t)));
        let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
        let mut numbers = main.split('.').map(|p| p.parse().ok().filter(|_| digits(p))).collect::<Option<Vec<u64>>>()?;
        while numbers.len() > 1 && numbers.last() == Some(&0) {
            numbers.pop();
        }
        let mark = |p: &str| {
            if digits(p) {
                p.parse().ok().map(Mark::Number)
            } else {
                (!p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).then(|| Mark::Word(p.to_string()))
            }
        };
        let marks = tail.map_or(Some(Vec::new()), |t| t.split('.').map(mark).collect())?;
        Some(Version { numbers, marks })
    }

    fn is_test(&self) -> bool {
        !self.marks.is_empty()
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.numbers.cmp(&other.numbers).then_with(|| match (self.is_test(), other.is_test()) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => self.marks.cmp(&other.marks),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn is_test(version: &str) -> bool {
    Version::parse(version).is_some_and(|v| v.is_test())
}

pub fn is_newer(local: &str, remote: &str) -> bool {
    match (Version::parse(local), Version::parse(remote)) {
        (Some(l), Some(r)) => r > l,
        (None, Some(_)) => true,
        (_, None) => false,
    }
}

fn parts(rel: &Path) -> Vec<String> {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect()
}

fn rule(rel: &Path) -> Rule {
    let p = parts(rel);
    let Some(name) = p.last() else { return Rule::Skip };
    if SKIP_DIRS.contains(&p[0].as_str()) {
        return Rule::Skip;
    }
    if name == ".gitignore" || name.ends_with(".old") || p == ["bin", "game_filter.enabled"] {
        return Rule::Skip;
    }
    if name.ends_with("-user.txt") || p == ["lists", "my-sites.txt"] {
        return Rule::Keep;
    }
    Rule::Replace
}

#[cfg(test)]
fn protected(rel: &Path) -> bool {
    rule(rel) != Rule::Replace
}

fn safe_rel(name: &str) -> Option<PathBuf> {
    let mut p = PathBuf::new();
    for seg in name.split(['/', '\\']) {
        match seg {
            "" | "." => continue,
            ".." => return None,
            s if s.contains(':') || s.chars().any(|c| c.is_control()) => return None,
            s => p.push(s),
        }
    }
    (!p.as_os_str().is_empty()).then_some(p)
}

pub(crate) fn extract(bytes: &[u8], target: &Path) -> anyhow::Result<usize> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
    let mut written = 0;
    let mut total = 0u64;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i)?;
        if f.is_dir() || f.is_symlink() || f.enclosed_name().is_none() {
            continue;
        }
        let Some(rel) = std::str::from_utf8(f.name_raw()).ok().and_then(safe_rel) else { continue };
        let mut data = Vec::new();
        (&mut f).take(MAX_UNPACKED - total + 1).read_to_end(&mut data)?;
        total += data.len() as u64;
        if total > MAX_UNPACKED {
            anyhow::bail!("архив обновления распаковывается в слишком большой объём");
        }
        let out = target.join(&rel);
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&out, data)?;
        written += 1;
    }
    Ok(written)
}

fn is_release_root(dir: &Path) -> bool {
    ["RayOfLight.exe", "HolyZapret.exe"].iter().any(|f| dir.join("bin").join(f).is_file())
}

pub(crate) fn release_root(tmp: &Path) -> anyhow::Result<PathBuf> {
    if is_release_root(tmp) {
        return Ok(tmp.to_path_buf());
    }
    let found: Vec<PathBuf> = fs::read_dir(tmp)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && is_release_root(p))
        .collect();
    match found.as_slice() {
        [one] => Ok(one.clone()),
        _ => anyhow::bail!("в архиве нет bin\\RayOfLight.exe — это не похоже на сборку HolyZapret"),
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let t = e.file_type()?;
        if t.is_dir() {
            walk(&e.path(), out)?;
        } else if t.is_file() {
            out.push(e.path());
        }
    }
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase(),
        _ => false,
    }
}

fn same_content(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) if ma.len() == mb.len() => matches!((fs::read(a), fs::read(b)), (Ok(x), Ok(y)) if x == y),
        _ => false,
    }
}

fn old_path(dest: &Path) -> PathBuf {
    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let first = dest.with_file_name(format!("{name}.old"));
    if !first.exists() || fs::remove_file(&first).is_ok() {
        return first;
    }
    (1..)
        .map(|i| dest.with_file_name(format!("{name}.{i}.old")))
        .find(|p| !p.exists() || fs::remove_file(p).is_ok())
        .unwrap_or(first)
}

fn replace_in_use(src: &Path, dest: &Path) -> anyhow::Result<()> {
    let old = old_path(dest);
    fs::rename(dest, &old)
        .map_err(|e| anyhow::anyhow!("файл {} занят и не может быть заменён: {e}", dest.display()))?;
    if let Err(e) = fs::copy(src, dest) {
        let _ = fs::rename(&old, dest);
        anyhow::bail!("не удалось записать {}: {e}", dest.display());
    }
    Ok(())
}

fn put(src: &Path, dest: &Path, self_exe: Option<&Path>) -> anyhow::Result<bool> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if dest.exists() && self_exe.is_some_and(|exe| same_path(dest, exe)) {
        replace_in_use(src, dest)?;
        return Ok(true);
    }
    match fs::copy(src, dest) {
        Ok(_) => Ok(false),
        Err(_) if dest.is_file() => replace_in_use(src, dest).map(|_| false),
        Err(e) => anyhow::bail!("не удалось записать {}: {e}", dest.display()),
    }
}

struct Undo {
    dir: PathBuf,
    steps: Vec<(PathBuf, Option<PathBuf>)>,
}

impl Undo {
    fn new(dir: PathBuf) -> Undo {
        Undo { dir, steps: Vec::new() }
    }

    fn before(&mut self, rel: &Path, dest: &Path) -> anyhow::Result<()> {
        if !dest.is_file() {
            self.steps.push((dest.to_path_buf(), None));
            return Ok(());
        }
        let keep = self.dir.join(rel);
        if let Some(parent) = keep.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(dest, &keep).map_err(|e| anyhow::anyhow!("не удалось сохранить копию {}: {e}", rel.display()))?;
        self.steps.push((dest.to_path_buf(), Some(keep)));
        Ok(())
    }

    fn roll_back(&self, self_exe: Option<&Path>) -> usize {
        let mut failed = 0;
        for (dest, keep) in self.steps.iter().rev() {
            let ok = match keep {
                Some(k) => put(k, dest, self_exe).is_ok(),
                None => !dest.exists() || fs::remove_file(dest).is_ok() || fs::rename(dest, old_path(dest)).is_ok(),
            };
            if !ok {
                failed += 1;
            }
        }
        failed
    }
}

fn copy_over(src_root: &Path, root: &Path, self_exe: Option<&Path>, sum: &mut Summary, undo: &mut Undo) -> anyhow::Result<()> {
    let mut files = Vec::new();
    walk(src_root, &mut files)?;
    files.sort();
    for src in files {
        let rel = src.strip_prefix(src_root)?.to_path_buf();
        let dest = root.join(&rel);
        let existed = dest.exists();
        if existed && !dest.is_file() {
            anyhow::bail!("вместо файла {} лежит папка — удалите её и повторите", rel.display());
        }
        match rule(&rel) {
            Rule::Skip => continue,
            Rule::Keep if existed => sum.preserved += 1,
            Rule::Replace if existed && same_content(&src, &dest) => sum.unchanged += 1,
            _ => {
                undo.before(&rel, &dest)?;
                if put(&src, &dest, self_exe)? {
                    sum.self_replaced = true;
                }
                if existed {
                    sum.updated += 1;
                } else {
                    sum.added += 1;
                }
            }
        }
    }
    Ok(())
}

fn install_zip(paths: &Paths, bytes: &[u8], version: &str) -> anyhow::Result<Summary> {
    let tmp = paths.root.join(TMP_DIR);
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    fs::create_dir_all(&tmp)?;
    let result = (|| -> anyhow::Result<Summary> {
        if extract(bytes, &tmp)? == 0 {
            anyhow::bail!("архив обновления пуст");
        }
        let src = release_root(&tmp)?;
        let self_exe = std::env::current_exe().ok();
        let mut sum = Summary { version: version.to_string(), ..Default::default() };
        let mut undo = Undo::new(tmp.join(".backup"));
        if let Err(e) = copy_over(&src, &paths.root, self_exe.as_deref(), &mut sum, &mut undo) {
            let failed = undo.roll_back(self_exe.as_deref());
            if failed == 0 {
                anyhow::bail!("{e}. Обновление отменено, прежние файлы возвращены");
            }
            anyhow::bail!("{e}. Обновление отменено, но {failed} файлов вернуть не удалось: скачайте архив с GitHub заново");
        }
        sum.moved = tidy_root(&src, &paths.root);
        Ok(sum)
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

const LEGACY_DIRS: [&str; 2] = ["additional", "experimental"];
const RETIRED: [&str; 3] = ["auto_update.bat", "general.bat", "MAX.bat"];
const RETIRED_PATHS: [&str; 23] = [
    "bin/cygwin1.dll",
    "lists/list-discord.txt",
    "lists/zapret-hosts.txt",
    "lists/zapret-hosts-auto.txt",
    "lists/ipset-amazonaws.txt",
    "lists/ipset-cloudflare.txt",
    "lists/ipset-discord.txt",
    "lists/ipset-warframe.txt",
    "lists/cidr_manager.py",
    "lists/list-general.txt",
    "lists/list-google.txt",
    "lists/list-exclude.txt",
    "lists/ipset-exclude.txt",

    "utils/optimal_strategies.txt",
    "utils/test zapret.ps1",
    "bin/4pda.bin",
    "bin/dht_get_peers.bin",
    "bin/http_iana_org.bin",
    "bin/quic_initial_dbankcloud_ru.bin",
    "bin/stun.bin",
    "bin/tls_clienthello_4pda_to.bin",
    "bin/tls_clienthello_max_ru.bin",
    "bin/wireguard_initiation.bin",
];

fn tidy_root(src: &Path, root: &Path) -> usize {
    let scripts = src.join("scripts");
    if !scripts.is_dir() {
        return 0;
    }
    let mut n = 0;
    for f in RETIRED {
        if scripts.join(f).exists() {
            continue;
        }
        for old in [root.join(f), root.join("scripts").join(f)] {
            if old.is_file() && fs::remove_file(&old).is_ok() {
                n += 1;
            }
        }
    }
    if let Ok(rd) = fs::read_dir(&scripts) {
        for e in rd.flatten() {
            let name = e.file_name();
            let old = root.join(&name);
            if e.path().is_file() && old.is_file() && fs::remove_file(&old).is_ok() {
                n += 1;
            }
        }
    }
    for rel in RETIRED_PATHS {
        let old = root.join(rel);
        if !src.join(rel).exists() && old.is_file() && fs::remove_file(&old).is_ok() {
            n += 1;
        }
    }
    for d in LEGACY_DIRS {
        if scripts.join(d).is_dir() {
            continue;
        }
        for dir in [root.join("scripts").join(d), root.join(d)] {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("bat")) && fs::remove_file(&p).is_ok() {
                    n += 1;
                }
            }
            let _ = fs::remove_dir(&dir);
        }
    }
    for d in LEGACY_DIRS {
        let (new, old) = (scripts.join(d), root.join(d));
        if !new.is_dir() || !old.is_dir() {
            continue;
        }
        if let Ok(rd) = fs::read_dir(&new) {
            for e in rd.flatten() {
                let f = old.join(e.file_name());
                if f.is_file() && fs::remove_file(&f).is_ok() {
                    n += 1;
                }
            }
        }
        let _ = fs::remove_dir(&old);
    }
    n
}

fn ensure_stopped() -> anyhow::Result<()> {
    if let Some(image) = LOCKING.iter().find(|i| super::process_running(i)) {
        anyhow::bail!("Сначала выключите защиту: запущен {image}, он держит файлы, которые нужно обновить");
    }
    Ok(())
}

pub fn check_sha(bytes: &[u8], listed: &str) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let want = listed
        .split_whitespace()
        .next()
        .map(|h| h.trim_start_matches('\u{feff}').to_ascii_lowercase())
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow::anyhow!("файл с хешем архива испорчен"))?;
    let got: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
    if got != want {
        anyhow::bail!("архив скачался повреждённым или был подменён: хеш не совпадает. Попробуйте ещё раз позже");
    }
    Ok(())
}

pub fn download(rel: &Release, progress: Option<&super::fetch::Progress>) -> anyhow::Result<Vec<u8>> {
    let Some(sha_url) = &rel.sha_url else {
        anyhow::bail!("в релизе {} нет файла с хешем архива, обновитесь вручную с GitHub", rel.version);
    };
    let listed = String::from_utf8_lossy(&super::fetch::download(sha_url, 4096, None)?).to_string();
    let bytes = super::fetch::download(&rel.zip_url, MAX_DOWNLOAD, progress)?;
    check_sha(&bytes, &listed)?;
    Ok(bytes)
}

pub fn is_source(root: &Path) -> bool {
    root.join("launcher").join("Cargo.toml").is_file()
}

pub fn with_unpacked<T>(bytes: &[u8], job: impl FnOnce(&Path) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let dir = super::fresh_temp("holyzapret-check")?;
    let r = extract(bytes, &dir).and_then(|_| release_root(&dir)).and_then(|root| job(&root));
    let _ = fs::remove_dir_all(&dir);
    r
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leave {
    Update,
    Back,
    Stay,
}

pub fn after_test_channel(local: &str, stable: &str) -> Leave {
    match (Version::parse(local), Version::parse(stable)) {
        (Some(l), Some(s)) if s > l => Leave::Update,
        (Some(l), Some(s)) if l.is_test() && s < l => Leave::Back,
        _ => Leave::Stay,
    }
}

pub fn offered(local: &str, remote: &str, test_build: bool) -> bool {
    is_newer(local, remote) || (test_build && !is_test(local) && !is_test(remote) && Version::parse(local).is_some_and(|l| Version::parse(remote) == Some(l)))
}

pub fn install(paths: &Paths, rel: &Release, bytes: &[u8]) -> anyhow::Result<Summary> {
    ensure_stopped()?;
    install_zip(paths, bytes, &rel.version)
}

fn collect_old(dir: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(t) = e.file_type() else { continue };
        let child = rel.join(e.file_name());
        if t.is_dir() {
            if !SKIP_DIRS.contains(&parts(&child)[0].as_str()) {
                collect_old(&e.path(), &child, out);
            }
        } else if t.is_file() && e.file_name().to_string_lossy().to_lowercase().ends_with(".old") {
            out.push(e.path());
        }
    }
}

pub fn cleanup_old(paths: &Paths) -> usize {
    let _ = fs::remove_dir_all(paths.root.join(TMP_DIR));
    let mut found = Vec::new();
    collect_old(&paths.root, Path::new(""), &mut found);
    found.iter().filter(|p| fs::remove_file(p).is_ok()).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hz-su-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn old_root_scripts_are_removed_after_move() {
        let base = std::env::temp_dir().join(format!("hz-tidy-{}", std::process::id()));
        let (src, root) = (base.join("src"), base.join("root"));
        for (rel, body) in [("scripts/general.bat", "x"), ("scripts/manager.bat", "x"), ("scripts/additional/a.bat", "x")] {
            put_file(&src, rel, body);
        }
        for (rel, body) in [("general.bat", "old"), ("manager.bat", "old"), ("mine.bat", "keep"), ("additional/a.bat", "old"), ("additional/own.bat", "keep")] {
            put_file(&root, rel, body);
        }
        assert_eq!(tidy_root(&src, &root), 3);
        assert!(!root.join("general.bat").exists() && !root.join("manager.bat").exists());
        assert!(root.join("mine.bat").is_file() && root.join("additional").join("own.bat").is_file());
        assert!(!root.join("additional").join("a.bat").exists());
        assert_eq!(tidy_root(&root, &root), 0);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn retired_strategy_is_removed_on_update() {
        let base = std::env::temp_dir().join(format!("hz-retired-{}", std::process::id()));
        let (src, root) = (base.join("src"), base.join("root"));
        put_file(&src, "scripts/general.bat", "new");
        put_file(&root, "auto_update.bat", "old");
        put_file(&root, "scripts/auto_update.bat", "old");
        put_file(&root, "scripts/general.bat", "new");
        assert_eq!(tidy_root(&src, &root), 2);
        assert!(!root.join("auto_update.bat").exists() && !root.join("scripts").join("auto_update.bat").exists());
        assert!(root.join("scripts").join("general.bat").is_file());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn winws_leftovers_are_removed_on_update() {
        let base = std::env::temp_dir().join(format!("hz-winws-{}", std::process::id()));
        let (src, root) = (base.join("src"), base.join("root"));
        put_file(&src, "scripts/manager.bat", "new");
        put_file(&src, "bin/RayOfLight.exe", "new");
        for f in ["scripts/general.bat", "scripts/MAX.bat", "scripts/experimental/R08 general, SNI vk.com.bat", "scripts/additional/additional (ALT 1).bat", "bin/4pda.bin", "utils/optimal_strategies.txt"] {
            put_file(&root, f, "old");
        }
        put_file(&root, "scripts/my own.bat", "mine");
        put_file(&root, "bin/tls_clienthello_www_google_com.bin", "keep");
        assert_eq!(tidy_root(&src, &root), 6);
        assert!(!root.join("scripts/experimental").exists() && !root.join("scripts/additional").exists());
        assert!(!root.join("scripts/general.bat").exists() && !root.join("bin/4pda.bin").exists() && !root.join("utils/optimal_strategies.txt").exists());
        assert_eq!(read(&root, "scripts/my own.bat"), "mine");
        assert_eq!(read(&root, "bin/tls_clienthello_www_google_com.bin"), "keep");
        assert!(is_release_root(&src));
        let _ = fs::remove_dir_all(&base);
    }

    fn put_file(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn read(root: &Path, rel: &str) -> String {
        fs::read_to_string(root.join(rel)).unwrap()
    }

    fn build_zip(prefix: &str, entries: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let o = zip::write::SimpleFileOptions::default();
            for (name, body) in entries {
                z.start_file(format!("{prefix}{name}"), o).unwrap();
                z.write_all(body.as_bytes()).unwrap();
            }
            z.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn release_json_parsed() {
        let json = r#"{"tag_name":"v2.0.2","assets":[
            {"name":"notes.txt","browser_download_url":"https://x/notes.txt"},
            {"name":"other.zip","browser_download_url":"https://x/other.zip"},
            {"name":"Holy-Zapret-2.0.2.zip","browser_download_url":"https://x/Holy-Zapret-2.0.2.zip"},
            {"name":"Holy-Zapret-2.0.2.zip.sha256","browser_download_url":"https://x/Holy-Zapret-2.0.2.zip.sha256"}]}"#;
        let r = parse_release(json).unwrap();
        assert_eq!(r.version, "2.0.2");
        assert_eq!(r.zip_url, "https://x/Holy-Zapret-2.0.2.zip");
        assert_eq!(r.sha_url.as_deref(), Some("https://x/Holy-Zapret-2.0.2.zip.sha256"));
        let hello = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(check_sha(b"hello", &format!("{hello}  Holy-Zapret.zip\r\n")).is_ok());
        assert!(check_sha(b"hello", &format!("\u{feff}{}", hello.to_uppercase())).is_ok());
        assert!(check_sha(b"hellO", hello).is_err());
        assert!(check_sha(b"hello", "abc").is_err());
        let r = parse_release(r#"{"tag_name":"2.1","assets":[{"browser_download_url":"https://x/a.zip"}]}"#).unwrap();
        assert_eq!((r.version.as_str(), r.zip_url.as_str(), r.sha_url.as_deref()), ("2.1", "https://x/a.zip", None));
        assert!(parse_release(r#"{"tag_name":"v1","assets":[]}"#).is_err());
        assert!(parse_release(r#"{"message":"Not Found"}"#).is_err());
        assert!(parse_release("not json").is_err());
        let _: fn(bool) -> anyhow::Result<Release> = latest;
        let _: fn(&Release, Option<&super::super::fetch::Progress>) -> anyhow::Result<Vec<u8>> = download;
        let _: fn(&Paths, &Release, &[u8]) -> anyhow::Result<Summary> = install;
    }

    #[test]
    fn versions_compared_numerically() {
        assert!(is_newer("2.0.9", "2.0.10"));
        assert!(!is_newer("2.0.10", "2.0.9"));
        assert!(!is_newer("2.0.2", "2.0.2"));
        assert!(!is_newer("2.0", "2.0.0"));
        assert!(is_newer("2.0", "2.0.1"));
        assert!(is_newer("v2.0.2", "2.0.3"));
        assert!(is_newer("1.9.9", "v2.0.0"));
        assert!(!is_newer("abc", "abc"));
        assert!(is_newer("abc", "2.0.0"));
        assert!(is_newer("2.0.0-beta", "2.0.0"));
        assert!(!is_newer("2.0.2", ""));
        assert!(!is_newer("2.0.2", "abc") && !is_newer("2.0.2", "3.0.x") && !is_newer("2.0.2", "3.+1"), "непонятную версию не ставим");
    }

    #[test]
    fn test_versions_stand_between_releases() {
        let order = ["3.3.0", "3.3.1", "3.4.0-alpha", "3.4.0-beta", "3.4.0-beta.1", "3.4.0-beta.2", "3.4.0-beta.10", "3.4.0-rc.1", "3.4.0", "3.4.1-beta.1", "3.4.1"];
        for (i, a) in order.iter().enumerate() {
            for (j, b) in order.iter().enumerate() {
                assert_eq!(is_newer(a, b), j > i, "{a} и {b}");
            }
        }
        assert!(is_newer("v3.4.0-beta.1", "V3.4.0-beta.2") && !is_newer("3.4-beta.1", "3.4.0-beta.1"));
        assert!(!is_newer("3.4.0+a", "3.4.0+b"), "метка сборки не делает версию новее");
        assert!(is_test("v3.4.0-beta.1") && !is_test("3.4.0") && !is_test("3.4.0+a-b"));
        for bad in ["3.4.0-", "3.4.0-beta..1", "3.4.0-бета", "-beta.1", "3..4", ""] {
            assert!(Version::parse(bad).is_none() && !is_test(bad) && !is_newer("3.3.0", bad), "{bad}");
        }
    }

    #[test]
    fn leaving_the_test_channel_offers_the_right_thing() {
        assert_eq!(after_test_channel("3.4.0-beta.2", "3.3.0"), Leave::Back);
        assert_eq!(after_test_channel("3.4.0-beta.2", "3.4.0"), Leave::Update);
        assert_eq!(after_test_channel("3.4.0", "3.4.0"), Leave::Stay);
        assert_eq!(after_test_channel("3.4.0", "3.3.0"), Leave::Stay, "обычную версию не понижаем");
        assert_eq!(after_test_channel("3.4.0-beta.2", "непонятно"), Leave::Stay);
        assert!(offered("3.3.0", "3.4.0-beta.1", false) && !offered("3.4.0-beta.1", "3.3.0", true) && !offered("3.4.0-beta.1", "3.4.0-beta.1", true));
        assert!(offered("3.3.1", "3.3.1", true) && !offered("3.3.1", "3.3.1", false) && offered("3.4.0-beta.1", "3.4.0", false));
    }

    #[test]
    fn source_folder_and_unpacked_check_folder() {
        let root = temp("source");
        assert!(!is_source(&root));
        put_file(&root, "launcher/Cargo.toml", "x");
        assert!(is_source(&root));
        let _ = fs::remove_dir_all(&root);
        let zip = build_zip("", &release_entries());
        let mut seen = PathBuf::new();
        let r = with_unpacked(&zip, |p| {
            seen = p.to_path_buf();
            assert!(p.join("bin").is_dir());
            anyhow::bail!("отказ") as anyhow::Result<()>
        });
        assert!(r.is_err() && !seen.exists(), "папка проверки удаляется и после отказа");
        assert!(with_unpacked(b"not a zip", |_| Ok(())).is_err());
    }

    fn entry(tag: &str, pre: bool, draft: bool, sha: bool) -> String {
        let name = format!("Holy-Zapret-{}.zip", strip_v(tag));
        let hash = if sha { format!(r#",{{"name":"{name}.sha256","browser_download_url":"https://x/{name}.sha256"}}"#) } else { String::new() };
        format!(r#"{{"tag_name":"{tag}","prerelease":{pre},"draft":{draft},"assets":[{{"name":"{name}","browser_download_url":"https://x/{name}"}}{hash}]}}"#)
    }

    #[test]
    fn ordinary_channel_never_takes_a_test_version() {
        assert_eq!(parse_stable(&entry("v3.4.0", false, false, true)).unwrap().version, "3.4.0");
        assert!(parse_stable(&entry("v3.4.0-beta.1", true, false, true)).is_err());
        assert!(parse_stable(&entry("v3.4.0-beta.1", false, false, true)).is_err(), "тестовая версия без пометки");
        assert!(parse_stable(&entry("v3.4.0", true, false, true)).is_err(), "обычный номер с пометкой пре-релиза");
    }

    #[test]
    fn test_channel_takes_the_newest_complete_version() {
        let pick = |list: &[String]| parse_newest(&format!("[{}]", list.join(","))).map(|r| r.version);
        let beta = |n: u32| entry(&format!("v3.4.0-beta.{n}"), true, false, true);
        let old = entry("v3.3.0", false, false, true);
        assert_eq!(pick(&[beta(2), old.clone(), beta(10), beta(9)]).unwrap(), "3.4.0-beta.10", "важен номер, а не порядок");
        assert_eq!(pick(&[beta(3), entry("v3.4.0", false, false, true)]).unwrap(), "3.4.0", "обычный релиз новее его тестовых версий");
        assert_eq!(pick(&[entry("v3.5.0-beta.1", true, true, true), beta(1)]).unwrap(), "3.4.0-beta.1", "черновик");
        assert_eq!(pick(&[entry("v3.5.0-beta.1", true, false, false), beta(1)]).unwrap(), "3.4.0-beta.1", "нет хеша");
        assert_eq!(pick(&[entry("v3.5.0", true, false, true), beta(1)]).unwrap(), "3.4.0-beta.1", "обычный номер с пометкой пре-релиза");
        assert_eq!(pick(&[entry("nightly", true, false, true), r#"{"tag_name":"v9.0.0","prerelease":false,"draft":false,"assets":[]}"#.into(), old]).unwrap(), "3.3.0");
        assert!(pick(&[]).is_err() && parse_newest(r#"{"message":"Not Found"}"#).is_err() && parse_newest("нет").is_err());
    }

    #[test]
    #[ignore]
    fn both_channels_answer_live() {
        for test in [false, true] {
            let r = latest(test).unwrap();
            println!("тестовый канал {test}: {}, хеш есть: {}", r.version, r.sha_url.is_some());
        }
    }

    #[test]
    fn user_data_is_protected() {
        for p in [
            "exp-list/list-general-user.txt",
            "lists/ipset-all-user.txt",
            "lists/zapret-hosts-user.txt",
            "Lists/My-Sites.txt",
            "bin/game_filter.enabled",
            "launcher/src/main.rs",
            ".git/config",
            ".idea/misc.xml",
            ".gitignore",
            "launcher/.gitignore",
            ".update.tmp/bin/HolyZapret.exe",
            "bin/HolyZapret.exe.old",
        ] {
            assert!(protected(Path::new(p)), "{p}");
        }
        for p in [
            "bin/HolyZapret.exe",
            "bin/WinDivert64.sys",
            "manager.bat",
            "general.bat",
            "lists/list-general.txt",
            "lists/check_list.txt",
            "bin/HolyZapret-old.exe",
            "HolyZapret Launcher.exe",
        ] {
            assert!(!protected(Path::new(p)), "{p}");
        }
        assert_eq!(rule(Path::new("lists/list-general-user.txt")), Rule::Keep);
        assert_eq!(rule(Path::new("lists/my-sites.txt")), Rule::Keep);
        assert_eq!(rule(Path::new("bin/game_filter.enabled")), Rule::Skip);
    }

    #[test]
    fn unsafe_names_rejected() {
        assert_eq!(safe_rel("a/./b\\c.txt"), Some(PathBuf::from("a").join("b").join("c.txt")));
        assert_eq!(safe_rel("../x"), None);
        assert_eq!(safe_rel("a/../../x"), None);
        assert_eq!(safe_rel("C:/Windows/x"), None);
        assert_eq!(safe_rel("/"), None);
    }

    fn release_entries() -> Vec<(&'static str, &'static str)> {
        vec![
            ("manager.bat", "set \"LOCAL_VERSION=9.9.9\""),
            ("bin/HolyZapret.exe", "new-engine"),
            ("bin/WinDivert.dll", "new-dll"),
            ("bin/game_filter.enabled", "all"),
            ("lists/list-general.txt", "new-list"),
            ("lists/list-general-user.txt", "release-user"),
            ("lists/my-sites.txt", "release-sites"),
            ("exp-list/list-exclude-user.txt", ""),
            ("launcher/src/main.rs", "release-src"),
            (".gitignore", "release-ignore"),
            ("bin/stale.old", "x"),
            ("new/added.txt", "added"),
            ("../escape.txt", "evil"),
        ]
    }

    fn local_install(root: &Path) {
        put_file(root, "manager.bat", "set \"LOCAL_VERSION=1.0.0\"");
        put_file(root, "bin/HolyZapret.exe", "old-engine");
        put_file(root, "bin/WinDivert.dll", "old-dll");
        put_file(root, "lists/list-general.txt", "new-list");
        put_file(root, "lists/list-general-user.txt", "mine");
        put_file(root, "lists/my-sites.txt", "my-sites");
        put_file(root, "launcher/src/main.rs", "my-src");
        put_file(root, ".gitignore", "my-ignore");
        put_file(root, "utils/mine.txt", "only-local");
    }

    #[test]
    fn update_replaces_files_and_keeps_user_data() {
        let base = temp("e2e");
        let root = base.join("HolyZapret");
        local_install(&root);
        let paths = Paths { root: root.clone() };
        let zip = build_zip("", &release_entries());

        let sum = install_zip(&paths, &zip, "9.9.9").unwrap();
        assert_eq!(
            sum,
            Summary { version: "9.9.9".into(), updated: 3, added: 2, unchanged: 1, preserved: 2, moved: 0, self_replaced: false }
        );
        assert!(sum.to_string().contains("9.9.9"));
        assert_eq!(read(&root, "manager.bat"), "set \"LOCAL_VERSION=9.9.9\"");
        assert_eq!(read(&root, "bin/HolyZapret.exe"), "new-engine");
        assert_eq!(read(&root, "bin/WinDivert.dll"), "new-dll");
        assert_eq!(read(&root, "new/added.txt"), "added");
        assert_eq!(read(&root, "exp-list/list-exclude-user.txt"), "");
        assert_eq!(read(&root, "lists/list-general-user.txt"), "mine");
        assert_eq!(read(&root, "lists/my-sites.txt"), "my-sites");
        assert_eq!(read(&root, "launcher/src/main.rs"), "my-src");
        assert_eq!(read(&root, ".gitignore"), "my-ignore");
        assert_eq!(read(&root, "utils/mine.txt"), "only-local");
        assert!(!root.join("bin/game_filter.enabled").exists());
        assert!(!root.join("bin/stale.old").exists());
        assert!(!base.join("escape.txt").exists());
        assert!(!root.join(TMP_DIR).exists());

        put_file(&root, "bin/game_filter.enabled", "mode=tcp");
        let sum = install_zip(&paths, &zip, "9.9.9").unwrap();
        assert_eq!((sum.updated, sum.added, sum.preserved), (0, 0, 3));
        assert_eq!(read(&root, "bin/game_filter.enabled"), "mode=tcp");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn broken_update_puts_every_file_back() {
        let base = temp("undo");
        let root = base.join("HolyZapret");
        local_install(&root);
        fs::create_dir_all(root.join("zz").join("late.txt")).unwrap();
        let paths = Paths { root: root.clone() };
        let mut entries = release_entries();
        entries.push(("zz/late.txt", "late"));
        let zip = build_zip("", &entries);
        let err = install_zip(&paths, &zip, "9.9.9").unwrap_err().to_string();
        assert!(err.contains("прежние файлы возвращены"), "{err}");
        assert_eq!(read(&root, "bin/HolyZapret.exe"), "old-engine");
        assert_eq!(read(&root, "bin/WinDivert.dll"), "old-dll");
        assert_eq!(read(&root, "manager.bat"), "set \"LOCAL_VERSION=1.0.0\"");
        assert!(!root.join("new").join("added.txt").exists());
        assert!(!root.join(TMP_DIR).exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn nested_release_folder_and_locked_file() {
        let root = temp("nested");
        local_install(&root);
        let paths = Paths { root: root.clone() };
        let zip = build_zip("Holy-Zapret-9.9.9/", &release_entries());
        let lock = fs::OpenOptions::new().read(true).share_mode(1 | 4).open(root.join("bin/WinDivert.dll")).unwrap();
        let sum = install_zip(&paths, &zip, "9.9.9").unwrap();
        assert_eq!(sum.updated, 3);
        assert_eq!(read(&root, "bin/WinDivert.dll"), "new-dll");
        assert_eq!(read(&root, "bin/WinDivert.dll.old"), "old-dll");
        assert_eq!(read(&root, "lists/list-general-user.txt"), "mine");
        assert!(!root.join("Holy-Zapret-9.9.9").exists());
        drop(lock);
        put_file(&root, "launcher/keep.old", "x");
        assert_eq!(cleanup_old(&paths), 1);
        assert!(!root.join("bin/WinDivert.dll.old").exists());
        assert!(root.join("launcher/keep.old").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn archive_without_engine_rejected() {
        let root = temp("bad");
        local_install(&root);
        let paths = Paths { root: root.clone() };
        let zip = build_zip("", &[("manager.bat", "x"), ("bin/other.exe", "x")]);
        assert!(install_zip(&paths, &zip, "9.9.9").is_err());
        assert_eq!(read(&root, "manager.bat"), "set \"LOCAL_VERSION=1.0.0\"");
        assert!(!root.join(TMP_DIR).exists());
        assert!(install_zip(&paths, b"garbage", "9.9.9").is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn version_is_found_on_github_pages_when_the_api_is_out_of_reach() {
        assert_eq!(tag_in("https://github.com/HolyLightRU/HolyZapret/releases/tag/v3.4.0").as_deref(), Some("v3.4.0"));
        assert_eq!(tag_in("https://github.com/x/releases/tag/v3.4.1-beta.1?x=1").as_deref(), Some("v3.4.1-beta.1"));
        assert_eq!(tag_in("https://github.com/x/releases/tag/v3.4.0/../../evil"), Some("v3.4.0".to_string()));
        assert_eq!(tag_in("https://github.com/x/releases"), None);
        assert_eq!(tag_in("/releases/tag/nonsense"), None);
        let atom = r#"<link href="https://github.com/x/releases/tag/v3.4.0"/><link href="https://github.com/x/releases/tag/v3.4.1-beta.1"/><link href="https://github.com/x/releases/tag/v3.3.0"/>"#;
        assert_eq!(newest_tag(atom).as_deref(), Some("v3.4.1-beta.1"));
        let rel = release_by_tag("v3.4.1-beta.1").unwrap();
        assert_eq!(rel.version, "3.4.1-beta.1");
        assert_eq!(rel.zip_url, "https://github.com/HolyLightRU/HolyZapret/releases/download/v3.4.1-beta.1/Holy-Zapret-3.4.1-beta.1.zip");
        assert_eq!(rel.sha_url.as_deref(), Some("https://github.com/HolyLightRU/HolyZapret/releases/download/v3.4.1-beta.1/Holy-Zapret-3.4.1-beta.1.zip.sha256"));
    }

    #[test]
    #[ignore]
    fn github_pages_name_the_latest_release_live() {
        let rel = from_pages(false).unwrap();
        assert!(!is_test(&rel.version));
        let beta = from_pages(true).unwrap();
        assert!(!is_newer(&beta.version, &rel.version));
    }
}
