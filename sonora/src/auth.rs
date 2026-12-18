//! Вход через аккаунт SoundCloud: OAuth 2.1 Authorization Code + PKCE.
//! Браузер открывается на странице входа SoundCloud, редирект приходит на локальный порт 127.0.0.1.
//! Пароль SoundCloud приложение не видит, оно получает только токены.

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub access: String,
    pub refresh: String,
    pub expires_at: u64,
}

impl Session {
    fn path() -> PathBuf {
        dirs::config_dir().unwrap_or_default().join("sonora").join("session.json")
    }

    pub fn load() -> Option<Self> {
        serde_json::from_str(&std::fs::read_to_string(Self::path()).ok()?).ok()
    }

    pub fn save(&self) {
        let p = Self::path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(s) = serde_json::to_string(self) {
            let _ = std::fs::write(&p, s);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            }
        }
    }

    pub fn delete() {
        let _ = std::fs::remove_file(Self::path());
    }
}

pub fn random_string(n: usize) -> String {
    const CH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut rng = rand::thread_rng();
    (0..n).map(|_| CH[rng.gen_range(0..CH.len())] as char).collect()
}

/// (code_verifier, code_challenge) по RFC 7636, метод S256.
pub fn pkce() -> (String, String) {
    let verifier = random_string(64);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

pub fn pct_encode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn open_browser(url: &str) {
    #[cfg(windows)]
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
    #[cfg(unix)]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

fn respond(s: &mut TcpStream, code: u16, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Sonora</title>\
         <body style=\"font-family:sans-serif;margin:3rem\"><h3>{text}</h3>"
    );
    let _ = write!(
        s,
        "HTTP/1.1 {code} OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
}

/// Ждёт редирект с `code` на локальный порт. Проверяет `state`, игнорирует посторонние запросы.
pub fn wait_for_code(l: &TcpListener, state: &str, timeout: Duration) -> Result<String> {
    l.set_nonblocking(true)?;
    let t0 = Instant::now();
    loop {
        if t0.elapsed() > timeout {
            return Err(anyhow!("время ожидания входа истекло"));
        }
        match l.accept() {
            Ok((mut s, _)) => {
                s.set_nonblocking(false)?;
                s.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("");
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                if path != "/callback" {
                    respond(&mut s, 404, "Не найдено");
                    continue;
                }
                let params: HashMap<String, String> = query
                    .split('&')
                    .filter_map(|kv| kv.split_once('='))
                    .map(|(k, v)| (pct_decode(k), pct_decode(v)))
                    .collect();
                if let Some(err) = params.get("error") {
                    respond(&mut s, 200, "Вход отменён. Можно закрыть вкладку.");
                    return Err(anyhow!("SoundCloud отклонил вход: {err}"));
                }
                if params.get("state").map(String::as_str) != Some(state) {
                    respond(&mut s, 400, "Неверный параметр state");
                    continue;
                }
                match params.get("code") {
                    Some(c) => {
                        respond(&mut s, 200, "Готово! Можно закрыть вкладку и вернуться в плеер.");
                        return Ok(c.clone());
                    }
                    None => {
                        respond(&mut s, 400, "Нет кода авторизации");
                        continue;
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e.into()),
        }
    }
}
