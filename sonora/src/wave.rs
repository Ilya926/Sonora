//! «Моя волна»: локальный вкус-профиль (теги и артисты с весами) + кандидаты из SoundCloud
//! (related от лайкнутых треков + поиск по любимому тегу/настроению), скоринг, немного случайности.
//! Никакого ML и сервера: профиль — один маленький JSON-файл.

use crate::soundcloud::{SoundCloud, Track};
use anyhow::{anyhow, Result};
use rand::{seq::SliceRandom, Rng};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone, Copy, PartialEq)]
pub enum Feedback {
    Like,
    Finished,
    Skip,
    Dislike,
}

#[derive(Clone, Serialize, Deserialize)]
struct Seed {
    id: u64,
    urn: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Taste {
    tags: HashMap<String, f32>,
    artists: HashMap<String, f32>,
    seeds: Vec<Seed>,
    seen: VecDeque<u64>,
    #[serde(default)]
    imported_for: String,
}

impl Taste {
    fn path() -> std::path::PathBuf {
        dirs::data_local_dir().unwrap_or_default().join("sonora").join("taste.json")
    }

    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let p = Self::path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(s) = serde_json::to_string(self) {
            let _ = std::fs::write(p, s);
        }
    }

    pub fn mark_seen(&mut self, id: u64) {
        self.seen.push_back(id);
        while self.seen.len() > 600 {
            self.seen.pop_front();
        }
    }

    pub fn imported_for(&self) -> &str {
        &self.imported_for
    }

    /// Первичный профиль из лайков аккаунта SoundCloud (слабее, чем лайк внутри плеера).
    /// Лайкнутые треки помечаются «слышанными», чтобы волна не предлагала их снова.
    pub fn import_likes(&mut self, user: &str, likes: &[Track]) {
        for t in likes {
            for tag in &t.tags {
                *self.tags.entry(tag.clone()).or_default() += 1.0;
            }
            *self.artists.entry(t.artist.to_lowercase()).or_default() += 1.5;
            self.mark_seen(t.id);
        }
        // Лайки приходят новыми первыми; в seeds самые свежие должны оказаться в конце.
        for t in likes.iter().take(40).rev() {
            if !self.seeds.iter().any(|s| s.id == t.id) {
                self.seeds.push(Seed { id: t.id, urn: t.urn.clone() });
            }
        }
        while self.seeds.len() > 40 {
            self.seeds.remove(0);
        }
        self.imported_for = user.to_string();
    }

    pub fn feedback(&mut self, t: &Track, fb: Feedback) {
        let w = match fb {
            Feedback::Like => 3.0,
            Feedback::Finished => 1.0,
            Feedback::Skip => -1.0,
            Feedback::Dislike => -4.0,
        };
        // Старые вкусы постепенно «забываются».
        for v in self.tags.values_mut().chain(self.artists.values_mut()) {
            *v *= 0.995;
        }
        for tag in &t.tags {
            *self.tags.entry(tag.clone()).or_default() += w;
        }
        *self.artists.entry(t.artist.to_lowercase()).or_default() += w * 1.5;

        if fb == Feedback::Like && !self.seeds.iter().any(|s| s.id == t.id) {
            self.seeds.push(Seed { id: t.id, urn: t.urn.clone() });
            if self.seeds.len() > 40 {
                self.seeds.remove(0);
            }
        }
        if fb == Feedback::Dislike {
            self.seeds.retain(|s| s.id != t.id);
        }
        self.mark_seen(t.id);

        if self.tags.len() > 500 {
            self.tags.retain(|_, v| v.abs() > 0.2);
        }
        if self.artists.len() > 500 {
            self.artists.retain(|_, v| v.abs() > 0.2);
        }
    }

    fn score(&self, t: &Track) -> f32 {
        let tag_sum: f32 = t.tags.iter().filter_map(|x| self.tags.get(x)).sum();
        let norm = (t.tags.len().max(1) as f32).sqrt();
        let artist = self.artists.get(&t.artist.to_lowercase()).copied().unwrap_or(0.0);
        tag_sum / norm + artist
    }

    fn pick_tag<R: Rng>(&self, rng: &mut R) -> Option<String> {
        let mut v: Vec<(&String, &f32)> = self.tags.iter().filter(|(_, w)| **w > 0.5).collect();
        v.sort_by(|a, b| b.1.total_cmp(a.1));
        v.truncate(5);
        v.choose(rng).map(|&(k, _)| k.clone())
    }
}

const COLD_START: [&str; 6] = ["electronic", "hip hop", "indie", "lofi", "ambient", "house"];

/// Следующая порция треков для очереди «Моей волны».
pub fn next_batch(sc: &SoundCloud, taste: &Taste, mood: Option<&str>) -> Result<Vec<Track>> {
    let mut rng = rand::thread_rng();
    let mut pool: Vec<Track> = Vec::new();

    // 1) «Похожие» на случайные лайкнутые треки.
    let mut seeds = taste.seeds.clone();
    seeds.shuffle(&mut rng);
    for s in seeds.iter().take(3) {
        let key = if s.urn.is_empty() { s.id.to_string() } else { s.urn.clone() };
        if let Ok(mut v) = sc.related(&key, 15) {
            pool.append(&mut v);
        }
    }

    // 1б) Свежие треки из подписок (только если вошли в аккаунт и не выбрано настроение).
    if mood.is_none() && sc.is_logged_in() {
        if let Ok(mut v) = sc.feed(20) {
            pool.append(&mut v);
        }
    }

    // 2) Поиск по настроению или по одному из любимых тегов (холодный старт — жанр наугад).
    let query = match mood {
        Some(m) => m.to_string(),
        None => match taste.pick_tag(&mut rng) {
            Some(t) => t,
            None => COLD_START[rng.gen_range(0..COLD_START.len())].to_string(),
        },
    };
    if let Ok(mut v) = sc.search(&query, 30) {
        pool.append(&mut v);
    }
    if pool.is_empty() {
        return Err(anyhow!("SoundCloud не вернул треков для волны"));
    }

    // 3) Фильтр уже слышанного, скоринг с шумом.
    let seen: HashSet<u64> = taste.seen.iter().copied().collect();
    let mut dedup = HashSet::new();
    let mut scored: Vec<(f32, Track)> = pool
        .into_iter()
        .filter(|t| !seen.contains(&t.id) && dedup.insert(t.id))
        .map(|t| {
            let s = taste.score(&t) + rng.gen_range(-1.5..1.5);
            (s, t)
        })
        .collect();
    if scored.is_empty() {
        return Err(anyhow!("новых треков для волны не нашлось"));
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut batch: Vec<Track> = scored.iter().take(10).map(|(_, t)| t.clone()).collect();

    // 4) Два «исследовательских» трека из нижней половины, чтобы волна не замыкалась.
    if scored.len() > 20 {
        for _ in 0..2 {
            let t = scored[rng.gen_range(scored.len() / 2..scored.len())].1.clone();
            let at = rng.gen_range(0..=batch.len());
            batch.insert(at, t);
        }
    }
    Ok(batch)
}
