use std::net::IpAddr;

pub const HOST: &str = "a.rtmps.youtube.com";
pub const TAG: &str = "# HolyZapret stream";
pub const FOREIGN: &str = "в файле hosts уже есть чужая строка для сервера YouTube";

fn body(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").map_or(line, |l| l.strip_suffix(b"\r").unwrap_or(l))
}

fn ours(line: &[u8]) -> bool {
    body(line).trim_ascii_end().ends_with(TAG.as_bytes())
}

fn about_host(line: &[u8]) -> bool {
    let text = body(line).split(|b| *b == b'#').next().unwrap_or_default();
    text.split(|b| b.is_ascii_whitespace()).filter(|w| !w.is_empty()).skip(1).any(|w| w.eq_ignore_ascii_case(HOST.as_bytes()))
}

pub fn edit(text: &[u8], ip: Option<IpAddr>) -> Result<Option<Vec<u8>>, &'static str> {
    let lines: Vec<&[u8]> = text.split_inclusive(|b| *b == b'\n').collect();
    let mut out: Vec<u8> = lines.iter().filter(|l| !ours(l)).flat_map(|l| l.iter().copied()).collect();
    if let Some(ip) = ip {
        if lines.iter().any(|l| !ours(l) && about_host(l)) {
            return Err(FOREIGN);
        }
        if !out.is_empty() && !out.ends_with(b"\n") {
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(format!("{ip} {HOST} {TAG}\r\n").as_bytes());
    }
    Ok((out != text).then_some(out))
}

pub fn set(ip: Option<IpAddr>) -> Result<bool, String> {
    let path = crate::core::hosts::hosts_file();
    let text = match std::fs::read(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && ip.is_some() => Vec::new(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("файл hosts не читается: {e}")),
    };
    let Some(new) = edit(&text, ip).map_err(String::from)? else { return Ok(false) };
    std::fs::write(&path, new).map_err(|e| format!("Windows не дала изменить файл hosts: {e}"))?;
    crate::core::run_hidden("ipconfig", &["/flushdns"]);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "64.233.164.134";

    fn put(text: &[u8], ip: &str) -> Vec<u8> {
        edit(text, Some(ip.parse().unwrap())).unwrap().unwrap()
    }

    #[test]
    fn line_is_added_replaced_and_removed_without_touching_the_rest() {
        let mut text = b"# \xf1\xe2\xee\xe8 \xe7\xe0\xef\xe8\xf1\xe8\r\n127.0.0.1 localhost\n1.2.3.4\tx.com # y\r\n".to_vec();
        let start = text.clone();
        text = put(&text, ONE);
        assert!(text.starts_with(&start) && text.ends_with(b"64.233.164.134 a.rtmps.youtube.com # HolyZapret stream\r\n"));
        assert_eq!(edit(&text, Some(ONE.parse().unwrap())), Ok(None), "та же строка второй раз не пишется");
        let moved = put(&text, "173.194.222.134");
        assert_eq!(moved.windows(HOST.len()).filter(|w| *w == HOST.as_bytes()).count(), 1);
        assert!(moved.ends_with(b"173.194.222.134 a.rtmps.youtube.com # HolyZapret stream\r\n"));
        assert_eq!(edit(&moved, None), Ok(Some(start.clone())), "после эфира файл такой же, как был");
        assert_eq!(edit(&start, None), Ok(None));
    }

    #[test]
    fn file_without_a_last_newline_or_empty_is_handled() {
        let text = put(b"127.0.0.1 localhost", ONE);
        assert_eq!(text, b"127.0.0.1 localhost\r\n64.233.164.134 a.rtmps.youtube.com # HolyZapret stream\r\n");
        assert_eq!(edit(&text, None), Ok(Some(b"127.0.0.1 localhost\r\n".to_vec())));
        assert_eq!(put(b"", ONE), b"64.233.164.134 a.rtmps.youtube.com # HolyZapret stream\r\n");
    }

    #[test]
    fn foreign_line_for_the_same_server_is_respected() {
        for line in ["1.1.1.1 a.rtmps.youtube.com", "1.1.1.1 x.com A.RTMPS.youtube.com # моё"] {
            assert_eq!(edit(line.as_bytes(), Some(ONE.parse().unwrap())), Err(FOREIGN));
            assert_eq!(edit(line.as_bytes(), None), Ok(None));
        }
        for line in ["# 1.1.1.1 a.rtmps.youtube.com\r\n", "1.1.1.1 b.rtmps.youtube.com\r\n", "1.1.1.1 xa.rtmps.youtube.com\r\n"] {
            assert!(edit(line.as_bytes(), Some(ONE.parse().unwrap())).unwrap().is_some(), "{line}");
        }
    }
}
