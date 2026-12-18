//! Клиент официального API SoundCloud (https://developers.soundcloud.com).
//! Два режима: приложение без входа (client_credentials) и вход пользователя (Authorization Code + PKCE).
//! После входа все запросы идут с токеном пользователя; refresh-токен одноразовый, поэтому
//! обновление делается под замком и новый токен сразу пишется на диск.

use crate::auth::{self, Session};
use anyhow::{anyhow, Result};
use base64::Engine as _;
use serde_json::Value;
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const API: &str = "https://api.soundcloud.com";
const TOKEN_URL: &str = "https://secure.soundcloud.com/oauth/token";
const AUTH_URL: &str = "https://secure.soundcloud.com/authorize";

#[derive(Clone, Debug, Default)]
pub struct Track {
    pub id: u64,
    pub urn: String,
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
    pub tags: Vec<String>,
    pub artwork: String,
    pub local: Option<PathBuf>,
}

impl Track {
    /// Идентификатор для путей API: urn вида `soundcloud:tracks:123`, если он есть.
    pub fn key(&self) -> String {
        if self.urn.is_empty() {
            self.id.to_string()
        } else {
            self.urn.clone()
        }
    }
}

#[derive(Clone)]
pub struct SoundCloud {
    id: String,
    secret: String,
    agent: ureq::Agent,
    app_token: Arc<Mutex<Option<(String, Instant)>>>,
    session: Arc<Mutex<Option<Session>>>,
}

impl SoundCloud {
    pub fn new(id: String, secret: String) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .build();
        Self {
            id,
            secret,
            agent,
            app_token: Arc::new(Mutex::new(None)),
            session: Arc::new(Mutex::new(Session::load())),
        }
    }

    pub fn is_logged_in(&self) -> bool {
        self.session.lock().unwrap().is_some()
    }

    // ---------- токены ----------

    /// Токен приложения (client_credentials, только публичные данные).
    fn app_token(&self) -> Result<String> {
        let mut guard = self.app_token.lock().unwrap();
        if let Some((t, exp)) = guard.as_ref() {
            if Instant::now() < *exp {
                return Ok(t.clone());
            }
        }
        let basic = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", self.id, self.secret));
        let v: Value = self
            .agent
            .post(TOKEN_URL)
            .set("Authorization", &format!("Basic {basic}"))
            .set("Accept", "application/json; charset=utf-8")
            .send_form(&[("grant_type", "client_credentials")])?
            .into_json()?;
        let t = v["access_token"]
            .as_str()
            .ok_or_else(|| anyhow!("SoundCloud не выдал токен"))?
            .to_string();
        let ttl = v["expires_in"].as_u64().unwrap_or(3600).saturating_sub(120);
        *guard = Some((t.clone(), Instant::now() + Duration::from_secs(ttl)));
        Ok(t)
    }

    /// Обмен кода или refresh-токена на сессию пользователя.
    fn exchange(&self, extra: &[(&str, &str)]) -> Result<Session> {
        let mut form: Vec<(&str, &str)> =
            vec![("client_id", self.id.as_str()), ("client_secret", self.secret.as_str())];
        form.extend_from_slice(extra);
        let v: Value = self
            .agent
            .post(TOKEN_URL)
            .set("Accept", "application/json; charset=utf-8")
            .send_form(&form)?
            .into_json()?;
        let access = v["access_token"]
            .as_str()
            .ok_or_else(|| anyhow!("SoundCloud не выдал access_token"))?
            .to_string();
        let refresh = v["refresh_token"]
            .as_str()
            .ok_or_else(|| anyhow!("SoundCloud не выдал refresh_token"))?
            .to_string();
        let ttl = v["expires_in"].as_u64().unwrap_or(3600);
        Ok(Session { access, refresh, expires_at: auth::unix_now() + ttl })
    }

    /// Токен пользователя, если вошли (при необходимости обновляется), иначе токен приложения.
    fn bearer(&self) -> Result<String> {
        let mut g = self.session.lock().unwrap();
        if let Some(s) = g.as_ref() {
            if s.expires_at > auth::unix_now() + 60 {
                return Ok(s.access.clone());
            }
            let rt = s.refresh.clone();
            match self.exchange(&[("grant_type", "refresh_token"), ("refresh_token", &rt)]) {
                Ok(ns) => {
                    ns.save(); // refresh-токен одноразовый: новый сохраняем сразу
                    let a = ns.access.clone();
                    *g = Some(ns);
                    return Ok(a);
                }
                Err(e) => {
                    let dead = matches!(
                        e.downcast_ref::<ureq::Error>(),
                        Some(ureq::Error::Status(c, _)) if *c == 400 || *c == 401
                    );
                    if dead {
                        *g = None;
                        Session::delete();
                        return Err(anyhow!("вход в SoundCloud истёк, войдите заново"));
                    }
                    return Err(anyhow!("не удалось обновить вход в SoundCloud: {e}"));
                }
            }
        }
        drop(g);
        self.app_token()
    }

    // ---------- вход / выход ----------

    /// Полный цикл входа: браузер -> redirect на 127.0.0.1:port -> обмен кода. Возвращает имя пользователя.
    /// redirect_uri `http://127.0.0.1:<port>/callback` должен быть указан в настройках вашего приложения SoundCloud.
    pub fn login(&self, port: u16) -> Result<String> {
        let redirect = format!("http://127.0.0.1:{port}/callback");
        let (verifier, challenge) = auth::pkce();
        let state = auth::random_string(24);
        let url = format!(
            "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&code_challenge={}&code_challenge_method=S256&state={}",
            auth::pct_encode(&self.id),
            auth::pct_encode(&redirect),
            challenge,
            state
        );
        // Порт занимаем до открытия браузера, чтобы не потерять редирект.
        let listener = std::net::TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| anyhow!("порт {port} занят или недоступен: {e}"))?;
        auth::open_browser(&url);
        let code = auth::wait_for_code(&listener, &state, Duration::from_secs(180))?;
        drop(listener);

        let session = self.exchange(&[
            ("grant_type", "authorization_code"),
            ("redirect_uri", &redirect),
            ("code_verifier", &verifier),
            ("code", &code),
        ])?;
        session.save();
        *self.session.lock().unwrap() = Some(session);
        self.me()
    }

    /// Отзывает доступ приложения (POST /disconnect) и стирает локальную сессию.
    pub fn logout(&self) {
        if self.is_logged_in() {
            if let Ok(tok) = self.bearer() {
                let _ = self
                    .agent
                    .post(&format!("{API}/disconnect"))
                    .set("Authorization", &format!("OAuth {tok}"))
                    .call();
            }
        }
        *self.session.lock().unwrap() = None;
        Session::delete();
    }

    /// Имя пользователя (проверяет, что сессия жива).
    pub fn me(&self) -> Result<String> {
        let v = self.get_json("/me", &[])?;
        Ok(v["username"].as_str().unwrap_or("SoundCloud").to_string())
    }

    // ---------- запросы ----------

    fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let tok = self.bearer()?;
        let mut req = self
            .agent
            .get(&format!("{API}{path}"))
            .set("Authorization", &format!("OAuth {tok}"))
            .set("Accept", "application/json; charset=utf-8");
        for (k, v) in query {
            req = req.query(k, v);
        }
        Ok(req.call()?.into_json()?)
    }

    pub fn search(&self, q: &str, limit: u32) -> Result<Vec<Track>> {
        let l = limit.to_string();
        let v = self.get_json("/tracks", &[("q", q), ("limit", &l), ("access", "playable")])?;
        Ok(parse_tracks(v))
    }

    pub fn related(&self, key: &str, limit: u32) -> Result<Vec<Track>> {
        let l = limit.to_string();
        let v = self.get_json(&format!("/tracks/{key}/related"), &[("limit", &l)])?;
        Ok(parse_tracks(v))
    }

    /// Лайкнутые треки аккаунта (новые первыми).
    pub fn likes(&self, limit: u32) -> Result<Vec<Track>> {
        if !self.is_logged_in() {
            return Err(anyhow!("нужен вход в SoundCloud"));
        }
        let l = limit.to_string();
        let v = self.get_json("/me/likes/tracks", &[("limit", &l), ("access", "playable")])?;
        Ok(parse_tracks(v))
    }

    /// Свежие треки тех, на кого вы подписаны.
    pub fn feed(&self, limit: u32) -> Result<Vec<Track>> {
        if !self.is_logged_in() {
            return Err(anyhow!("нужен вход в SoundCloud"));
        }
        let l = limit.to_string();
        let v = self.get_json("/me/followings/tracks", &[("limit", &l), ("access", "playable")])?;
        Ok(parse_tracks(v))
    }

    /// Скачивает прогрессивный mp3-поток на диск (в RAM трек не держим) и возвращает путь.
    pub fn fetch_to_disk(&self, t: &Track) -> Result<PathBuf> {
        let streams = self.get_json(&format!("/tracks/{}/streams", t.key()), &[])?;
        let url = streams["http_mp3_128_url"]
            .as_str()
            .ok_or_else(|| anyhow!("у трека нет прогрессивного потока (только HLS)"))?;

        let dir = std::env::temp_dir().join("sonora");
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.mp3", t.id));
        if !path.exists() {
            let tok = self.bearer()?;
            let resp = self
                .agent
                .get(url)
                .set("Authorization", &format!("OAuth {tok}"))
                .call()?;
            let part = path.with_extension("part");
            let mut f = File::create(&part)?;
            io::copy(&mut resp.into_reader(), &mut f)?;
            fs::rename(&part, &path)?;
        }
        prune(&dir, 4);
        Ok(path)
    }
}

fn parse_tracks(v: Value) -> Vec<Track> {
    let arr = match v {
        Value::Array(_) => v,
        other => other["collection"].clone(),
    };
    arr.as_array()
        .map(|a| a.iter().filter_map(parse_track).collect())
        .unwrap_or_default()
}

fn parse_track(j: &Value) -> Option<Track> {
    // Записи ленты/активностей оборачивают трек в `origin`.
    let j = if j["origin"].is_object() { &j["origin"] } else { j };
    if j["streamable"].as_bool() == Some(false) {
        return None;
    }
    if let Some(a) = j["access"].as_str() {
        if a != "playable" {
            return None;
        }
    }
    let id = j["id"].as_u64()?;
    let genre = j["genre"].as_str().unwrap_or("");
    let artwork = j["artwork_url"]
        .as_str()
        .map(|u| u.replace("-large", "-t300x300"))
        .unwrap_or_default();
    Some(Track {
        id,
        urn: j["urn"].as_str().unwrap_or("").to_string(),
        title: j["title"].as_str()?.to_string(),
        artist: j["user"]["username"].as_str().unwrap_or("?").to_string(),
        duration_ms: j["duration"].as_u64().unwrap_or(0),
        tags: parse_tags(j["tag_list"].as_str().unwrap_or(""), genre),
        artwork,
        local: None,
    })
}

/// `tag_list` у SoundCloud — строка через пробел, многословные теги в кавычках.
fn parse_tags(list: &str, genre: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for ch in list.chars() {
        match ch {
            '"' => quoted = !quoted,
            ' ' if !quoted => {
                if !cur.is_empty() {
                    out.push(cur.to_lowercase());
                    cur.clear();
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur.to_lowercase());
    }
    if !genre.is_empty() {
        out.push(genre.to_lowercase());
    }
    out.sort();
    out.dedup();
    out.truncate(12);
    out
}

fn prune(dir: &Path, keep: usize) {
    let mut files: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().map_or(false, |x| x == "mp3"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, p) in files.into_iter().skip(keep) {
        let _ = fs::remove_file(p);
    }
}
