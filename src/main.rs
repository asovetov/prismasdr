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

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
struct Aircraft {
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
struct Heard {
    kind: String,
    id: String,
    freq_hz: u32,
    lat: Option<f64>,
    lon: Option<f64>,
    text: String,
    age_s: u64,
}

pub type HeardLog = Arc<Mutex<Vec<(Heard, std::time::Instant)>>>;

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
    let demo = demo_env.is_some();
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
            let heard = heard.clone();
            let ac_tx = ac_tx.clone();
            let decoders = settings.decoders.clone();
            std::thread::spawn(move || {
                run_receiver(
                    id, info, demo, rx_cfg, decoders, status, frames, iq, table, heard, ac_tx, cmd_rx,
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
        .route("/api/where", get(api_where))
        .route("/api/admin/config", get(api_admin_get).post(api_admin_set))
        .route("/api/admin/state", get(api_admin_state))
        .route("/ws", get(ws_handler))
        .fallback_service(ServeDir::new("web"))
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
        let _ = rx.cmd.send(Cmd::Center(hz));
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
                        chan = Some(audio::Channel::new(mode, offset_hz, rate as f32));
                    }
                    if let Some(ch) = chan.as_mut() {
                        ch.process(&bytes, &mut waiting);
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
                        Some("tune") => {
                            if let Some(hz) = v.get("center_hz").and_then(|h| h.as_u64()) {
                                let hz = hz as u32;
                                let rx = &app.receivers[selected];
                                match rx.status.check_freq(hz) {
                                    Ok(()) => { let _ = rx.cmd.send(Cmd::Center(hz)); }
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

/// Поток одного приёмника: держит прибор, переживает обрывы, поднимается снова.
#[allow(clippy::too_many_arguments)]
fn run_receiver(
    id: u8,
    info: Option<rtl::DeviceInfo>,
    demo: bool,
    cfg: config::RxConfig,
    decoders: Vec<config::DecoderEntry>,
    status: Arc<RxStatus>,
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
    table: AircraftTable,
    heard: HeardLog,
    aircraft: broadcast::Sender<Arc<String>>,
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
) {
    let mut step = 0usize;

    loop {
        let result = match info.clone() {
            Some(dev) if !demo => {
                let rate = RATE_LADDER[step % RATE_LADDER.len()];
                run_hardware(
                    id,
                    dev,
                    cfg.clone(),
                    decoders.clone(),
                    status.clone(),
                    frames.clone(),
                    iq.clone(),
                    table.clone(),
                    heard.clone(),
                    aircraft.clone(),
                    &mut cmd_rx,
                    rate,
                )
            }
            _ => run_demo(id, status.clone(), frames.clone(), iq.clone(), &mut cmd_rx),
        };

        status.alive.store(false, Ordering::Relaxed);
        if let Err(e) = result {
            warn!("приёмник #{id}: {e}");
            step += 1;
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
    decoders: Vec<config::DecoderEntry>,
    status: Arc<RxStatus>,
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
    table: AircraftTable,
    heard: HeardLog,
    aircraft: broadcast::Sender<Arc<String>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Cmd>,
    rate: u32,
) -> anyhow::Result<()> {
    use std::sync::mpsc::{RecvTimeoutError, Sender};

    struct Ctx {
        tx: Sender<Vec<u8>>,
    }

    extern "C" fn on_data(buf: *mut u8, len: u32, ctx: *mut std::ffi::c_void) {
        if buf.is_null() || len == 0 {
            return;
        }
        let ctx = unsafe { &*(ctx as *const Ctx) };
        let data = unsafe { std::slice::from_raw_parts(buf, len as usize) };
        let _ = ctx.tx.send(data.to_vec());
    }

    let dev = Arc::new(rtl::Device::open(info.index).map_err(|e| anyhow::anyhow!(e))?);
    let center = if cfg.center_hz > 0 { cfg.center_hz } else { 14_074_000 };
    let (got_center, got_rate) = dev
        .configure(center, rate.max(cfg.rate_hz), cfg.ppm)
        .map_err(|e| anyhow::anyhow!(e))?;
    dev.set_gain(cfg.gain_db);
    if cfg.bias_tee {
        dev.set_bias_tee(true);
        info!("приёмник #{id}: питание антенны включено");
    }

    let (fmin, fmax) = dev.freq_range();
    status.freq_min.store(fmin, Ordering::Relaxed);
    status.freq_max.store(fmax, Ordering::Relaxed);
    status.center_hz.store(got_center, Ordering::Relaxed);
    status.rate_hz.store(got_rate, Ordering::Relaxed);
    status.alive.store(true, Ordering::Relaxed);
    *status.device.lock().unwrap() = format!("{} {}", info.name, info.serial).trim().to_string();
    info!("приёмник #{id}: центр {got_center} Гц, дискретизация {got_rate} Гц");

    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    {
        let dev = dev.clone();
        std::thread::spawn(move || {
            let ctx = Box::into_raw(Box::new(Ctx { tx }));
            let result = dev.stream(ctx as *mut std::ffi::c_void, on_data);
            // освобождаем контекст только после остановки потока
            unsafe { drop(Box::from_raw(ctx)) };
            if let Err(e) = result {
                warn!("поток: {e}");
            }
        });
    }

    let mut spectrum = dsp::Spectrum::new(FFT_BINS);
    let mut demod = adsb::Demodulator::new();
    let mut msgs: Vec<adsb::AdsbMessage> = Vec::new();
    let mut fix: Option<(u32, f64, f64)> = None;
    let mut last_aircraft = std::time::Instant::now();
    let mut last_stat = std::time::Instant::now();

    /// Декодер, работающий на своей частоте внутри текущего окна.
    struct Active {
        kind: String,
        freq_hz: u32,
        baud: u32,
        chan: audio::Channel,
        aprs: Option<aprs::AprsDemod>,
        ext: Option<external::ExternalDecoder>,
    }
    let mut active: Vec<Active> = Vec::new();
    let mut dec_audio: Vec<f32> = Vec::new();
    let mut last_apply = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let mut pending_center: Option<u32> = None;
    let mut pending_gain: Option<f64> = None;

    let outcome = loop {
        // Команды копим и применяем не чаще четырёх раз в секунду: ползунок
        // шлёт событие на каждое движение, а записи в тюнер посреди потока
        // нужно прореживать.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Cmd::Center(hz) => pending_center = Some(hz),
                Cmd::Gain(db) => pending_gain = Some(db),
            }
        }
        if last_apply.elapsed() >= std::time::Duration::from_millis(250) {
            if let Some(db) = pending_gain.take() {
                dev.set_gain(db);
                last_apply = std::time::Instant::now();
            }
            if let Some(hz) = pending_center.take() {
                match dev.set_center(hz) {
                    Ok(got) => {
                        status.center_hz.store(got, Ordering::Relaxed);
                        info!("приёмник #{id}: {got} Гц");
                    }
                    Err(reason) => warn!("перестройка отклонена: {reason}"),
                }
                last_apply = std::time::Instant::now();
            }
        }

        // держим включёнными только те декодеры, чья частота попала в окно
        let center_now = status.center_hz.load(Ordering::Relaxed);
        for d in decoders.iter().filter(|d| d.enabled) {
            let inside = (d.freq_hz as i64 - center_now as i64).abs() <= rate as i64 / 2;
            let exists = active
                .iter()
                .any(|a| a.kind == d.kind && a.freq_hz == d.freq_hz);
            if inside && !exists {
                let offset = d.freq_hz as f32 - center_now as f32;
                let ext = if d.kind == "ft8" {
                    Some(external::ExternalDecoder::new(
                        external::ExternalConfig {
                            name: "FT8".into(),
                            program: d.program.clone(),
                            args: if d.args.is_empty() { "-8 {}".into() } else { d.args.clone() },
                            freq_hz: d.freq_hz,
                            enabled: true,
                            window_s: 15,
                        },
                        48_000.0,
                    ))
                } else {
                    None
                };
                active.push(Active {
                    kind: d.kind.clone(),
                    freq_hz: d.freq_hz,
                    baud: d.baud,
                    chan: audio::Channel::new(audio::Mode::Nfm, offset, rate as f32),
                    aprs: if d.kind == "aprs" {
                        Some(aprs::AprsDemod::new(48_000.0))
                    } else {
                        None
                    },
                    ext,
                });
                info!(
                    "приёмник #{id}: декодер {} на {:.3} МГц",
                    d.kind,
                    d.freq_hz as f64 / 1e6
                );
            }
        }
        active.retain(|a| (a.freq_hz as i64 - center_now as i64).abs() <= rate as i64 / 2);

        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(chunk) => {
                if chunk.len() < FFT_BINS * 2 {
                    continue;
                }
                let bins = spectrum.compute(&chunk);
                let frame = Arc::new(dsp::pack_frame(
                    id,
                    status.center_hz.load(Ordering::Relaxed),
                    bins,
                ));
                let _ = frames.send(frame);
                let _ = iq.send(Arc::new(chunk.clone()));

                // декодеры: свой звук из общего потока
                for a in active.iter_mut() {
                    dec_audio.clear();
                    a.chan.process(&chunk, &mut dec_audio);
                    if dec_audio.is_empty() {
                        continue;
                    }
                    match a.kind.as_str() {
                        "aprs" => {
                            if let Some(demod) = a.aprs.as_mut() {
                                let mut got = Vec::new();
                                demod.process(&dec_audio, &mut got);
                                for f in got {
                                    let pos = f.position();
                                    let mut log = heard.lock().unwrap();
                                    log.push((
                                        Heard {
                                            kind: "aprs".into(),
                                            id: f.source.clone(),
                                            freq_hz: a.freq_hz,
                                            lat: pos.map(|p| p.0),
                                            lon: pos.map(|p| p.1),
                                            text: f.info.clone(),
                                            age_s: 0,
                                        },
                                        std::time::Instant::now(),
                                    ));
                                    if log.len() > 500 {
                                        log.drain(..100);
                                    }
                                    info!("APRS: {} — {}", f.source, f.kind());
                                }
                            }
                        }
                        "pocsag" => {
                            let bits = pocsag::bits_from_audio(&dec_audio, 48_000.0, a.baud);
                            for m in pocsag::decode_bits(&bits) {
                                let text = m.render();
                                if text.trim().is_empty() {
                                    continue;
                                }
                                let mut log = heard.lock().unwrap();
                                log.push((
                                    Heard {
                                        kind: "pocsag".into(),
                                        id: format!("{:07}", m.address),
                                        freq_hz: a.freq_hz,
                                        lat: None,
                                        lon: None,
                                        text: text.clone(),
                                        age_s: 0,
                                    },
                                    std::time::Instant::now(),
                                ));
                                if log.len() > 500 {
                                    log.drain(..100);
                                }
                                info!("пейджер {}: {}", m.address, text);
                            }
                        }
                        "ft8" => {
                            if let Some(ext) = a.ext.as_mut() {
                                if let Some(lines) = ext.feed(&dec_audio) {
                                    for line in lines {
                                        let mut log = heard.lock().unwrap();
                                        log.push((
                                            Heard {
                                                kind: "ft8".into(),
                                                id: line.split_whitespace().nth(2).unwrap_or("ft8").to_string(),
                                                freq_hz: a.freq_hz,
                                                lat: None,
                                                lon: None,
                                                text: line.clone(),
                                                age_s: 0,
                                            },
                                            std::time::Instant::now(),
                                        ));
                                        if log.len() > 500 {
                                            log.drain(..100);
                                        }
                                        info!("FT8: {}", line);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }

                // 1090 МГц: разбираем борта
                let center = status.center_hz.load(Ordering::Relaxed) as i64;
                if (center - 1_090_000_000).abs() < 1_200_000 {
                    demod.process(&chunk, rate as f64, &mut msgs, &mut fix);

                    let now = std::time::Instant::now();
                    {
                        let mut table = table.lock().unwrap();
                        for msg in msgs.drain(..) {
                            let entry = table.entry(msg.icao).or_insert_with(|| {
                                (
                                    Aircraft {
                                        icao: format!("{:06X}", msg.icao),
                                        ..Default::default()
                                    },
                                    now,
                                )
                            });
                            entry.1 = now;
                            if let Some(c) = msg.callsign() {
                                entry.0.callsign = Some(c);
                            }
                            if let Some(a) = msg.altitude() {
                                entry.0.alt_ft = Some(a);
                            }
                            if let Some((speed, heading)) = msg.velocity() {
                                entry.0.speed_kt = Some(speed);
                                entry.0.heading = Some(heading);
                            }
                        }
                        if let Some((icao, lat, lon)) = fix.take() {
                            if let Some(e) = table.get_mut(&icao) {
                                e.0.lat = Some(lat);
                                e.0.lon = Some(lon);
                            }
                        }
                    }

                    if last_stat.elapsed() >= std::time::Duration::from_secs(10) {
                        last_stat = std::time::Instant::now();
                        info!(
                            "приёмник #{id}: ADS-B преамбул {}, чётность {}, сообщений {}",
                            demod.preambles, demod.crc_ok, demod.df17
                        );
                    }

                    // раз в секунду отдаём таблицу всем, кто смотрит
                    if last_aircraft.elapsed() >= std::time::Duration::from_secs(1) {
                        last_aircraft = now;
                        let list: Vec<Aircraft> = {
                            let table = table.lock().unwrap();
                            table
                                .values()
                                .filter(|(_, seen)| seen.elapsed().as_secs() < 300)
                                .map(|(ac, seen)| {
                                    let mut ac = ac.clone();
                                    ac.age_s = seen.elapsed().as_secs();
                                    ac
                                })
                                .collect()
                        };
                        let json = serde_json::json!({"cmd": "aircraft", "list": list});
                        let _ = aircraft.send(Arc::new(json.to_string()));
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow::anyhow!("поток прерван")),
        }
    };

    dev.stop();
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
            bins,
        ));
        let _ = frames.send(frame);
        let _ = iq.send(Arc::new(buf.clone()));
        rounds += 1;
        std::thread::sleep(std::time::Duration::from_millis(60));

        // как только свисток воткнули, уступаем ему место
        if rounds % 16 == 0 && !rtl::devices().is_empty() {
            info!("появился свисток, демо уступает место");
            return Ok(());
        }
    }
}
