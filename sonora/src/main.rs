#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod audio;
mod auth;
mod presence;
mod soundcloud;
mod wave;

use audio::Engine;
use eframe::egui;
use serde::Deserialize;
use soundcloud::{SoundCloud, Track};
use std::{
    path::PathBuf,
    sync::{atomic::Ordering::Relaxed, mpsc},
    time::Duration,
};
use wave::{Feedback, Taste};

#[derive(Deserialize, Default)]
struct Config {
    #[serde(default)]
    soundcloud: ScCfg,
    #[serde(default)]
    discord: DcCfg,
}
#[derive(Deserialize, Default)]
struct ScCfg {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: String,
    #[serde(default)]
    redirect_port: u16,
}
#[derive(Deserialize, Default)]
struct DcCfg {
    #[serde(default)]
    app_id: String,
}

fn load_config() -> Config {
    let dir = dirs::config_dir().unwrap_or_default().join("sonora");
    let p = dir.join("config.toml");
    if !p.exists() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&p, include_str!("../config.example.toml"));
    }
    std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

enum Msg {
    List(String, Vec<Track>),
    Wave(Vec<Track>),
    LoggedIn(String),
    Imported(String, Vec<Track>),
    Ready { id: u64, path: PathBuf },
    Failed { id: u64, err: String },
    Error(String),
}

const MOODS: [(&str, &str); 5] = [
    ("Любое", ""),
    ("Фокус", "lofi focus"),
    ("Энергия", "energetic electronic"),
    ("Спокойно", "chill ambient"),
    ("Ночь", "night synthwave"),
];

struct App {
    ctx: egui::Context,
    engine: Engine,
    sc: Option<SoundCloud>,
    taste: Taste,
    queue: Vec<Track>,
    cur: Option<usize>,
    query: String,
    wave: bool,
    waiting: bool,
    wave_busy: bool,
    mood: usize,
    volume: f32,
    status: String,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    pres: mpsc::Sender<presence::Msg>,
    user: Option<String>,
    login_busy: bool,
    port: u16,
}

impl App {
    fn new(ctx: egui::Context) -> Self {
        let cfg = load_config();
        let port = if cfg.soundcloud.redirect_port == 0 { 53682 } else { cfg.soundcloud.redirect_port };
        let sc = (!cfg.soundcloud.client_id.trim().is_empty()
            && !cfg.soundcloud.client_secret.trim().is_empty())
        .then(|| {
            SoundCloud::new(
                cfg.soundcloud.client_id.trim().to_string(),
                cfg.soundcloud.client_secret.trim().to_string(),
            )
        });
        let (tx, rx) = mpsc::channel();
        let (ptx, prx) = mpsc::channel();
        let app_id = cfg.discord.app_id;
        std::thread::spawn(move || presence::run(app_id, prx));
        let status = if sc.is_none() {
            "Добавьте ключи SoundCloud в config.toml или перетащите аудиофайлы в окно".to_string()
        } else {
            String::new()
        };
        let app = Self {
            ctx,
            engine: Engine::new(),
            sc,
            taste: Taste::load(),
            queue: Vec::new(),
            cur: None,
            query: String::new(),
            wave: false,
            waiting: false,
            wave_busy: false,
            mood: 0,
            volume: 1.0,
            status,
            tx,
            rx,
            pres: ptx,
            user: None,
            login_busy: false,
            port,
        };
        app.check_session();
        app
    }

    fn cur_track(&self) -> Option<&Track> {
        self.cur.and_then(|c| self.queue.get(c))
    }

    fn announce(&self) {
        let Some(t) = self.cur_track() else { return };
        let msg = if self.engine.is_playing() {
            presence::Msg::Playing {
                title: t.title.clone(),
                artist: t.artist.clone(),
                art: (!t.artwork.is_empty()).then(|| t.artwork.clone()),
                pos_s: self.engine.position_ms() / 1000,
                dur_s: t.duration_ms / 1000,
            }
        } else {
            presence::Msg::Paused { title: t.title.clone(), artist: t.artist.clone() }
        };
        let _ = self.pres.send(msg);
    }

    fn search(&mut self) {
        let Some(sc) = self.sc.clone() else {
            self.status = "Нет ключей SoundCloud в config.toml".into();
            return;
        };
        let q = self.query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.status = "Поиск…".into();
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let m = match sc.search(&q, 30) {
                Ok(v) => Msg::List("Найдено".into(), v),
                Err(e) => Msg::Error(e.to_string()),
            };
            let _ = tx.send(m);
            ctx.request_repaint();
        });
    }

    fn toggle_wave(&mut self) {
        if self.wave {
            self.wave = false;
            self.waiting = false;
            return;
        }
        if self.sc.is_none() {
            self.status = "Для волны нужны ключи SoundCloud в config.toml".into();
            return;
        }
        self.wave = true;
        self.waiting = true;
        self.queue.clear();
        self.cur = None;
        self.engine.stop();
        self.status = "Собираю волну…".into();
        self.refill();
    }

    fn refill(&mut self) {
        if !self.wave || self.wave_busy {
            return;
        }
        let Some(sc) = self.sc.clone() else { return };
        self.wave_busy = true;
        let taste = self.taste.clone();
        let mood = MOODS[self.mood].1.to_string();
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let m = if mood.is_empty() { None } else { Some(mood.as_str()) };
            let msg = match wave::next_batch(&sc, &taste, m) {
                Ok(v) => Msg::Wave(v),
                Err(e) => Msg::Error(e.to_string()),
            };
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }

    fn play_index(&mut self, i: usize) {
        let Some(t) = self.queue.get(i).cloned() else { return };
        self.cur = Some(i);
        if let Some(p) = &t.local {
            self.engine.play(p.clone());
            self.announce();
            return;
        }
        let Some(sc) = self.sc.clone() else { return };
        self.engine.stop();
        self.status = format!("Загрузка: {}", t.title);
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let m = match sc.fetch_to_disk(&t) {
                Ok(path) => Msg::Ready { id: t.id, path },
                Err(e) => Msg::Failed { id: t.id, err: format!("{}: {e}", t.title) },
            };
            let _ = tx.send(m);
            ctx.request_repaint();
        });
    }

    fn advance(&mut self, fb: Option<Feedback>) {
        if let (Some(fb), Some(t)) = (fb, self.cur_track().cloned()) {
            if t.local.is_none() {
                self.taste.feedback(&t, fb);
                self.taste.save();
            }
        }
        let next = self.cur.map_or(0, |c| c + 1);
        if next < self.queue.len() {
            self.play_index(next);
        } else {
            self.engine.stop();
            let _ = self.pres.send(presence::Msg::Clear);
            if self.wave {
                self.waiting = true;
            }
        }
        let left = self.cur.map_or(0, |c| self.queue.len().saturating_sub(c));
        if self.wave && (left <= 4 || self.waiting) {
            self.refill();
        }
    }

    fn skip(&mut self) {
        let fb = if self.engine.position_ms() < 30_000 { Feedback::Skip } else { Feedback::Finished };
        self.advance(Some(fb));
    }

    fn react(&mut self, fb: Feedback) {
        let Some(t) = self.cur_track().cloned() else { return };
        if t.local.is_some() {
            return;
        }
        self.taste.feedback(&t, fb);
        self.taste.save();
        if fb == Feedback::Dislike {
            self.advance(None);
        } else {
            self.status = "Учтено в «Моей волне»".into();
        }
    }

    fn login(&mut self) {
        let Some(sc) = self.sc.clone() else {
            self.status = "Сначала впишите ключи SoundCloud в config.toml".into();
            return;
        };
        self.login_busy = true;
        self.status = "Открыл браузер: подтвердите вход в SoundCloud (ждём до 3 минут)".into();
        let (tx, ctx, port) = (self.tx.clone(), self.ctx.clone(), self.port);
        std::thread::spawn(move || {
            let m = match sc.login(port) {
                Ok(name) => Msg::LoggedIn(name),
                Err(e) => Msg::Error(e.to_string()),
            };
            let _ = tx.send(m);
            ctx.request_repaint();
        });
    }

    /// При запуске: если на диске есть сессия, проверяем, что она жива, и узнаём имя.
    fn check_session(&self) {
        let Some(sc) = self.sc.clone() else { return };
        if !sc.is_logged_in() {
            return;
        }
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let m = match sc.me() {
                Ok(name) => Msg::LoggedIn(name),
                Err(e) => Msg::Error(e.to_string()),
            };
            let _ = tx.send(m);
            ctx.request_repaint();
        });
    }

    fn logout(&mut self) {
        if let Some(sc) = self.sc.clone() {
            std::thread::spawn(move || sc.logout());
        }
        self.user = None;
        self.wave = false;
        self.waiting = false;
        self.status = "Вы вышли из SoundCloud".into();
    }

    fn load_list<F>(&mut self, title: &str, f: F)
    where
        F: FnOnce(&SoundCloud) -> anyhow::Result<Vec<Track>> + Send + 'static,
    {
        let Some(sc) = self.sc.clone() else { return };
        self.status = format!("{title}: загрузка…");
        let title = title.to_string();
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let m = match f(&sc) {
                Ok(v) => Msg::List(title, v),
                Err(e) => Msg::Error(e.to_string()),
            };
            let _ = tx.send(m);
            ctx.request_repaint();
        });
    }

    fn show_likes(&mut self) {
        self.load_list("Лайки", |sc| sc.likes(100));
    }

    fn show_feed(&mut self) {
        self.load_list("Лента подписок", |sc| sc.feed(60));
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::List(title, v) => {
                self.status = format!("{title}: {}", v.len());
                self.queue = v;
                self.cur = None;
                self.wave = false;
                self.waiting = false;
            }
            Msg::Wave(v) => {
                self.wave_busy = false;
                for t in &v {
                    self.taste.mark_seen(t.id);
                }
                if let Some(c) = self.cur {
                    if c > 50 {
                        self.queue.drain(..c - 10);
                        self.cur = Some(10);
                    }
                }
                let start = self.queue.len();
                self.queue.extend(v);
                self.status.clear();
                if self.waiting && start < self.queue.len() {
                    self.waiting = false;
                    self.play_index(start);
                }
            }
            Msg::Ready { id, path } => {
                if self.cur_track().map(|t| t.id) == Some(id) {
                    self.status.clear();
                    self.engine.play(path);
                    self.announce();
                }
            }
            Msg::Failed { id, err } => {
                self.status = err;
                if self.cur_track().map(|t| t.id) == Some(id) {
                    self.advance(None);
                }
            }
            Msg::LoggedIn(name) => {
                self.login_busy = false;
                self.status = format!("Вы вошли как {name}");
                if self.taste.imported_for() != name {
                    if let Some(sc) = self.sc.clone() {
                        let (tx, ctx, n) = (self.tx.clone(), self.ctx.clone(), name.clone());
                        std::thread::spawn(move || {
                            let m = match sc.likes(200) {
                                Ok(v) => Msg::Imported(n, v),
                                Err(e) => Msg::Error(e.to_string()),
                            };
                            let _ = tx.send(m);
                            ctx.request_repaint();
                        });
                    }
                }
                self.user = Some(name);
            }
            Msg::Imported(name, tracks) => {
                self.taste.import_likes(&name, &tracks);
                self.taste.save();
                self.status = format!("Профиль «Моей волны» собран из ваших лайков: {}", tracks.len());
            }
            Msg::Error(e) => {
                self.wave_busy = false;
                self.login_busy = false;
                self.status = e;
            }
        }
    }
}

fn fmt_time(secs: f32) -> String {
    let s = secs.max(0.0) as u32;
    format!("{}:{:02}", s / 60, s % 60)
}

fn local_track(p: PathBuf) -> Track {
    let title = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    Track { title, artist: "Локальный файл".into(), local: Some(p), ..Default::default() }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        while let Ok(m) = self.rx.try_recv() {
            self.handle(m);
        }

        if self.engine.sh.ended.swap(false, Relaxed) {
            match self.engine.take_error() {
                Some(e) => {
                    self.status = e;
                    self.advance(None);
                }
                None => self.advance(Some(Feedback::Finished)),
            }
        }

        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).filter(|p| p.is_file()).collect()
        });
        if !dropped.is_empty() {
            let start = self.queue.len();
            self.wave = false;
            self.waiting = false;
            for p in dropped {
                self.queue.push(local_track(p));
            }
            self.play_index(start);
        }

        // Длительность локального файла становится известна только после открытия.
        if let Some(c) = self.cur {
            let d = self.engine.sh.dur_ms.load(Relaxed);
            let need = self.queue.get(c).map_or(false, |t| t.duration_ms == 0);
            if d > 0 && need {
                self.queue[c].duration_ms = d;
                self.announce();
            }
        }

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.query)
                        .hint_text("Поиск в SoundCloud")
                        .desired_width(240.0),
                );
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Найти").clicked() || enter {
                    self.search();
                }
                ui.separator();
                if ui.selectable_label(self.wave, "Моя волна").clicked() {
                    self.toggle_wave();
                }
                let before = self.mood;
                egui::ComboBox::from_id_salt("mood")
                    .selected_text(MOODS[self.mood].0)
                    .show_ui(ui, |ui| {
                        for (i, (name, _)) in MOODS.iter().enumerate() {
                            ui.selectable_value(&mut self.mood, i, *name);
                        }
                    });
                if self.mood != before && self.wave {
                    let keep = self.cur.map_or(0, |c| c + 1);
                    self.queue.truncate(keep);
                    self.refill();
                }
            });
            ui.horizontal(|ui| match self.user.clone() {
                Some(name) => {
                    ui.label(format!("SoundCloud: {name}"));
                    if ui.button("Мои лайки").clicked() {
                        self.show_likes();
                    }
                    if ui.button("Лента подписок").clicked() {
                        self.show_feed();
                    }
                    if ui.button("Выйти").clicked() {
                        self.logout();
                    }
                }
                None => {
                    let label = if self.login_busy { "Жду вход в браузере…" } else { "Войти через SoundCloud" };
                    if ui.add_enabled(!self.login_busy, egui::Button::new(label)).clicked() {
                        self.login();
                    }
                }
            });
            if !self.status.is_empty() {
                ui.small(&self.status);
            }
            ui.add_space(2.0);
        });

        egui::TopBottomPanel::bottom("bar").show(ctx, |ui| {
            ui.add_space(6.0);
            let playing = self.engine.is_playing();
            let dur = (self.engine.sh.dur_ms.load(Relaxed) as f32 / 1000.0).max(1.0);
            let mut pos = self.engine.position_ms() as f32 / 1000.0;
            ui.horizontal(|ui| {
                if ui.button(if playing { "Пауза" } else { "Играть" }).clicked() {
                    self.engine.toggle_pause();
                    self.announce();
                }
                if ui.button("Дальше").clicked() {
                    self.skip();
                }
                if ui.button("Нравится").clicked() {
                    self.react(Feedback::Like);
                }
                if ui.button("Не то").clicked() {
                    self.react(Feedback::Dislike);
                }
                ui.label(fmt_time(pos));
                ui.spacing_mut().slider_width = (ui.available_width() - 230.0).max(80.0);
                let r = ui.add(egui::Slider::new(&mut pos, 0.0..=dur).show_value(false));
                if r.drag_stopped() || (r.changed() && !r.dragged()) {
                    self.engine.seek(pos as f64);
                    self.announce();
                }
                ui.label(fmt_time(dur));
                ui.spacing_mut().slider_width = 70.0;
                let v = ui.add(egui::Slider::new(&mut self.volume, 0.0..=1.0).show_value(false));
                if v.changed() {
                    self.engine.set_volume(self.volume);
                }
            });
            ui.small(self.engine.format());
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            let mut clicked = None;
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for (i, t) in self.queue.iter().enumerate() {
                    let label = format!("{} — {}", t.artist, t.title);
                    if ui.selectable_label(self.cur == Some(i), label).clicked() {
                        clicked = Some(i);
                    }
                }
                if self.queue.is_empty() {
                    ui.label("Пусто. Найдите треки, включите «Мою волну» или перетащите файлы в окно.");
                }
            });
            if let Some(i) = clicked {
                self.play_index(i);
            }
        });

        // Редкие перерисовки = минимум CPU; воркеры сами будят UI через request_repaint().
        let every = if self.engine.is_playing() { 500 } else { 1500 };
        ctx.request_repaint_after(Duration::from_millis(every));
    }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Sonora")
            .with_inner_size([760.0, 520.0])
            .with_min_inner_size([560.0, 300.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Sonora",
        opts,
        Box::new(|cc| Ok(Box::new(App::new(cc.egui_ctx.clone())))),
    )
}
