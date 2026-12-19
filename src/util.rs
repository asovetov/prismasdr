//! Утилита приёмника: один декодер (APRS / POCSAG / FT8) или ADS-B.
//!
//! У каждого приёмника (свистка) своя утилита — она живёт на сервере и не
//! зависит от того, какая вкладка/окно открыты у слушателя: включил FT8 на
//! RTL и FT8 на ОСЕ на разных частотах — обе работают одновременно.
//! Внутри одного приёмника одновременно только одна утилита: включение
//! новой выключает прежнюю. ADS-B дополнительно гаснет сам, если центр
//! приёмника ушёл от 1090 МГц дальше полосы захвата ADS-B (±2 МГц).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::adsb;
use crate::aprs;
use crate::audio;
use crate::config;
use crate::external;
use crate::journal;
use crate::pocsag;

/// Вид утилиты приёмника.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UtilKind {
    #[default]
    None,
    Aprs,
    Pocsag,
    Ft8,
    Adsb,
}

impl UtilKind {
    pub fn parse(s: &str) -> Option<UtilKind> {
        match s.to_ascii_lowercase().as_str() {
            "none" | "" => Some(UtilKind::None),
            "aprs" => Some(UtilKind::Aprs),
            "pocsag" => Some(UtilKind::Pocsag),
            "ft8" => Some(UtilKind::Ft8),
            "adsb" => Some(UtilKind::Adsb),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            UtilKind::None => "none",
            UtilKind::Aprs => "aprs",
            UtilKind::Pocsag => "pocsag",
            UtilKind::Ft8 => "ft8",
            UtilKind::Adsb => "adsb",
        }
    }
}

/// Что сейчас включено на приёмнике: вид утилиты и частота, на которой она слушает (Гц).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct UtilState {
    #[serde(default)]
    pub kind: UtilKind,
    #[serde(default)]
    pub freq_hz: u32,
}

/// Общее состояние утилит: апдейтят обработчики HTTP/WS, читает воркер и снимок статуса.
#[derive(Default)]
pub struct UtilStateCell {
    inner: Mutex<UtilState>,
    /// «ревизия»: меняется при каждом включении/выключении — воркер по ней
    /// понимает, что надо пересоздать канал/демодулятор
    rev: std::sync::atomic::AtomicU64,
}

impl UtilStateCell {
    pub fn get(&self) -> UtilState {
        self.inner.lock().unwrap().clone()
    }
    pub fn set(&self, st: UtilState) {
        let mut cur = self.inner.lock().unwrap();
        if *cur != st {
            *cur = st;
            self.rev.fetch_add(1, Ordering::Relaxed);
        }
    }
    /// Сменить утилиту, если она сейчас та же (условие, например: ADS-B выключить
    /// при уходе с 1090). Возвращает true, если поменялось.
    pub fn clear_if(&self, kind: UtilKind) -> bool {
        let mut cur = self.inner.lock().unwrap();
        if cur.kind == kind && kind != UtilKind::None {
            *cur = UtilState::default();
            self.rev.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }
    pub fn rev(&self) -> u64 {
        self.rev.load(Ordering::Relaxed)
    }
}

/// Полоса ADS-B: импульс 0,5 мкс виден на широкой ставке и только около 1090 МГц.
pub const ADSB_FREQ_HZ: u32 = 1_090_000_000;
pub const ADSB_HALF_BAND_HZ: i64 = 2_000_000;
/// Минимальная ставка для ADS-B (импульс 0,5 мкс).
pub const ADSB_MIN_RATE: u32 = 2_000_000;

/// Настройки утилиты, нужные воркеру при создании.
#[derive(Clone)]
pub struct UtilSetup {
    /// режим демодуляции и полоса канала утилиты
    pub mode: audio::Mode,
    pub low_hz: f32,
    pub high_hz: f32,
    pub taps: usize,
    /// скорость пейджинга
    pub baud: u32,
    /// внешняя программа FT8 (program, args)
    pub ft8_program: String,
    pub ft8_args: String,
}

impl UtilKind {
    pub fn setup(self, cfg: &config::AppConfig) -> UtilSetup {
        let dec = |kind: &str| {
            cfg.decoders
                .iter()
                .find(|d| d.kind == kind)
                .cloned()
                .unwrap_or(config::DecoderEntry {
                    kind: kind.to_string(),
                    freq_hz: 0,
                    enabled: false,
                    program: String::new(),
                    args: String::new(),
                    baud: 1200,
                })
        };
        match self {
            UtilKind::Aprs => UtilSetup {
                mode: audio::Mode::Nfm,
                low_hz: -6000.0,
                high_hz: 6000.0,
                taps: 127,
                baud: 1200,
                ft8_program: String::new(),
                ft8_args: String::new(),
            },
            UtilKind::Pocsag => {
                let d = dec("pocsag");
                UtilSetup {
                    mode: audio::Mode::Nfm,
                    low_hz: -6000.0,
                    high_hz: 6000.0,
                    taps: 127,
                    baud: if d.baud > 0 { d.baud } else { 1200 },
                    ft8_program: String::new(),
                    ft8_args: String::new(),
                }
            }
            UtilKind::Ft8 => {
                let d = dec("ft8");
                UtilSetup {
                    mode: audio::Mode::Usb,
                    low_hz: 200.0,
                    high_hz: 2800.0,
                    taps: 255,
                    baud: 1200,
                    ft8_program: d.program,
                    ft8_args: if d.args.is_empty() { "-8 {}".to_string() } else { d.args },
                }
            }
            _ => UtilSetup {
                mode: audio::Mode::Usb,
                low_hz: -1200.0,
                high_hz: 1200.0,
                taps: 127,
                baud: 1200,
                ft8_program: String::new(),
                ft8_args: String::new(),
            },
        }
    }
}

/// Канал связи воркера с остальным сервером: что транслировать и куда писать журнал.
pub struct UtilSink {
    pub id: u8,
    /// текстовые сообщения всем клиентам ({"cmd":"decode"...}, {"cmd":"aircraft"...})
    pub text_tx: tokio::sync::broadcast::Sender<Arc<String>>,
    pub journal: Arc<journal::Journal>,
    /// общая таблица бортов (у каждого приёмника своя — приходит от main)
    pub table: Arc<Mutex<std::collections::HashMap<u32, (crate::Aircraft, Instant)>>>,
    pub status: Arc<crate::RxStatus>,
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Состояние работающей утилиты (создаётся заново при смене вида/частоты/ставки).
enum Active {
    None,
    /// декодер с каналом и демодулятором: APRS, POCSAG или FT8
    Decoder {
        chan: audio::Channel,
        kind: UtilKind,
        rate: f32,
        center: u32,
        freq_hz: u32,
        baud: u32,
        aprs: Option<aprs::AprsDemod>,
        ft8: Option<external::ExternalDecoder>,
        produced: Vec<f32>,
        /// для отчёта «декодер жив» раз в минуту
        frames: u32,
        last_report: Instant,
    },
    /// ADS-B: демодулятор + подтверждение бортов
    Adsb {
        demod: adsb::Demodulator,
        msgs: Vec<adsb::AdsbMessage>,
        /// подтверждение ICAO: бортом считается после двух кадров за 2 минуты
        confirmed: std::collections::HashMap<u32, (u32, Instant)>,
        last_broadcast: Instant,
        last_report: Instant,
    },
}

/// Запустить воркер утилит для приёмника `sink.id`. Читает iq из broadcast
/// канала приёмника, следит за UtilStateCell и статусом (центр/ставка).
pub fn spawn(iq: tokio::sync::broadcast::Sender<Arc<Vec<u8>>>, cell: Arc<UtilStateCell>, sink: UtilSink) {
    std::thread::spawn(move || worker(iq, cell, sink));
}

fn worker(iq: tokio::sync::broadcast::Sender<Arc<Vec<u8>>>, cell: Arc<UtilStateCell>, sink: UtilSink) {
    let mut rx = iq.subscribe();
    let mut active = Active::None;
    let mut active_rev: u64 = u64::MAX;
    let mut active_kind = UtilKind::None;
    let id = sink.id;
    loop {
        // 1) Проверить, не надо ли пересоздать/погасить утилиту.
        let center = sink.status.center_hz.load(Ordering::Relaxed);
        let rate = sink.status.rate_hz.load(Ordering::Relaxed);
        let mut st = cell.get();
        if st.kind == UtilKind::Adsb {
            // ADS-B гаснет сам, если центр ушёл от 1090 МГц дальше полосы работы
            let off = (center as i64 - ADSB_FREQ_HZ as i64).abs();
            if off > ADSB_HALF_BAND_HZ || rate < ADSB_MIN_RATE {
                cell.clear_if(UtilKind::Adsb);
                let msg = serde_json::json!({
                    "cmd": "util", "receiver": id, "kind": "none",
                    "reason": "ADS-B выключен: приёмник ушёл с 1090 МГц",
                });
                let _ = sink.text_tx.send(Arc::new(msg.to_string()));
                tracing::info!(
                    "приёмник #{id}: ADS-B выключен: центр {:.3} МГц / ставка {} — вне полосы ADS-B",
                    center as f64 / 1e6, rate
                );
                st = UtilState::default();
            }
        }
        let rev = cell.rev();
        if rev != active_rev || st.kind != active_kind {
            active = Active::None;
            active_rev = rev;
            active_kind = st.kind;
            // забираем настройки декодеров из файла один раз при пересоздании
            let cfg = config::AppConfig::load();
            active = match st.kind {
                UtilKind::None => Active::None,
                UtilKind::Adsb => Active::Adsb {
                    demod: {
                        let mut d = adsb::Demodulator::new();
                        d.set_iq16(sink.status.iq16.load(Ordering::Relaxed));
                        d
                    },
                    msgs: Vec::new(),
                    confirmed: std::collections::HashMap::new(),
                    last_broadcast: Instant::now() - Duration::from_secs(10),
                    last_report: Instant::now(),
                },
                k @ (UtilKind::Aprs | UtilKind::Pocsag | UtilKind::Ft8) => {
                    let setup = k.setup(&cfg);
                    let freq_hz = if st.freq_hz > 0 { st.freq_hz } else { center };
                    let offset = freq_hz as f32 - center as f32;
                    let mut chan = audio::Channel::new(setup.mode, offset, rate as f32);
                    chan.set_passband(setup.low_hz, setup.high_hz, setup.taps);
                    chan.set_iq16(sink.status.iq16.load(Ordering::Relaxed));
                    let aprs_d = if k == UtilKind::Aprs { Some(aprs::AprsDemod::new(48_000.0)) } else { None };
                    let ft8_d = if k == UtilKind::Ft8 {
                        Some(external::ExternalDecoder::new(
                            external::ExternalConfig {
                                name: "FT8".into(),
                                program: setup.ft8_program.clone(),
                                args: setup.ft8_args.clone(),
                                freq_hz,
                                enabled: true,
                                window_s: 15,
                            },
                            48_000.0,
                        ))
                    } else { None };
                    tracing::info!(
                        "приёмник #{id}: утилита {} включена на {:.3} МГц (центр {:.3})",
                        k.as_str(), freq_hz as f64 / 1e6, center as f64 / 1e6
                    );
                    Active::Decoder {
                        chan, kind: k, rate: rate as f32, center, freq_hz, baud: setup.baud,
                        aprs: aprs_d, ft8: ft8_d, produced: Vec::new(),
                        frames: 0, last_report: Instant::now(),
                    }
                }
            };
        }

        // 2) Взять следующую порцию IQ (или таймаут, чтобы проверить смену утилиты).
        let chunk = match rx.try_recv() {
            Ok(c) => c,
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => return,
        };

        let center = sink.status.center_hz.load(Ordering::Relaxed);
        let rate = sink.status.rate_hz.load(Ordering::Relaxed);
        match active {
            Active::None => continue,
            Active::Adsb { ref mut demod, ref mut msgs, ref mut confirmed, ref mut last_broadcast, ref mut last_report } => {
                let on_1090 = (center as i64 - ADSB_FREQ_HZ as i64).abs() <= ADSB_HALF_BAND_HZ;
                if rate >= ADSB_MIN_RATE && on_1090 {
                    let mut fix: Option<(u32, f64, f64)> = None;
                    msgs.clear();
                    demod.process(&chunk, rate as f64, msgs, &mut fix);
                    if !msgs.is_empty() {
                        let mut table = sink.table.lock().unwrap();
                        for m in msgs.iter() {
                            let now = Instant::now();
                            let hit = confirmed.entry(m.icao).or_insert_with(|| (0u32, now));
                            if now.duration_since(hit.1) > Duration::from_secs(120) {
                                *hit = (0, now);
                            }
                            hit.0 = hit.0.saturating_add(1);
                            let seen = hit.0;
                            let text = match m.callsign() {
                                Some(cs) => cs.trim().to_string(),
                                None => m
                                    .altitude()
                                    .map(|a| format!("высота {a} фт"))
                                    .or_else(|| m.velocity().map(|(s, h)| format!("{s:.0} уз {h:.0}°")))
                                    .unwrap_or_default(),
                            };
                            if seen < 2 {
                                continue;
                            }
                            sink.journal.append(journal::Event {
                                ts: now_ts(),
                                kind: "aircraft".into(),
                                rx: id,
                                freq_hz: center,
                                id: format!("{:06X}", m.icao),
                                text,
                                lat: None,
                                lon: None,
                                alt_ft: m.altitude(),
                                speed_kt: m.velocity().map(|v| v.0),
                                heading: m.velocity().map(|v| v.1),
                            });
                            let entry = table
                                .entry(m.icao)
                                .or_insert_with(|| (crate::Aircraft::default(), Instant::now()));
                            entry.1 = Instant::now();
                            entry.0.icao = format!("{:06X}", m.icao);
                            if let Some(cs) = m.callsign() {
                                entry.0.callsign = Some(cs.trim().to_string());
                            }
                            if let Some(alt) = m.altitude() {
                                entry.0.alt_ft = Some(alt);
                            }
                            if let Some((kt, hdg)) = m.velocity() {
                                entry.0.speed_kt = Some(kt);
                                entry.0.heading = Some(hdg);
                            }
                        }
                        if let Some((icao, lat, lon)) = fix {
                            if let Some(entry) = table.get_mut(&icao) {
                                entry.0.lat = Some(lat);
                                entry.0.lon = Some(lon);
                                sink.journal.append(journal::Event {
                                    ts: now_ts(),
                                    kind: "aircraft".into(),
                                    rx: id,
                                    freq_hz: center,
                                    id: format!("{icao:06X}"),
                                    text: entry.0.callsign.clone().unwrap_or_default(),
                                    lat: Some(lat),
                                    lon: Some(lon),
                                    alt_ft: entry.0.alt_ft,
                                    speed_kt: entry.0.speed_kt,
                                    heading: entry.0.heading,
                                });
                            }
                        }
                        table.retain(|_, (_, seen)| seen.elapsed().as_secs() < 300);
                    }
                    if last_broadcast.elapsed() >= Duration::from_secs(1) {
                        *last_broadcast = Instant::now();
                        let table = sink.table.lock().unwrap();
                        let list: Vec<serde_json::Value> = table
                            .values()
                            .map(|(ac, seen)| {
                                serde_json::json!({
                                    "icao": ac.icao,
                                    "callsign": ac.callsign,
                                    "alt_ft": ac.alt_ft,
                                    "speed_kt": ac.speed_kt,
                                    "heading": ac.heading,
                                    "lat": ac.lat,
                                    "lon": ac.lon,
                                    "age_s": seen.elapsed().as_secs(),
                                })
                            })
                            .collect();
                        let msg = serde_json::json!({"cmd": "aircraft", "receiver": id, "list": list});
                        let _ = sink.text_tx.send(Arc::new(msg.to_string()));
                    }
                    sink.status.adsb_preambles.store(demod.preambles, Ordering::Relaxed);
                    sink.status.adsb_crc.store(demod.crc_ok, Ordering::Relaxed);
                    sink.status.adsb_aircraft.store(sink.table.lock().unwrap().len() as u64, Ordering::Relaxed);
                    if last_report.elapsed() >= Duration::from_secs(30) {
                        *last_report = Instant::now();
                        tracing::info!(
                            "приёмник #{id}: ADS-B преамбул {}, чётность {}, сообщений {}, шум {:.2}, среднее {:.1}",
                            demod.preambles, demod.crc_ok, demod.df17, demod.last_noise, demod.last_mean
                        );
                    }
                }
            }
            Active::Decoder { ref mut chan, kind, rate: chan_rate, center: ref mut chan_center, freq_hz, ref baud, ref mut aprs, ref mut ft8, ref mut produced, ref mut frames, ref mut last_report, .. } => {
                // Смена центра при той же ставке — просто обновляем смещение
                // (утилита слушает свою абсолютную частоту, пока та в полосе)
                if center != *chan_center && rate as f32 == chan_rate {
                    *chan_center = center;
                    let offset = freq_hz as f32 - center as f32;
                    chan.set_offset(offset, chan_rate);
                }
                if rate as f32 != chan_rate {
                    // ставку поменяли (зум) — пусть воркер пересоздаст канал
                    active_rev = u64::MAX;
                    continue;
                }
                produced.clear();
                chan.process(&chunk, produced);
                if let Some(d) = aprs.as_mut() {
                    let mut got = Vec::new();
                    d.process(produced, &mut got);
                    for f in got {
                        *frames += 1;
                        let pos = f.position();
                        let text = format!("{}: {}", f.header(), f.info);
                        let msg = serde_json::json!({
                            "cmd": "decode", "kind": "aprs", "id": f.source, "receiver": id,
                            "text": text,
                            "lat": pos.map(|p| p.0), "lon": pos.map(|p| p.1),
                        });
                        sink.journal.append(journal::Event {
                            ts: now_ts(), kind: "aprs".into(), rx: id, freq_hz,
                            id: f.source.clone(), text,
                            lat: pos.map(|p| p.0), lon: pos.map(|p| p.1),
                            alt_ft: None, speed_kt: None, heading: None,
                        });
                        let _ = sink.text_tx.send(Arc::new(msg.to_string()));
                    }
                }
                if kind == UtilKind::Pocsag {
                    let bits = pocsag::bits_from_audio(produced, 48_000.0, *baud);
                    for m in pocsag::decode_bits(&bits) {
                        let text = m.render();
                        if text.trim().is_empty() {
                            continue;
                        }
                        *frames += 1;
                        let msg = serde_json::json!({
                            "cmd": "decode", "kind": "pocsag", "receiver": id,
                            "id": format!("{:07}", m.address), "text": text,
                            "numeric": m.numeric,
                        });
                        sink.journal.append(journal::Event {
                            ts: now_ts(), kind: "pocsag".into(), rx: id, freq_hz,
                            id: format!("{:07}", m.address), text,
                            lat: None, lon: None, alt_ft: None, speed_kt: None, heading: None,
                        });
                        let _ = sink.text_tx.send(Arc::new(msg.to_string()));
                    }
                }
                if let Some(ext) = ft8.as_mut() {
                    if let Some(lines) = ext.feed(produced) {
                        for line in lines {
                            let msg = serde_json::json!({
                                "cmd": "decode", "kind": "ft8", "id": "ft8", "receiver": id, "text": line,
                            });
                            sink.journal.append(journal::Event {
                                ts: now_ts(), kind: "ft8".into(), rx: id, freq_hz,
                                id: "ft8".into(), text: line,
                                lat: None, lon: None, alt_ft: None, speed_kt: None, heading: None,
                            });
                            let _ = sink.text_tx.send(Arc::new(msg.to_string()));
                        }
                    }
                }
                if last_report.elapsed() >= Duration::from_secs(60) {
                    *last_report = Instant::now();
                    let n = *frames;
                    *frames = 0;
                    if kind == UtilKind::Aprs {
                        tracing::info!("приёмник #{id}: APRS на {:.3} МГц: пакетов за минуту {n}", freq_hz as f64 / 1e6);
                    }
                }
            }
        }
    }
}
