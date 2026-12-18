//! Discord Rich Presence через сырой IPC (named pipe на Windows) — без лишних зависимостей.
//! Тип активности 2 («Слушает») + timestamps дают полосу прогресса, как у Spotify.
//! Нужен свой Application ID: https://discord.com/developers/applications
//! Имя приложения покажется как «Слушает <имя>».

use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    sync::mpsc::Receiver,
    time::{SystemTime, UNIX_EPOCH},
};

pub enum Msg {
    Playing { title: String, artist: String, art: Option<String>, pos_s: u64, dur_s: u64 },
    Paused { title: String, artist: String },
    Clear,
}

trait Pipe: Read + Write + Send {}
impl<T: Read + Write + Send> Pipe for T {}

fn connect() -> Option<Box<dyn Pipe>> {
    for i in 0..10 {
        #[cfg(windows)]
        {
            let p = format!(r"\\.\pipe\discord-ipc-{i}");
            if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&p) {
                return Some(Box::new(f));
            }
        }
        #[cfg(unix)]
        {
            let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
            if let Ok(s) = std::os::unix::net::UnixStream::connect(format!("{base}/discord-ipc-{i}")) {
                return Some(Box::new(s));
            }
        }
    }
    None
}

fn write_frame(p: &mut dyn Pipe, op: u32, v: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(v)?;
    let mut buf = Vec::with_capacity(8 + body.len());
    buf.extend_from_slice(&op.to_le_bytes());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    p.write_all(&buf)?;
    p.flush()
}

fn read_frame(p: &mut dyn Pipe) -> std::io::Result<()> {
    let mut h = [0u8; 8];
    p.read_exact(&mut h)?;
    let n = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
    let mut b = vec![0u8; n.min(1 << 20)];
    p.read_exact(&mut b)
}

fn handshake(app_id: &str) -> Option<Box<dyn Pipe>> {
    let mut c = connect()?;
    write_frame(c.as_mut(), 0, &json!({ "v": 1, "client_id": app_id })).ok()?;
    read_frame(c.as_mut()).ok()?;
    Some(c)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Поля Discord: от 2 до 128 символов.
fn clip(s: &str) -> String {
    let mut s: String = s.chars().take(120).collect();
    if s.chars().count() < 2 {
        s.push_str("  ");
    }
    s
}

fn activity(msg: Msg) -> Value {
    match msg {
        Msg::Playing { title, artist, art, pos_s, dur_s } => {
            let start = now().saturating_sub(pos_s);
            let mut ts = json!({ "start": start });
            if dur_s > 0 {
                ts["end"] = json!(start + dur_s);
            }
            let mut a = json!({
                "type": 2,
                "details": clip(&title),
                "state": clip(&artist),
                "timestamps": ts,
            });
            if let Some(u) = art {
                a["assets"] = json!({ "large_image": u, "large_text": clip(&title) });
            }
            a
        }
        Msg::Paused { title, artist } => json!({
            "type": 2,
            "details": clip(&title),
            "state": clip(&format!("{artist} · пауза")),
        }),
        Msg::Clear => Value::Null,
    }
}

/// Поток-обработчик: живёт всё время работы приложения, переподключается к Discord при обрыве.
pub fn run(app_id: String, rx: Receiver<Msg>) {
    if app_id.trim().is_empty() {
        return;
    }
    let mut conn: Option<Box<dyn Pipe>> = None;
    let mut nonce = 0u64;
    while let Ok(mut msg) = rx.recv() {
        // Discord ограничивает частоту обновлений — берём только последнее сообщение.
        while let Ok(m) = rx.try_recv() {
            msg = m;
        }
        if conn.is_none() {
            conn = handshake(app_id.trim());
        }
        let Some(c) = conn.as_mut() else { continue };
        let payload = json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": std::process::id(), "activity": activity(msg) },
            "nonce": nonce.to_string(),
        });
        nonce += 1;
        if write_frame(c.as_mut(), 1, &payload).and_then(|_| read_frame(c.as_mut())).is_err() {
            conn = None;
        }
    }
}
