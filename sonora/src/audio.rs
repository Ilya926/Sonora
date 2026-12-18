//! Аудиодвижок: symphonia (декодирование) -> rubato (ресемплинг, только если нужен) -> cpal (вывод).
//! Память: кольцевой буфер на ~1 секунду звука, треки не грузятся в RAM целиком.

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::{
    traits::{Consumer, Observer, Producer, Split},
    HeapProd, HeapRb,
};
use rubato::{FftFixedIn, Resampler};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc::{channel, Receiver, Sender, TryRecvError},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CodecParameters, DecoderOptions, CODEC_TYPE_NULL},
    errors::Error as SymErr,
    formats::{FormatOptions, SeekMode, SeekTo},
    io::MediaSourceStream,
    meta::MetadataOptions,
    probe::Hint,
    units::Time,
};

pub struct Shared {
    pub playing: AtomicBool,
    pub ended: AtomicBool,
    pub loaded: AtomicBool,
    pub pos_ms: AtomicU64,
    pub dur_ms: AtomicU64,
    volume_bits: AtomicU32,
    format: Mutex<String>,
    error: Mutex<Option<String>>,
}

enum Cmd {
    Play { path: PathBuf, start: f64, paused: bool },
    Seek(f64),
    Stop,
}

enum Outcome {
    Finished,
    Stopped,
    Next(Cmd),
}

pub struct Engine {
    tx: Sender<Cmd>,
    pub sh: Arc<Shared>,
}

impl Engine {
    pub fn new() -> Self {
        let sh = Arc::new(Shared {
            playing: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            loaded: AtomicBool::new(false),
            pos_ms: AtomicU64::new(0),
            dur_ms: AtomicU64::new(0),
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            format: Mutex::new(String::new()),
            error: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let sh2 = sh.clone();
        thread::Builder::new()
            .name("audio".into())
            .spawn(move || worker(rx, sh2))
            .expect("не удалось запустить аудиопоток");
        Self { tx, sh }
    }

    pub fn play(&self, path: PathBuf) {
        self.sh.dur_ms.store(0, Relaxed);
        self.sh.pos_ms.store(0, Relaxed);
        self.sh.playing.store(true, Relaxed);
        self.sh.loaded.store(true, Relaxed);
        let _ = self.tx.send(Cmd::Play { path, start: 0.0, paused: false });
    }

    pub fn seek(&self, secs: f64) {
        self.sh.pos_ms.store((secs * 1000.0) as u64, Relaxed);
        let _ = self.tx.send(Cmd::Seek(secs));
    }

    pub fn stop(&self) {
        self.sh.playing.store(false, Relaxed);
        self.sh.loaded.store(false, Relaxed);
        let _ = self.tx.send(Cmd::Stop);
    }

    pub fn toggle_pause(&self) {
        if self.sh.loaded.load(Relaxed) {
            let p = self.sh.playing.load(Relaxed);
            self.sh.playing.store(!p, Relaxed);
        }
    }

    pub fn is_playing(&self) -> bool {
        self.sh.loaded.load(Relaxed) && self.sh.playing.load(Relaxed)
    }

    pub fn position_ms(&self) -> u64 {
        self.sh.pos_ms.load(Relaxed)
    }

    pub fn set_volume(&self, v: f32) {
        self.sh.volume_bits.store(v.clamp(0.0, 1.0).to_bits(), Relaxed);
    }

    pub fn format(&self) -> String {
        self.sh.format.lock().unwrap().clone()
    }

    pub fn take_error(&self) -> Option<String> {
        self.sh.error.lock().unwrap().take()
    }
}

fn worker(rx: Receiver<Cmd>, sh: Arc<Shared>) {
    let mut next: Option<Cmd> = None;
    loop {
        let cmd = match next.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => return,
            },
        };
        if let Cmd::Play { path, start, paused } = cmd {
            *sh.error.lock().unwrap() = None;
            sh.playing.store(!paused, Relaxed);
            sh.loaded.store(true, Relaxed);
            match play_file(&path, start, &sh, &rx) {
                Ok(Outcome::Finished) => {
                    sh.loaded.store(false, Relaxed);
                    sh.ended.store(true, Relaxed);
                }
                Ok(Outcome::Stopped) => {
                    sh.loaded.store(false, Relaxed);
                    sh.playing.store(false, Relaxed);
                }
                Ok(Outcome::Next(c)) => next = Some(c),
                Err(e) => {
                    *sh.error.lock().unwrap() = Some(format!("{}: {e}", path.display()));
                    sh.loaded.store(false, Relaxed);
                    sh.ended.store(true, Relaxed);
                }
            }
        }
    }
}

fn poll(rx: &Receiver<Cmd>, sh: &Shared, path: &Path) -> Option<Outcome> {
    match rx.try_recv() {
        Ok(Cmd::Seek(s)) => Some(Outcome::Next(Cmd::Play {
            path: path.to_path_buf(),
            start: s,
            paused: !sh.playing.load(Relaxed),
        })),
        Ok(c @ Cmd::Play { .. }) => Some(Outcome::Next(c)),
        Ok(Cmd::Stop) | Err(TryRecvError::Disconnected) => Some(Outcome::Stopped),
        Err(TryRecvError::Empty) => None,
    }
}

fn play_file(path: &Path, start: f64, sh: &Arc<Shared>, rx: &Receiver<Cmd>) -> Result<Outcome> {
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("в файле нет аудиодорожки"))?;
    let track_id = track.id;
    let params = track.codec_params.clone();
    let mut decoder = symphonia::default::get_codecs().make(&params, &DecoderOptions::default())?;

    if let (Some(n), Some(r)) = (params.n_frames, params.sample_rate) {
        sh.dur_ms.store(n * 1000 / r as u64, Relaxed);
    }

    let mut base_ms = 0u64;
    if start > 0.5
        && format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time { time: Time::from(start), track_id: Some(track_id) },
            )
            .is_ok()
    {
        base_ms = (start * 1000.0) as u64;
        decoder.reset();
    }

    let mut out: Option<Out> = None;
    let mut sbuf: Option<SampleBuffer<f32>> = None;

    loop {
        if let Some(r) = poll(rx, sh, path) {
            return Ok(r);
        }
        if let Some(o) = out.as_mut() {
            o.flush();
            sh.pos_ms.store(base_ms + o.played.load(Relaxed) * 1000 / o.rate as u64, Relaxed);
            if o.has_pending() {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
        }

        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymErr::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymErr::ResetRequired) => break,
            Err(e) => return Err(e.into()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymErr::DecodeError(_)) => continue,
            Err(e) => return Err(e.into()),
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count();

        if out.is_none() {
            let o = Out::new(spec.rate, channels, sh)?;
            *sh.format.lock().unwrap() = describe(&params, spec.rate, o.rate);
            out = Some(o);
        }
        if sbuf.as_ref().map_or(true, |b| b.capacity() < decoded.capacity() * channels) {
            sbuf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
        }
        let sb = sbuf.as_mut().unwrap();
        sb.copy_interleaved_ref(decoded);
        if let Some(o) = out.as_mut() {
            o.push(sb.samples())?;
        }
    }

    // Конец файла: ждём, пока доиграет буфер.
    loop {
        if let Some(r) = poll(rx, sh, path) {
            return Ok(r);
        }
        match out.as_mut() {
            Some(o) => {
                o.flush();
                sh.pos_ms.store(base_ms + o.played.load(Relaxed) * 1000 / o.rate as u64, Relaxed);
                if !o.has_pending() && o.prod.occupied_len() == 0 {
                    thread::sleep(Duration::from_millis(200));
                    return Ok(Outcome::Finished);
                }
            }
            None => return Ok(Outcome::Finished),
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn describe(p: &CodecParameters, src: u32, dst: u32) -> String {
    let name = symphonia::default::get_codecs()
        .get_codec(p.codec)
        .map(|d| d.short_name)
        .unwrap_or("?")
        .to_uppercase();
    let bits = p.bits_per_sample.map(|b| format!(" {b}-bit")).unwrap_or_default();
    let path = if src == dst {
        "без ресемплинга".to_string()
    } else {
        format!("ресемплинг → {:.1} кГц", dst as f32 / 1000.0)
    };
    format!("{name}{bits} {:.1} кГц · {path} · WASAPI shared", src as f32 / 1000.0)
}

struct Out {
    _stream: cpal::Stream,
    prod: HeapProd<f32>,
    played: Arc<AtomicU64>,
    rate: u32,
    ch: usize,
    src_ch: usize,
    rs: Option<FftFixedIn<f32>>,
    inbuf: Vec<Vec<f32>>,
    tmp: Vec<f32>,
    pending: Vec<f32>,
    ppos: usize,
}

impl Out {
    fn new(src_rate: u32, src_ch: usize, sh: &Arc<Shared>) -> Result<Self> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| anyhow!("не найдено устройство вывода"))?;
        let cfg = device.default_output_config()?;
        if cfg.sample_format() != cpal::SampleFormat::F32 {
            return Err(anyhow!("формат вывода {:?} пока не поддерживается", cfg.sample_format()));
        }
        let rate = cfg.sample_rate().0;
        let ch = cfg.channels() as usize;
        let scfg: cpal::StreamConfig = cfg.into();

        let rb = HeapRb::<f32>::new(rate as usize * ch); // ~1 секунда
        let (prod, mut cons) = rb.split();
        let played = Arc::new(AtomicU64::new(0));
        let (sh2, pl2) = (sh.clone(), played.clone());

        let stream = device.build_output_stream(
            &scfg,
            move |data: &mut [f32], _| {
                if !sh2.playing.load(Relaxed) {
                    data.fill(0.0);
                    return;
                }
                let vol = f32::from_bits(sh2.volume_bits.load(Relaxed));
                let n = cons.pop_slice(data);
                if vol < 0.999 {
                    for s in &mut data[..n] {
                        *s *= vol;
                    }
                }
                data[n..].fill(0.0);
                pl2.fetch_add((n / ch) as u64, Relaxed);
            },
            |e| eprintln!("audio: {e}"),
            None,
        )?;
        stream.play()?;

        let rs = if rate != src_rate {
            Some(FftFixedIn::<f32>::new(src_rate as usize, rate as usize, 1024, 2, ch)?)
        } else {
            None
        };

        Ok(Self {
            _stream: stream,
            prod,
            played,
            rate,
            ch,
            src_ch,
            rs,
            inbuf: vec![Vec::new(); ch],
            tmp: Vec::new(),
            pending: Vec::new(),
            ppos: 0,
        })
    }

    fn push(&mut self, src: &[f32]) -> Result<()> {
        remap(src, self.src_ch, self.ch, &mut self.tmp);
        match &mut self.rs {
            None => self.pending.extend_from_slice(&self.tmp),
            Some(rs) => {
                for frame in self.tmp.chunks_exact(self.ch) {
                    for (c, s) in frame.iter().enumerate() {
                        self.inbuf[c].push(*s);
                    }
                }
                let need = rs.input_frames_next();
                while self.inbuf[0].len() >= need {
                    let chunk: Vec<Vec<f32>> =
                        self.inbuf.iter_mut().map(|b| b.drain(..need).collect()).collect();
                    let out = rs.process(&chunk, None)?;
                    let n = out[0].len();
                    for i in 0..n {
                        for c in 0..self.ch {
                            self.pending.push(out[c][i]);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self) {
        if self.ppos < self.pending.len() {
            let n = self.prod.push_slice(&self.pending[self.ppos..]);
            self.ppos += n;
        }
        if self.ppos >= self.pending.len() {
            self.pending.clear();
            self.ppos = 0;
        }
    }

    fn has_pending(&self) -> bool {
        self.ppos < self.pending.len()
    }
}

/// Простое перераспределение каналов: моно -> все, лишние каналы источника отбрасываются
/// (многоканал -> стерео без даунмикса, это TODO), недостающие заполняются тишиной.
fn remap(src: &[f32], sc: usize, oc: usize, dst: &mut Vec<f32>) {
    dst.clear();
    if sc == 0 {
        return;
    }
    for frame in src.chunks_exact(sc) {
        for c in 0..oc {
            let v = if sc == oc {
                frame[c]
            } else if sc == 1 {
                frame[0]
            } else if c < sc {
                frame[c]
            } else {
                0.0
            };
            dst.push(v);
        }
    }
}
