//! Призма SDR — сервер приёма.
//!
//! Каждый приёмник живёт в своём потоке: открывает свисток, читает поток
//! асинхронно и рассылает спектр по общему каналу с меткой приёмника.
//! Слушатель выбирает приёмник, получает его звук и видит водопады всех сразу.

mod adsb;
mod aprs;
mod audio;
mod config;
mod dsp;
mod external;
mod pocsag;
mod rtl;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;
use axum::http::{header, HeaderValue};
use tracing::{info, warn};

const FFT_BINS: usize = 2048;

/// Ступени частоты дискретизации от быстрой к осторожной. Экземпляры свистков
/// держат верхнюю по-разному: если поток рвётся, пробуем следующую.
const RATE_LADDER: [u32; 3] = [2_400_000, 1_920_000, 1_536_000];

#[derive(Default)]
struct RxStatus {
    center_hz: AtomicU32,
    rate_hz: AtomicU32,
    freq_min: AtomicU32,
    freq_max: AtomicU32,
    alive: AtomicBool,
    device: Mutex<String>,
    /// причина последнего отказа перестройки: отдаём её клиенту
    last_error: Mutex<String>,
    /// частота, которую просили: после переоткрытия устройства её и ставим
    wanted_hz: AtomicU32,
    /// счётчики ADS-B: по ним видно, что разбор идёт и что слышно
    adsb_preambles: AtomicU64,
    adsb_crc: AtomicU64,
    adsb_aircraft: AtomicU64,
}

impl RxStatus {
    /// Проверка до железа: невозможную частоту в тюнер не отправляем.
    fn check_freq(&self, hz: u32) -> Result<(), String> {
        let (min, max) = (
            self.freq_min.load(Ordering::Relaxed),
            self.freq_max.load(Ordering::Relaxed),
        );
        if min == 0 || max == 0 {
            return Ok(());
        }
        if hz < min || hz > max {
            return Err(format!(
                "{:.3} МГц вне диапазона приёмника — он принимает {:.0}…{:.0} МГц",
                hz as f64 / 1e6,
                min as f64 / 1e6,
                max as f64 / 1e6
            ));
        }
        Ok(())
    }
}

struct Rx {
    id: u8,
    name: String,
    status: Arc<RxStatus>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
    cmd: mpsc::UnboundedSender<Cmd>,
}

/// Борт в таблице наблюдения.
#[derive(Clone, Default, Serialize)]
pub struct Aircraft {
    icao: String,
    callsign: Option<String>,
    alt_ft: Option<i32>,
    speed_kt: Option<f64>,
    heading: Option<f64>,
    lat: Option<f64>,
    lon: Option<f64>,
    /// сколько секунд назад борт слышали
    age_s: u64,
}

pub type AircraftTable = Arc<Mutex<std::collections::HashMap<u32, (Aircraft, std::time::Instant)>>>;

/// Что поймали декодеры: APRS, пейджинг, FT8.
#[derive(Clone, Serialize)]
pub struct Heard {
    kind: String,
    id: String,
    freq_hz: u32,
    lat: Option<f64>,
    lon: Option<f64>,
    text: String,
    age_s: u64,
}

pub type HeardLog = Arc<Mutex<Vec<(Heard, std::time::Instant)>>>;

static DEMO_ON: AtomicBool = AtomicBool::new(false);

#[derive(Clone)]
struct App {
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    aircraft: broadcast::Sender<Arc<String>>,
    receivers: Arc<Vec<Rx>>,
    table: AircraftTable,
    heard: HeardLog,
    config: Arc<Mutex<config::AppConfig>>,
}

enum Cmd {
    Center(u32),
    Gain(f64),
    /// смена частоты дискретизации: для зума, чтобы бины ложились плотнее
    Rate(u32),
}

#[derive(Serialize)]
struct RxOut {
    id: u8,
    name: String,
    device: String,
    center_hz: u32,
    rate_hz: u32,
    freq_min: u32,
    freq_max: u32,
    alive: bool,
    bins: usize,
}

#[derive(Deserialize)]
struct TuneIn {
    center_hz: Option<u32>,
    gain_db: Option<f64>,
    receiver: Option<u8>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let settings = config::AppConfig::load();
    if let Err(e) = config::validate(&settings) {
        warn!("настройки выглядят неверно: {e}");
    }
    info!("настройки: {} приёмник(ов), доступ {:?}", settings.receivers.len(), settings.access);

    let devices = rtl::devices();
    let demo_env = std::env::var("PRISMA_DEMO").ok();
    // демо включается либо переменной окружения, либо настройкой из админки
    let demo = demo_env.is_some() || settings.demo;
    DEMO_ON.store(demo, Ordering::Relaxed);
    for d in &devices {
        info!("найден приёмник #{}: {} {}", d.index, d.name, d.serial);
    }
    if devices.is_empty() && !demo {
        warn!("свистков не найдено — работаю демо-источником, пока прибор не появится");
    }

    let (frames, _) = broadcast::channel::<Arc<Vec<u8>>>(32);
    let (ac_tx, _) = broadcast::channel::<Arc<String>>(16);
    let table: AircraftTable = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let heard: HeardLog = Arc::new(Mutex::new(Vec::new()));
    let mut receivers = Vec::new();

    // По приёмнику на каждое найденное устройство; без приборов — один демо.
    // в демо можно попросить несколько источников: PRISMA_DEMO=3
    let demo_count = demo_env
        .as_deref()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    let count = if devices.is_empty() { demo_count } else { devices.len() };
    for slot in 0..count {
        let info = devices.get(slot).cloned();
        let (iq_tx, _) = broadcast::channel::<Arc<Vec<u8>>>(32);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();

        let rx_cfg = settings
            .receivers
            .get(slot)
            .cloned()
            .unwrap_or_default();
        let name = if rx_cfg.name.trim().is_empty() {
            format!("приёмник {}", slot + 1)
        } else {
            rx_cfg.name.clone()
        };

        let status = Arc::new(RxStatus::default());
        let id = slot as u8;

        {
            let status = status.clone();
            let frames = frames.clone();
            let iq = iq_tx.clone();
            let table = table.clone();
            let ac_tx = ac_tx.clone();
            std::thread::spawn(move || {
                run_receiver(
                    id, info, demo, rx_cfg, status, frames, iq, table, ac_tx, cmd_rx,
                )
            });
        }

        receivers.push(Rx {
            id,
            name,
            status,
            iq: iq_tx,
            cmd: cmd_tx,
        });
    }

    let app_state = App {
        frames,
        aircraft: ac_tx,
        receivers: Arc::new(receivers),
        table: table.clone(),
        heard: heard.clone(),
        config: Arc::new(Mutex::new(settings)),
    };

    let app = Router::new()
        .route("/api/status", get(api_status))
        .route("/api/tune", post(api_tune))
        .route("/api/aircraft", get(api_aircraft))
        .route("/api/heard", get(api_heard))
        .route("/api/presets", get(api_presets))
        .route("/api/where", get(api_where))
        .route("/api/admin/config", get(api_admin_get).post(api_admin_set))
        .route("/api/admin/state", get(api_admin_state))
        .route("/ws", get(ws_handler))
        .fallback_service(ServeDir::new("web"))
        // страница без кеша: иначе браузер держит старый скрипт и правки не видны
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, must-revalidate"),
        ))
        .with_state(app_state);

    let addr = std::env::var("PRISMA_ADDR").unwrap_or_else(|_| "0.0.0.0:8073".into());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!("Призма SDR слушает http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

fn snapshot(app: &App) -> Vec<RxOut> {
    app.receivers
        .iter()
        .map(|rx| {
            let st = &rx.status;
            RxOut {
                id: rx.id,
                name: rx.name.clone(),
                device: st.device.lock().unwrap().clone(),
                center_hz: st.center_hz.load(Ordering::Relaxed),
                rate_hz: st.rate_hz.load(Ordering::Relaxed),
                freq_min: st.freq_min.load(Ordering::Relaxed),
                freq_max: st.freq_max.load(Ordering::Relaxed),
                alive: st.alive.load(Ordering::Relaxed),
                bins: FFT_BINS,
            }
        })
        .collect()
}

async fn api_status(State(app): State<App>) -> impl IntoResponse {
    Json(snapshot(&app))
}

/// Настройки целиком плюс состояние приёмников — для страницы админки.
async fn api_admin_get(State(app): State<App>) -> impl IntoResponse {
    let cfg = app.config.lock().unwrap().clone();
    Json(serde_json::json!({ "config": cfg, "receivers": snapshot(&app) }))
}

async fn api_admin_state(State(app): State<App>) -> impl IntoResponse {
    let cfg = app.config.lock().unwrap().clone();
    Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "access": cfg.access,
        "theme": cfg.theme,
        "receivers": snapshot(&app),
    }))
}

/// Сохранение настроек. Что можно применить на ходу — применяем сразу,
/// что требует перезапуска — честно говорим об этом.
async fn api_admin_set(
    State(app): State<App>,
    Json(new_cfg): Json<config::AppConfig>,
) -> impl IntoResponse {
    if let Err(reason) = config::validate(&new_cfg) {
        return Json(serde_json::json!({ "ok": false, "reason": reason }));
    }

    let old = app.config.lock().unwrap().clone();
    if let Err(e) = new_cfg.save() {
        return Json(serde_json::json!({ "ok": false, "reason": format!("не сохранилось: {e}") }));
    }

    // демо применяется сразу, без перезапуска службы
    DEMO_ON.store(new_cfg.demo, Ordering::Relaxed);

    let mut need_restart = false;
    for (i, rx) in app.receivers.iter().enumerate() {
        let Some(nc) = new_cfg.receivers.get(i) else { continue };
        let oc = old.receivers.get(i).cloned().unwrap_or_default();
        if nc.center_hz != oc.center_hz && nc.center_hz > 0 {
            let _ = rx.cmd.send(Cmd::Center(nc.center_hz));
        }
        if (nc.gain_db - oc.gain_db).abs() > f64::EPSILON {
            let _ = rx.cmd.send(Cmd::Gain(nc.gain_db));
        }
        if nc.rate_hz != oc.rate_hz || nc.ppm != oc.ppm || nc.bias_tee != oc.bias_tee {
            need_restart = true;
        }
    }

    *app.config.lock().unwrap() = new_cfg;
    Json(serde_json::json!({
        "ok": true,
        "restart_needed": need_restart,
        "reason": if need_restart {
            "частота дискретизации, поправка частоты и питание антенны применятся после перезапуска сервера"
        } else { "" }
    }))
}

/// Где стоит приёмник: из настроек, иначе карта сама найдёт центр по бортам.
/// Общий журнал приёма: сейчас борта, дальше сюда же пойдут APRS, FT8, пейджинг.
async fn api_heard(State(app): State<App>) -> impl IntoResponse {
    let mut list: Vec<serde_json::Value> = Vec::new();
    {
        let log = app.heard.lock().unwrap();
        for (h, at) in log.iter().rev().take(200) {
            let mut h = h.clone();
            h.age_s = at.elapsed().as_secs();
            if let Ok(v) = serde_json::to_value(&h) {
                list.push(v);
            }
        }
    }
    let table = app.table.lock().unwrap();
    let aircraft: Vec<serde_json::Value> = table
        .values()
        .map(|(ac, seen)| {
            serde_json::json!({
                "kind": "aircraft",
                "id": ac.callsign.clone().unwrap_or_else(|| ac.icao.clone()),
                "icao": ac.icao,
                "freq_hz": 1_090_000_000u32,
                "lat": ac.lat,
                "lon": ac.lon,
                "alt_ft": ac.alt_ft,
                "text": ac.callsign,
                "age_s": seen.elapsed().as_secs(),
            })
        })
        .collect();
    list.extend(aircraft);
    Json(list)
}

async fn api_presets(State(app): State<App>) -> impl IntoResponse {
    let cfg = app.config.lock().unwrap();
    Json(cfg.presets.clone())
}

async fn api_where(State(app): State<App>) -> impl IntoResponse {
    let cfg = app.config.lock().unwrap().clone();
    Json(serde_json::json!({ "lat": cfg.lat, "lon": cfg.lon, "theme": cfg.theme }))
}

async fn api_aircraft(State(app): State<App>) -> impl IntoResponse {
    let table = app.table.lock().unwrap();
    let list: Vec<Aircraft> = table
        .values()
        .map(|(ac, seen)| {
            let mut ac = ac.clone();
            ac.age_s = seen.elapsed().as_secs();
            ac
        })
        .collect();
    Json(list)
}

async fn api_tune(State(app): State<App>, Json(req): Json<TuneIn>) -> impl IntoResponse {
    let id = req.receiver.unwrap_or(0);
    let Some(rx) = app.receivers.iter().find(|r| r.id == id) else {
        return Json(serde_json::json!({ "ok": false, "reason": "нет такого приёмника" }));
    };
    if let Some(hz) = req.center_hz {
        if let Err(reason) = rx.status.check_freq(hz) {
            return Json(serde_json::json!({ "ok": false, "reason": reason }));
        }
        *rx.status.last_error.lock().unwrap() = String::new();
        info!("настройка по HTTP: {:.3} МГц", hz as f64 / 1e6);
        let _ = rx.cmd.send(Cmd::Center(hz));

        // Ответ «ок» без проверки скрывал отказ тюнера от интерфейса.
        // до шести секунд: сюда же укладывается переоткрытие устройства,
        // которым мы лечим отказ тюнера
        for _ in 0..120 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let got = rx.status.center_hz.load(Ordering::Relaxed);
            if (got as i64 - hz as i64).abs() <= 1000 {
                return Json(serde_json::json!({ "ok": true, "center_hz": got }));
            }
            let reason = rx.status.last_error.lock().unwrap().clone();
            if !reason.is_empty() {
                return Json(serde_json::json!({ "ok": false, "reason": reason }));
            }
        }
        return Json(serde_json::json!({
            "ok": false,
            "reason": "приёмник не ответил на перестройку"
        }));
    }
    if let Some(g) = req.gain_db {
        let _ = rx.cmd.send(Cmd::Gain(g));
    }
    Json(serde_json::json!({ "ok": true }))
}

async fn ws_handler(ws: WebSocketUpgrade, State(app): State<App>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| ws_loop(socket, app))
}

async fn ws_loop(mut socket: WebSocket, app: App) {
    let mut frames = app.frames.subscribe();
    let mut ac_rx = app.aircraft.subscribe();
    let mut selected: usize = 0;
    let mut iq_rx = app.receivers[selected].iq.subscribe();

    let mut audio_on = false;
    let mut chan: Option<audio::Channel> = None;
    let mut offset_hz = 0.0f32;
    let mut mode = audio::Mode::Usb;
    let mut waiting: Vec<f32> = Vec::new();
    let mut rate = app.receivers[selected].status.rate_hz.load(Ordering::Relaxed);

    // Декодеры живут у слушателя и слушают то, на что он настроился:
    // у каждого своя частота, поэтому включаются по одному из интерфейса.
    let mut band_low = -1200.0f32;
    let mut band_high = 1200.0f32;
    let mut band_taps = 127usize;

    let mut dec_aprs: Option<aprs::AprsDemod> = None;
    // счётчики для отчёта: видно, что декодер живёт, даже когда молчит эфир
    let mut dec_aprs_frames: u32 = 0;
    let mut dec_pocsag_frames: u32 = 0;
    let mut last_dec_report = std::time::Instant::now();
    let mut dec_pocsag = false;
    let mut dec_baud: u32 = 1200;
    let mut dec_ft8: Option<external::ExternalDecoder> = None;
    let mut produced: Vec<f32> = Vec::new();

    loop {
        tokio::select! {
            frame = frames.recv() => match frame {
                Ok(bytes) => {
                    if socket.send(Message::Binary(bytes.as_ref().clone().into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            },

            ac = ac_rx.recv() => match ac {
                Ok(text) => {
                    if socket.send(Message::Text(text.as_str().into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => continue,
            },

            chunk = iq_rx.recv(), if audio_on => match chunk {
                Ok(bytes) => {
                    let status = app.receivers[selected].status.clone();
                    let r = status.rate_hz.load(Ordering::Relaxed);
                    if r != rate { rate = r; chan = None; }
                    if chan.is_none() {
                        waiting.clear();
                        let mut ch = audio::Channel::new(mode, offset_hz, rate as f32);
                        ch.set_passband(band_low, band_high, band_taps);
                        chan = Some(ch);
                    }
                    produced.clear();
                    if let Some(ch) = chan.as_mut() {
                        ch.process(&bytes, &mut produced);
                    }

                    if let Some(demod) = dec_aprs.as_mut() {
                        let mut got = Vec::new();
                        demod.process(&produced, &mut got);
                        for f in got {
                            dec_aprs_frames += 1;
                            let pos = f.position();
                            let msg = serde_json::json!({
                                "cmd": "decode", "kind": "aprs", "id": f.source,
                                "text": format!("{}: {}", f.header(), f.info),
                                "lat": pos.map(|p| p.0), "lon": pos.map(|p| p.1),
                            });
                            let _ = socket.send(Message::Text(msg.to_string().into())).await;
                        }
                    }
                    if dec_pocsag {
                        let bits = pocsag::bits_from_audio(&produced, 48_000.0, dec_baud);
                        for m in pocsag::decode_bits(&bits) {
                            let text = m.render();
                            if text.trim().is_empty() {
                                continue;
                            }
                            dec_pocsag_frames += 1;
                            let msg = serde_json::json!({
                                "cmd": "decode", "kind": "pocsag",
                                "id": format!("{:07}", m.address), "text": text,
                                "numeric": m.numeric,
                            });
                            let _ = socket.send(Message::Text(msg.to_string().into())).await;
                        }
                    }
                    // раз в минуту пишем в журнал, что декодер жив: иначе
                    // молчание эфира не отличить от сломанного декодера
                    if last_dec_report.elapsed() >= std::time::Duration::from_secs(60) {
                        last_dec_report = std::time::Instant::now();
                        if dec_aprs.is_some() {
                            info!(
                                "APRS на {:.3} МГц: пакетов за минуту {}",
                                status.center_hz.load(Ordering::Relaxed) as f64 / 1e6,
                                dec_aprs_frames
                            );
                            dec_aprs_frames = 0;
                        }
                        if dec_pocsag {
                            info!("POCSAG: сообщений за минуту {dec_pocsag_frames}");
                            dec_pocsag_frames = 0;
                        }
                    }

                    if let Some(ext) = dec_ft8.as_mut() {
                        if let Some(lines) = ext.feed(&produced) {
                            for line in lines {
                                let msg = serde_json::json!({
                                    "cmd": "decode", "kind": "ft8", "id": "ft8", "text": line,
                                });
                                let _ = socket.send(Message::Text(msg.to_string().into())).await;
                            }
                        }
                    }

                    waiting.extend_from_slice(&produced);
                    {
                        while waiting.len() >= 960 {
                            let samples: Vec<f32> = waiting.drain(..960).collect();
                            let center = status.center_hz.load(Ordering::Relaxed);
                            let frame = audio::pack_audio(center, &samples);
                            if socket.send(Message::Binary(frame.into())).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => continue,
            },

            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };

                    // выбор приёмника меняет источник и звука, и крупного водопада
                    if let Some(id) = v.get("select").and_then(|s| s.as_u64()) {
                        let idx = id as usize;
                        if idx < app.receivers.len() && idx != selected {
                            selected = idx;
                            iq_rx = app.receivers[selected].iq.subscribe();
                            chan = None;
                            waiting.clear();
                        }
                        continue;
                    }

                    match v.get("cmd").and_then(|c| c.as_str()) {
                        Some("audio") => {
                            audio_on = v.get("on").and_then(|b| b.as_bool()).unwrap_or(true);
                            if let Some(m) = v.get("mode").and_then(|m| m.as_str()) {
                                mode = audio::Mode::from_str(m);
                                chan = None;
                            }
                            if let Some(o) = v.get("offset_hz").and_then(|o| o.as_f64()) {
                                offset_hz = o as f32;
                                if let Some(ch) = chan.as_mut() {
                                    ch.set_offset(offset_hz, rate as f32);
                                }
                            }
                            if !audio_on {
                                chan = None;
                                waiting.clear();
                            }
                        }
                        Some("decoder") => {
                            let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("");
                            let on = v.get("on").and_then(|b| b.as_bool()).unwrap_or(false);
                            let on_air = app.receivers[selected]
                                .status
                                .center_hz
                                .load(Ordering::Relaxed) as f64
                                + offset_hz as f64;
                            info!(
                                "декодер {} {} на {:.3} МГц",
                                kind,
                                if on { "включён" } else { "выключен" },
                                on_air / 1e6
                            );
                            match kind {
                                "aprs" => {
                                    dec_aprs = if on { Some(aprs::AprsDemod::new(48_000.0)) } else { None };
                                }
                                "pocsag" => {
                                    dec_pocsag = on;
                                    if let Some(b) = v.get("baud").and_then(|b| b.as_u64()) {
                                        dec_baud = b as u32;
                                    }
                                }
                                "ft8" => {
                                    dec_ft8 = if on {
                                        Some(external::ExternalDecoder::new(
                                            external::ExternalConfig {
                                                name: "FT8".into(),
                                                program: v.get("program").and_then(|p| p.as_str()).unwrap_or("").to_string(),
                                                args: v.get("args").and_then(|a| a.as_str()).unwrap_or("-8 {}").to_string(),
                                                freq_hz: 0,
                                                enabled: true,
                                                window_s: 15,
                                            },
                                            48_000.0,
                                        ))
                                    } else {
                                        None
                                    };
                                }
                                _ => {}
                            }
                        }
                        Some("rate") => {
                            if let Some(hz) = v.get("hz").and_then(|x| x.as_u64()) {
                                let _ = app.receivers[selected].cmd.send(Cmd::Rate(hz as u32));
                            }
                        }
                        Some("filter") => {
                            if let Some(l) = v.get("low_hz").and_then(|x| x.as_f64()) {
                                band_low = l as f32;
                            }
                            if let Some(h) = v.get("high_hz").and_then(|x| x.as_f64()) {
                                band_high = h as f32;
                            }
                            if let Some(t) = v.get("taps").and_then(|x| x.as_u64()) {
                                band_taps = (t as usize).clamp(31, 511);
                            }
                            if let Some(ch) = chan.as_mut() {
                                ch.set_passband(band_low, band_high, band_taps);
                            }
                            info!(
                                "полоса пропускания: {:.0}…{:.0} Гц, спад {} отводов",
                                band_low, band_high, band_taps
                            );
                        }
                        Some("tune") => {
                            if let Some(hz) = v.get("center_hz").and_then(|h| h.as_u64()) {
                                let hz = hz as u32;
                                let rx = &app.receivers[selected];
                                match rx.status.check_freq(hz) {
                                    Ok(()) => {
                                        info!("настройка из интерфейса: {:.3} МГц", hz as f64 / 1e6);
                                        let _ = rx.cmd.send(Cmd::Center(hz));
                                    }
                                    Err(reason) => {
                                        let msg = serde_json::json!({"cmd": "error", "reason": reason});
                                        let _ = socket.send(Message::Text(msg.to_string().into())).await;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                _ => {}
            },
        }
    }
}

/// Запуск rtl_sdr отдельной программой и чтение потока с её выхода.
///
/// Так делает OpenWebRX+: драйвер живёт в своём процессе. Перестройка —
/// перезапуск процесса, поэтому зависшее состояние тюнера не переезжает.
/// Любой SDR через SoapySDR: rx_sdr отдаёт те же беззнаковые IQ, что и rtl_sdr.
fn spawn_source(
    backend: &str,
    driver: &str,
    index: u32,
    center: u32,
    rate: u32,
    gain_db: f64,
    ppm: i32,
) -> Result<(std::process::Child, std::sync::mpsc::Receiver<Vec<u8>>), String> {
    use std::io::Read;

    let backend_copy = backend.to_string();
    let driver_copy = driver.to_string();

    if backend == "soapy" {
        if driver.is_empty() {
            return Err("для SoapySDR не указан драйвер, например driver=airspy".into());
        }
        let mut cmd = std::process::Command::new("rx_sdr");
        cmd.arg("-d")
            .arg(driver)
            .arg("-f")
            .arg(center.to_string())
            .arg("-s")
            .arg(rate.to_string())
            .arg("-F")
            .arg("CS8");
        if gain_db >= 0.0 {
            cmd.arg("-g").arg(format!("{gain_db:.1}"));
        }
        cmd.arg("-");
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("rx_sdr не запустился: {e}. Нужен пакет rx-tools"))?;
        let mut out = child.stdout.take().ok_or("у rx_sdr нет выхода")?;
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65_536];
            loop {
                match out.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        return Ok((child, rx));
    }

    let mut cmd = std::process::Command::new("rtl_sdr");
    cmd.arg("-d")
        .arg(index.to_string())
        .arg("-f")
        .arg(center.to_string())
        .arg("-s")
        .arg(rate.to_string())
        .arg("-p")
        .arg(ppm.to_string())
        .arg("-b")
        .arg("65536")
        .arg("-");
    if gain_db >= 0.0 {
        cmd.arg("-g").arg(format!("{gain_db:.1}"));
    }
    // Ниже 24 МГц тюнер не тянет: включаем прямую оцифровку, как в документации
    if center < 24_000_000 {
        cmd.arg("-D");
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());

    let mut child = cmd.spawn().map_err(|e| format!("rtl_sdr не запустился: {e}"))?;
    let mut out = child.stdout.take().ok_or("у rtl_sdr нет выхода")?;

    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 65_536];
        loop {
            match out.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Первый кусок данных ждём здесь же: без него запуск не считается удачным,
    // иначе интерфейс показывает частоту, которой на деле нет.
    match rx.recv_timeout(std::time::Duration::from_secs(4)) {
        Ok(first) => {
            // Захваченный тюнер даёт отсчёты вокруг 127. Если среднее уехало,
            // ФАПЧ не заперлась: данные идут, но это шум и постоянная
            // составляющая, а не эфир. Лучше сказать честно, чем рисовать.
            // Средний уровень сильно в стороне от 127 значит, что тюнер, скорее
            // всего, не захватил частоту. Приём не прекращаем: показываем данные
            // и честно предупреждаем, а не гасим экран.
            let sum: u64 = first.iter().map(|b| *b as u64).sum();
            let mean = sum as f64 / first.len().max(1) as f64;
            if center >= 24_000_000 && (mean - 127.5).abs() > 25.0 {
                warn!(
                    "средний уровень {mean:.0} вместо 127 — тюнер, похоже, не захватил {:.3} МГц",
                    center as f64 / 1e6
                );
            }
            let (tx2, rx2) = std::sync::mpsc::channel::<Vec<u8>>();
            let _ = tx2.send(first);
            let relay = std::thread::spawn(move || {
                for chunk in rx {
                    if tx2.send(chunk).is_err() {
                        break;
                    }
                }
            });
            let _ = relay;
            Ok((child, rx2))
        }
        Err(_) => {
            // Второй заход: предыдущий процесс мог ещё держать интерфейс USB
            let _ = child.kill();
            let _ = child.wait();
            std::thread::sleep(std::time::Duration::from_millis(500));
            if let Ok((c2, r2)) = spawn_source(&backend_copy, &driver_copy, index, center, rate, gain_db, ppm) {
                if let Ok(first) = r2.recv_timeout(std::time::Duration::from_secs(2)) {
                    let (tx2, rx2) = std::sync::mpsc::channel::<Vec<u8>>();
                    let _ = tx2.send(first);
                    std::thread::spawn(move || {
                        for chunk in r2 {
                            if tx2.send(chunk).is_err() {
                                break;
                            }
                        }
                    });
                    return Ok((c2, rx2));
                }
                let mut c2 = c2;
                let _ = c2.kill();
                let _ = c2.wait();
            }
            Err("источник не отдал отсчёты: прибор не отвечает".to_string())
        }
    }
}

/// Поток одного приёмника: держит прибор, переживает обрывы, поднимается снова.
#[allow(clippy::too_many_arguments)]
fn run_receiver(
    id: u8,
    info: Option<rtl::DeviceInfo>,
    demo: bool,
    cfg: config::RxConfig,
    status: Arc<RxStatus>,
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
    table: AircraftTable,
    aircraft: broadcast::Sender<Arc<String>>,
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
) {
    let mut step = 0usize;
    let mut last_hw_try = std::time::Instant::now() - std::time::Duration::from_secs(120);

    loop {
        // Прибор пробуем раз в минуту, а не на каждом круге: иначе демо
        // и железо дёргают друг друга.
        // Сброс USB-порта делаем только вручную: скрипт deploy/prisma-usb-reset.
        // Автоматически его дёргать нельзя, сброс рвёт уже рабочее подключение
        // и прибор после него не отдаёт данные.
        let demo = demo || DEMO_ON.load(Ordering::Relaxed);
        let retry_hw = step < 3 || last_hw_try.elapsed().as_secs() >= 20;
        let hard_ok = !demo && info.is_some() && retry_hw;

        let result = match info.clone() {
            Some(dev) if hard_ok => {
                last_hw_try = std::time::Instant::now();
                let rate = RATE_LADDER[step % RATE_LADDER.len()];
                run_hardware(
                    id,
                    dev,
                    cfg.clone(),
                    status.clone(),
                    frames.clone(),
                    iq.clone(),
                    table.clone(),
                    aircraft.clone(),
                    &mut cmd_rx,
                    rate,
                )
            }
            // Демо только если оно разрешено настройкой: иначе честно ждём
            // прибор, а страница показывает, что данных нет
            _ if demo => run_demo(id, status.clone(), frames.clone(), iq.clone(), &mut cmd_rx),
            _ => {
                std::thread::sleep(std::time::Duration::from_secs(3));
                continue;
            }
        };

        status.alive.store(false, Ordering::Relaxed);
        if let Err(e) = result {
            warn!("приёмник #{id}: {e}");
            step += 1;
            // Частые переоткрытия заставляют страницу мигать, а тюнеру не помогают.
            if step >= 3 && step % 10 == 3 {
                let msg = if demo {
                    "прибор не отвечает: показываю демо, проверяю раз в минуту"
                } else {
                    "прибор не отвечает: данных нет, проверяю раз в минуту"
                };
                *status.last_error.lock().unwrap() = msg.to_string();
                warn!("приёмник #{id}: {msg}");
            }
        }

        if info.is_some() && !demo && rtl::devices().is_empty() {
            *status.device.lock().unwrap() = "отключён, ждём".to_string();
        }
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_hardware(
    id: u8,
    info: rtl::DeviceInfo,
    cfg: config::RxConfig,
    status: Arc<RxStatus>,
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
    table: AircraftTable,
    aircraft: broadcast::Sender<Arc<String>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Cmd>,
    rate: u32,
) -> anyhow::Result<()> {
    use std::sync::mpsc::RecvTimeoutError;

    // Источник — отдельный процесс rtl_sdr, как у OpenWebRX+. Драйвер
    // инициализируется заново на каждый запуск, поэтому зависшее состояние
    // тюнера не переезжает из настройки в настройку.
    // После сбоя потока остаёмся на той частоте, где слушали: иначе приёмник
    // прыгает на частоту из настроек и человек слышит не то, что выбрал
    let want = status.wanted_hz.load(Ordering::Relaxed);
    let last = status.center_hz.load(Ordering::Relaxed);
    let mut center = if want > 0 {
        want
    } else if last > 0 {
        last
    } else if cfg.center_hz > 0 {
        cfg.center_hz
    } else {
        14_074_000
    };
    let mut gain = cfg.gain_db;

    let (mut child, mut rx): (Option<std::process::Child>, std::sync::mpsc::Receiver<Vec<u8>>) = {
        let (c, r) = spawn_source(
            &cfg.backend,
            &cfg.driver,
            info.index,
            center,
            rate.max(cfg.rate_hz),
            gain,
            cfg.ppm,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        (Some(c), r)
    };

    status.freq_min.store(500_000, Ordering::Relaxed);
    status.freq_max.store(1_766_000_000, Ordering::Relaxed);
    status.center_hz.store(center, Ordering::Relaxed);
    status.rate_hz.store(rate.max(cfg.rate_hz), Ordering::Relaxed);
    status.alive.store(true, Ordering::Relaxed);
    *status.device.lock().unwrap() = format!("{} {}", info.name, info.serial).trim().to_string();
    info!(
        "приёмник #{id}: центр {center} Гц, дискретизация {} Гц, источник rtl_sdr",
        rate.max(cfg.rate_hz)
    );

    let mut spectrum = dsp::Spectrum::new(FFT_BINS);
    let mut demod = adsb::Demodulator::new();
    let mut msgs: Vec<adsb::AdsbMessage> = Vec::new();
    let mut fix: Option<(u32, f64, f64)> = None;
    let mut last_aircraft = std::time::Instant::now();
    let mut last_frame_sent =
        std::time::Instant::now() - std::time::Duration::from_millis(100);
    // если поток молчит дольше трёх секунд, приёмник считаем отвалившимся:
    // свисток после переподключения может открыться, но не отдавать данные
    let mut last_data = std::time::Instant::now();
    let mut last_stat = std::time::Instant::now();

    let mut last_apply = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let mut pending_center: Option<u32> = None;
    let mut pending_gain: Option<f64> = None;
    let mut pending_rate: Option<u32> = None;

    let outcome = loop {
        // Не чаще четырёх раз в секунду: ползунок шлёт событие на каждое движение.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Cmd::Center(hz) => pending_center = Some(hz),
                Cmd::Gain(db) => pending_gain = Some(db),
                Cmd::Rate(hz) => pending_rate = Some(hz),
            }
        }
        if last_apply.elapsed() >= std::time::Duration::from_millis(250) {
            let mut restart = false;
            if let Some(db) = pending_gain.take() {
                gain = db;
                restart = true;
            }
            if let Some(hz) = pending_rate.take() {
                status.rate_hz.store(hz, Ordering::Relaxed);
                restart = true;
            }
            if let Some(hz) = pending_center.take() {
                // Частота вне диапазона прибора — отказываем сразу
                let (fmin, fmax) = (
                    status.freq_min.load(Ordering::Relaxed),
                    status.freq_max.load(Ordering::Relaxed),
                );
                if hz < fmin || hz > fmax {
                    *status.last_error.lock().unwrap() = format!(
                        "частота {:.3} МГц вне диапазона {:.0}–{:.0} МГц",
                        hz as f64 / 1e6,
                        fmin as f64 / 1e6,
                        fmax as f64 / 1e6
                    );
                } else {
                    center = hz;
                    status.wanted_hz.store(hz, Ordering::Relaxed);
                    restart = true;
                }
            }

            if restart {
                // Перестройка — новый процесс: чип инициализируется с нуля.
                // Останавливаем мягко: на SIGKILL rtl_sdr не успевает отпустить
                // интерфейс USB, и следующий запуск не может его забрать.
                if let Some(mut c) = child.take() {
                    let pid = c.id() as i32;
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                    let mut freed = false;
                    for _ in 0..20 {
                        if let Ok(Some(_)) = c.try_wait() {
                            freed = true;
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    if !freed {
                        let _ = c.kill();
                    }
                    let _ = c.wait();
                }
                // порт должен освободиться до следующего запуска
                std::thread::sleep(std::time::Duration::from_millis(300));
                let cur_rate = status.rate_hz.load(Ordering::Relaxed);
                match spawn_source(&cfg.backend, &cfg.driver, info.index, center, cur_rate, gain, cfg.ppm) {
                    Ok((c, r)) => {
                        child = Some(c);
                        rx = r;
                        status.center_hz.store(center, Ordering::Relaxed);
                        status.wanted_hz.store(0, Ordering::Relaxed);
                        *status.last_error.lock().unwrap() = String::new();
                        last_data = std::time::Instant::now();
                        info!("приёмник #{id}: {center} Гц, ставка {cur_rate}");
                    }
                    Err(e) => {
                        *status.last_error.lock().unwrap() = e.clone();
                        warn!("перестройка не удалась: {e}");
                    }
                }
                last_apply = std::time::Instant::now();
            }
        }

        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(chunk) => {
                last_data = std::time::Instant::now();
                if chunk.len() < FFT_BINS * 2 {
                    continue;
                }
                // Звук и декодеры получают каждую порцию. Ограничитель ниже
                // относится только к картинке, иначе звук приходит обрывками.
                let _ = iq.send(Arc::new(chunk.clone()));

                // Картинка уходит не чаще двадцати раз в секунду: при сотне
                // браузер не успевал рисовать.
                if last_frame_sent.elapsed() >= std::time::Duration::from_millis(50) {
                    last_frame_sent = std::time::Instant::now();
                    let bins = spectrum.compute(&chunk);
                    let frame = Arc::new(dsp::pack_frame(
                        id,
                        status.center_hz.load(Ordering::Relaxed),
                        status.rate_hz.load(Ordering::Relaxed),
                        bins,
                    ));
                    let _ = frames.send(frame);
                }

                // ADS-B: импульс 0,5 мкс виден только на широкой ставке
                let rate_now = status.rate_hz.load(Ordering::Relaxed);
                if rate_now >= 2_000_000 {
                    msgs.clear();
                    demod.process(&chunk, rate_now as f64, &mut msgs, &mut fix);

                    if !msgs.is_empty() {
                        let mut table = table.lock().unwrap();
                        for m in msgs.iter() {
                            let entry = table
                                .entry(m.icao)
                                .or_insert_with(|| (Aircraft::default(), std::time::Instant::now()));
                            entry.1 = std::time::Instant::now();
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
                        // координаты считаются по паре сообщений, их ведёт demod
                        if let Some((icao, lat, lon)) = fix {
                            if let Some(entry) = table.get_mut(&icao) {
                                entry.0.lat = Some(lat);
                                entry.0.lon = Some(lon);
                            }
                        }
                        // не держим в таблице то, что давно не слышно
                        table.retain(|_, (_, seen)| seen.elapsed().as_secs() < 300);
                    }

                    if last_aircraft.elapsed() >= std::time::Duration::from_secs(1) {
                        last_aircraft = std::time::Instant::now();
                        let table = table.lock().unwrap();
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
                        let msg = serde_json::json!({"cmd": "aircraft", "list": list});
                        let _ = aircraft.send(Arc::new(msg.to_string()));
                    }
                }

                status.adsb_preambles.store(demod.preambles, Ordering::Relaxed);
                status.adsb_crc.store(demod.crc_ok, Ordering::Relaxed);
                status.adsb_aircraft.store(table.lock().unwrap().len() as u64, Ordering::Relaxed);

                if last_stat.elapsed() >= std::time::Duration::from_secs(30) {
                    last_stat = std::time::Instant::now();
                    info!(
                        "приёмник #{id}: ADS-B преамбул {}, чётность {}, сообщений {}",
                        demod.preambles, demod.crc_ok, demod.df17
                    );
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if last_data.elapsed() > std::time::Duration::from_secs(3) {
                    status.alive.store(false, Ordering::Relaxed);
                    break Err(anyhow::anyhow!("поток молчит дольше трёх секунд"));
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow::anyhow!("поток прерван")),
        }
    };

    if let Some(mut c) = child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    outcome
}

/// Демо-источник: два «сигнала» и шум. Нужен, чтобы проверять цепочку без свистка.
fn run_demo(
    id: u8,
    status: Arc<RxStatus>,
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Cmd>,
) -> anyhow::Result<()> {
    let rate: u32 = 2_400_000;
    status.rate_hz.store(rate, Ordering::Relaxed);
    status.center_hz.store(14_074_000, Ordering::Relaxed);
    status.freq_min.store(500_000, Ordering::Relaxed);
    status.freq_max.store(1_766_000_000, Ordering::Relaxed);
    status.alive.store(true, Ordering::Relaxed);
    *status.device.lock().unwrap() = "демо (без свистка)".to_string();
    info!("приёмник #{id}: демо-источник");

    let mut spectrum = dsp::Spectrum::new(FFT_BINS);
    let mut buf = vec![0u8; FFT_BINS * 2 * 4];
    let mut phase = 0.0f32;
    let mut t: u64 = 0;
    let mut rounds: u64 = 0;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let Cmd::Center(hz) = cmd {
                status.center_hz.store(hz, Ordering::Relaxed);
            }
        }

        let step = std::f32::consts::TAU / 64.0;
        for i in 0..buf.len() / 2 {
            phase += step;
            let drift = (t as f32 * 0.0000001).sin() * 0.25;
            let a = 0.30 * (phase * 0.37 + drift).sin();
            let b = 0.18 * (phase * 1.31 + drift * 2.0).sin();
            let noise =
                ((t.wrapping_mul(1103515245).wrapping_add(12345) >> 16) & 0xff) as f32 / 255.0 - 0.5;
            let v = (a + b + noise * 0.25).clamp(-1.0, 1.0) * 127.0 + 127.5;
            let q = ((phase * 0.11).cos() * 0.2 + noise * 0.2).clamp(-1.0, 1.0) * 127.0 + 127.5;
            buf[i * 2] = v as u8;
            buf[i * 2 + 1] = q as u8;
            t = t.wrapping_add(1);
        }

        let bins = spectrum.compute(&buf);
        let frame = Arc::new(dsp::pack_frame(
            id,
            status.center_hz.load(Ordering::Relaxed),
            status.rate_hz.load(Ordering::Relaxed),
            bins,
        ));
        let _ = frames.send(frame);
        let _ = iq.send(Arc::new(buf.clone()));
        rounds += 1;
        std::thread::sleep(std::time::Duration::from_millis(60));

        // Уступаем место прибору, только если демо работает как заглушка.
        // Если демо включили руками в настройках, оно и должно показываться.
        if rounds % 16 == 0 && !DEMO_ON.load(Ordering::Relaxed) && !rtl::devices().is_empty() {
            info!("появился свисток, демо уступает место");
            return Ok(());
        }
    }
}
